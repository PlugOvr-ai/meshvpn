//! `meshvpn cp` that survives breaks. Finished files (same size and modification time on the other
//! side) are not sent again; big files go into a partial file next to their place that the next
//! try continues; small ones go together in one tar stream. A lost connection is retried by
//! itself, and running the same command again continues too. The other side needs only a POSIX
//! shell, find, stat, tar, tail, cat (Linux, macOS).

use super::{NodeView, Progress, Remote, RunResult, sh_path, sh_quote, split_path};
use anyhow::{Result, bail};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Files at least this big go on their own, into a partial file a later try continues.
const BIG: u64 = 16 << 20;
const PART: &str = ".meshvpn-part";
/// Tries in a row in which nothing got through, before giving up.
const STUCK_TRIES: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Clone, Debug)]
struct Entry {
    /// Relative to the destination, with `/`.
    rel: String,
    kind: Kind,
    size: u64,
    mtime: i64,
    mode: u32,
}

/// Where a big file grows until it is complete: `.NAME.SIZE-MTIME.meshvpn-part` in its directory,
/// so a changed source starts over instead of continuing a different file.
fn part_rel(rel: &str, size: u64, mtime: i64) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, rel),
    };
    let p = format!("{}{size}-{mtime}{PART}", part_prefix(name));
    match dir {
        Some(d) => format!("{d}/{p}"),
        None => p,
    }
}

/// `.NAME.` (the name shortened so that the partial file's name stays within 255 bytes).
fn part_prefix(name: &str) -> String {
    let mut end = name.len().min(180);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}.", &name[..end])
}

fn mtime_of(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn mode_of(m: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777
}
#[cfg(not(unix))]
fn mode_of(m: &std::fs::Metadata) -> u32 {
    if m.is_dir() { 0o755 } else { 0o644 }
}

/// `touch -t` time (UTC) of seconds since 1970.
fn touch_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}.{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The local sources as entries below the destination (symbolic links as links).
fn scan(sources: &[String]) -> Result<Vec<(PathBuf, Entry)>> {
    fn walk(path: &Path, rel: String, out: &mut Vec<(PathBuf, Entry)>) -> Result<()> {
        let m = std::fs::symlink_metadata(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let kind = if m.file_type().is_symlink() {
            Kind::Link
        } else if m.is_dir() {
            Kind::Dir
        } else if m.is_file() {
            Kind::File
        } else {
            return Ok(()); // sockets, pipes, devices
        };
        if !rel.is_empty() {
            out.push((
                path.to_path_buf(),
                Entry {
                    rel: rel.clone(),
                    kind,
                    size: if kind == Kind::File { m.len() } else { 0 },
                    mtime: mtime_of(&m),
                    mode: mode_of(&m),
                },
            ));
        }
        if kind == Kind::Dir {
            let mut children: Vec<_> = std::fs::read_dir(path)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
                .flatten()
                .collect();
            children.sort_by_key(|e| e.file_name());
            for c in children {
                let name = c.file_name().to_string_lossy().into_owned();
                let r = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                walk(&c.path(), r, out)?;
            }
        }
        Ok(())
    }
    let mut out = vec![];
    for s in sources {
        let (_, name) = split_path(s);
        let path = Path::new(s.trim_end_matches('/'));
        let path = if path.as_os_str().is_empty() {
            Path::new("/")
        } else {
            path
        };
        if !path.exists() && std::fs::symlink_metadata(path).is_err() {
            bail!("{s}: no such file or directory");
        }
        // `cp . node:/x` copies what is in it.
        walk(path, if name == "." { String::new() } else { name }, &mut out)?;
    }
    if out.iter().any(|(_, e)| e.rel.contains('\n')) {
        bail!("file names with line breaks can't be copied");
    }
    Ok(out)
}

/// Bytes through, for one target: on the shared progress bar, and for telling whether a try
/// got anywhere.
#[derive(Clone)]
struct Tally {
    bar: Option<Arc<AtomicU64>>,
    /// The bar's count of what was there already.
    bar_there: Option<Arc<AtomicU64>>,
    /// This target's part of the bar (taken back before a new try counts again).
    mine: Arc<AtomicU64>,
    /// Bytes that actually went through the network, over all tries.
    moved: Arc<AtomicU64>,
    started: Arc<std::sync::atomic::AtomicBool>,
}

impl Tally {
    fn new(p: Option<&Progress>) -> Tally {
        Tally {
            bar: p.map(|p| p.done.clone()),
            bar_there: p.map(|p| p.there.clone()),
            mine: Arc::new(AtomicU64::new(0)),
            moved: Arc::new(AtomicU64::new(0)),
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// A new try: what is already there counts as done. (On the first try that is what was
    /// there before this command; what an earlier try sent stays counted as sent.)
    fn restart(&self, there: u64) {
        let old = self.mine.swap(there, Ordering::Relaxed);
        if let Some(b) = &self.bar {
            b.fetch_sub(old, Ordering::Relaxed);
            b.fetch_add(there, Ordering::Relaxed);
        }
        if !self.started.swap(true, Ordering::Relaxed)
            && let Some(b) = &self.bar_there
        {
            b.fetch_add(there, Ordering::Relaxed);
        }
    }

    fn add(&self, n: u64) {
        self.mine.fetch_add(n, Ordering::Relaxed);
        self.moved.fetch_add(n, Ordering::Relaxed);
        if let Some(b) = &self.bar {
            b.fetch_add(n, Ordering::Relaxed);
        }
    }

    fn reader<R: Read>(&self, inner: R) -> Tallied<R> {
        Tallied { inner, t: self.clone() }
    }
}

struct Tallied<R> {
    inner: R,
    t: Tally,
}

impl<R: Read> Read for Tallied<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.t.add(k as u64);
        Ok(k)
    }
}

/// How a step ended.
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// Killed: nothing moved for the stall time (a connection that hangs).
    stalled: bool,
    /// Ended by a signal (ssh killed).
    signaled: bool,
    /// What the local side of the stream reported (unpacking, writing).
    local_err: Option<String>,
}

impl Outcome {
    fn ok(&self) -> bool {
        self.code == Some(0) && self.local_err.is_none()
    }

    /// The connection broke or hung (ssh exits with 255): worth another try.
    fn broken(&self) -> bool {
        self.code == Some(255) || self.stalled || self.signaled
    }

    fn error(&self, what: &str) -> String {
        let mut s = self.stderr.trim().to_string();
        if let Some(e) = &self.local_err {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(e);
        }
        if self.stalled {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str("nothing came through for a while");
        }
        if s.is_empty() {
            s = match self.code {
                Some(c) => format!("exit {c}"),
                None => "failed".into(),
            };
        }
        format!("{what}: {s}")
    }
}

type Sink = Box<dyn FnOnce(std::process::ChildStdout) -> Result<(), String> + Send>;

/// Runs `cmd` with `input` on its stdin and its stdout into `sink` (else kept, up to 1 MB),
/// killing it once `moved` stays the same for `stall`.
fn run_watched(
    mut cmd: Command,
    input: Option<Box<dyn Read + Send>>,
    sink: Option<Sink>,
    moved: &AtomicU64,
    stall: Duration,
) -> Outcome {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                code: None,
                stdout: String::new(),
                stderr: format!("cannot start: {e}"),
                stalled: false,
                signaled: false,
                local_err: None,
            };
        }
    };
    if let (Some(mut input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut input, &mut stdin);
        });
    }
    let stdout = child.stdout.take().unwrap();
    let out = std::thread::spawn(move || -> (String, Option<String>) {
        match sink {
            Some(sink) => (String::new(), sink(stdout).err()),
            None => {
                let mut buf = vec![];
                let mut s = stdout;
                let _ = s.by_ref().take(super::MAX_OUTPUT as u64).read_to_end(&mut buf);
                let _ = std::io::copy(&mut s, &mut std::io::sink());
                (String::from_utf8_lossy(&buf).into_owned(), None)
            }
        }
    });
    let mut stderr = child.stderr.take().unwrap();
    let err = std::thread::spawn(move || {
        let mut buf = vec![];
        let _ = stderr.by_ref().take(64 << 10).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut last = moved.load(Ordering::Relaxed);
    let mut since = Instant::now();
    let mut stalled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                let now = moved.load(Ordering::Relaxed);
                if now != last {
                    last = now;
                    since = Instant::now();
                } else if since.elapsed() >= stall {
                    stalled = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let (stdout, local_err) = out.join().unwrap_or_default();
    Outcome {
        code: status.and_then(|s| s.code()),
        signaled: status.is_some_and(|s| s.code().is_none()),
        stdout,
        stderr: err.join().unwrap_or_default(),
        stalled,
        local_err,
    }
}

/// A failed try: its message, and whether another one may help.
struct Failed {
    msg: String,
    retry: bool,
}

impl From<String> for Failed {
    fn from(msg: String) -> Failed {
        Failed { msg, retry: false }
    }
}

fn step(o: Outcome, what: &str) -> Result<Outcome, Failed> {
    if o.ok() {
        Ok(o)
    } else {
        Err(Failed {
            msg: o.error(what),
            retry: o.broken(),
        })
    }
}

/// Tries `attempt` until it gets through: again after a lost connection, as long as tries move
/// data or the stall time hasn't passed without any.
fn with_retries(
    node: &NodeView,
    stall: Duration,
    tally: &Tally,
    mut attempt: impl FnMut() -> Result<(), Failed>,
) -> RunResult {
    let started = Instant::now();
    let mut stuck = 0;
    let mut progress_at = Instant::now();
    loop {
        let before = tally.moved.load(Ordering::Relaxed);
        let r = attempt();
        let result = |ok: bool, stderr: String| RunResult {
            node: node.name.clone(),
            ok,
            exit_code: Some(if ok { 0 } else { 1 }),
            stdout: String::new(),
            stderr,
            duration_ms: started.elapsed().as_millis() as u64,
        };
        let f = match r {
            Ok(()) => return result(true, String::new()),
            Err(f) => f,
        };
        if tally.moved.load(Ordering::Relaxed) != before {
            stuck = 0;
            progress_at = Instant::now();
        } else {
            stuck += 1;
        }
        if !f.retry || stuck >= STUCK_TRIES || progress_at.elapsed() >= stall {
            let hint = if f.retry {
                "\n(what came through is kept: the same command again continues from there)"
            } else {
                ""
            };
            return result(false, format!("{}{hint}", f.msg));
        }
        let wait = [2, 5, 10, 30][(stuck as usize).min(3)];
        let first = f.msg.lines().last().unwrap_or("").trim();
        eprintln!(
            "\r\x1b[K{}: connection lost ({first}) - continuing in {wait}s",
            node.name
        );
        std::thread::sleep(Duration::from_secs(wait));
    }
}

/// `stat` the same on GNU, busybox and BSD/macOS: `$o "$f"` with the fields given for each.
fn stat_fmt(gnu: &str, bsd: &str) -> String {
    format!(
        "if stat -c %s . >/dev/null 2>&1; then o=-c; f={}; else o=-f; f={}; fi",
        sh_quote(gnu),
        sh_quote(bsd)
    )
}

/// `./name` (a name with a leading `-` is no option then), or `.` for the directory itself.
fn dot(rel: &str) -> String {
    if rel.is_empty() { ".".into() } else { format!("./{rel}") }
}

fn join_dir(dir: &str, rel_dir: &str) -> String {
    if rel_dir.is_empty() {
        dir.to_string()
    } else {
        format!("{}/{rel_dir}", dir.trim_end_matches('/'))
    }
}

/// Copies local `sources` into directory `dest` on every target.
pub fn upload(
    targets: &[NodeView],
    remote: &Remote,
    sources: &[String],
    dest: &str,
    progress: Option<&Progress>,
) -> Result<Vec<RunResult>> {
    let entries = scan(sources)?;
    remote.log_in(targets);
    let total: u64 = entries.iter().map(|(_, e)| e.size).sum();
    if let Some(p) = progress {
        p.add_total(total * targets.len() as u64);
    }
    let roots: Vec<String> = {
        let mut r: Vec<String> = entries
            .iter()
            .map(|(_, e)| e.rel.split('/').next().unwrap_or("").to_string())
            .collect();
        r.dedup();
        r
    };
    Ok(super::parallel(targets, |n| {
        let tally = Tally::new(progress);
        let stall = remote.timeout;
        with_retries(n, stall, &tally, || {
            upload_once(n, remote, &entries, &roots, dest, &tally, stall)
        })
    }))
}

fn upload_once(
    n: &NodeView,
    remote: &Remote,
    entries: &[(PathBuf, Entry)],
    roots: &[String],
    dest: &str,
    tally: &Tally,
    stall: Duration,
) -> Result<(), Failed> {
    // What is there already (files only: sizes and times).
    let have: HashMap<String, (u64, i64)> = if roots.is_empty() {
        HashMap::new()
    } else {
        let script = format!(
            "cd {} 2>/dev/null || exit 0\n{}\nfind {} -type f -exec stat $o \"$f\" {{}} + 2>/dev/null\nexit 0",
            sh_path(dest),
            stat_fmt("%s %Y %n", "%z %m %N"),
            roots.iter().map(|r| sh_quote(&dot(r))).collect::<Vec<_>>().join(" ")
        );
        let o = step(
            run_watched(remote.command(n, &script), None, None, &tally.moved, stall),
            "looking at what is there",
        )?;
        o.stdout
            .lines()
            .filter_map(|l| {
                let mut it = l.splitn(3, ' ');
                let size = it.next()?.parse().ok()?;
                let mtime = it.next()?.parse().ok()?;
                let path = it.next()?;
                Some((path.strip_prefix("./").unwrap_or(path).to_string(), (size, mtime)))
            })
            .collect()
    };
    let mut small = vec![];
    let mut big = vec![];
    let mut there = 0;
    for (path, e) in entries {
        if e.kind != Kind::File {
            small.push((path, e));
            continue;
        }
        if have.get(&e.rel) == Some(&(e.size, e.mtime)) {
            there += e.size;
        } else if e.size >= BIG {
            let off = have
                .get(&part_rel(&e.rel, e.size, e.mtime))
                .map(|p| p.0)
                .filter(|&o| o <= e.size)
                .unwrap_or(0);
            there += off;
            big.push((path, e, off));
        } else {
            small.push((path, e));
        }
    }
    tally.restart(there);

    // Directories, links and small files: one tar stream.
    if !small.is_empty() {
        let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
        let list: Vec<(PathBuf, String)> = small.iter().map(|(p, e)| ((*p).clone(), e.rel.clone())).collect();
        let builder = std::thread::spawn(move || -> Result<(), String> {
            let mut b = tar::Builder::new(writer);
            b.follow_symlinks(false);
            for (p, rel) in &list {
                b.append_path_with_name(p, rel)
                    .map_err(|e| format!("{}: {e}", p.display()))?;
            }
            b.finish().map_err(|e| e.to_string())
        });
        let script = format!("mkdir -p {d} && tar -C {d} -xf -", d = sh_path(dest));
        let o = run_watched(
            remote.command(n, &script),
            Some(Box::new(tally.reader(reader))),
            None,
            &tally.moved,
            stall,
        );
        let built = builder.join().unwrap_or(Err("tar stream".into()));
        if !o.broken()
            && let Err(e) = built
        {
            return Err(e.into());
        }
        step(o, "copying")?;
    }

    // Big files one by one, each continuing its partial file.
    for (path, e, off) in big {
        let (rel_dir, name) = match e.rel.rsplit_once('/') {
            Some((d, n)) => (d, n),
            None => ("", e.rel.as_str()),
        };
        let part = part_rel(name, e.size, e.mtime);
        let p = sh_quote(&part);
        let clean = if off == 0 {
            format!("rm -f -- {}*{} ; ", sh_quote(&part_prefix(name)), sh_quote(PART))
        } else {
            String::new()
        };
        let script = format!(
            "mkdir -p {d} && cd {d} && {clean}cat >> {p} && [ \"$(wc -c < {p} | tr -d ' ')\" = {size} ] && \
             chmod {mode:o} {p} && TZ=UTC0 touch -t {stamp} {p} && mv -f -- {p} {name}",
            d = sh_path(&join_dir(dest, rel_dir)),
            size = e.size,
            mode = e.mode,
            stamp = touch_stamp(e.mtime),
            name = sh_quote(&dot(name)),
        );
        let mut f = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        f.seek(SeekFrom::Start(off))
            .map_err(|err| format!("{}: {err}", path.display()))?;
        let input = tally.reader(f.take(e.size - off));
        let o = run_watched(
            remote.command(n, &script),
            Some(Box::new(input)),
            None,
            &tally.moved,
            stall,
        );
        step(o, &e.rel)?;
    }
    Ok(())
}

/// A path from the other side as a path below `dir`, or None if it would lead out of it.
fn inside(dir: &Path, rel: &str) -> Option<PathBuf> {
    let mut p = dir.to_path_buf();
    for c in rel.split('/') {
        if c.is_empty() || c == "." || c == ".." || c.contains('\\') {
            return None;
        }
        p.push(c);
    }
    Some(p)
}

/// Whether the other side may name `rel` when asked for `name`: that itself or something below
/// it (`.`: anything). It decides which files are written here.
fn asked_for(name: &str, rel: &str) -> bool {
    name == "." || rel == name || rel.strip_prefix(name).is_some_and(|r| r.starts_with('/'))
}

/// Unpacks the entries of `small` (listed before, relative to `dir`) from the other side's tar
/// stream; whatever else is in it is left out: a link it adds could lead the files written
/// afterwards elsewhere.
fn unpack_listed(
    archive: &mut tar::Archive<impl Read>,
    dir: &Path,
    small: &HashMap<String, Kind>,
) -> Result<(), String> {
    let plain = |p: &Path| {
        let p = p.to_string_lossy().into_owned();
        p.strip_prefix("./").map(String::from).unwrap_or(p)
    };
    for entry in archive.entries().map_err(|e| format!("unpacking: {e}"))? {
        let mut entry = entry.map_err(|e| format!("unpacking: {e}"))?;
        let rel = plain(&entry.path().map_err(|e| format!("unpacking: {e}"))?);
        let t = entry.header().entry_type();
        let ok = match small.get(&rel) {
            Some(Kind::Link) => t.is_symlink(),
            Some(Kind::File) if t.is_hard_link() => entry
                .link_name()
                .ok()
                .flatten()
                .is_some_and(|l| small.get(&plain(&l)) == Some(&Kind::File)),
            Some(Kind::File) => t.is_file() || t.is_gnu_sparse() || t.is_contiguous(),
            _ => false,
        };
        if ok && !entry.unpack_in(dir).map_err(|e| format!("unpacking {rel}: {e}"))? {
            return Err(format!("{rel}: refused (outside the destination)"));
        }
    }
    Ok(())
}

/// Opens a partial file: a new one, or (`more`) one to continue. Never through a link.
fn open_part(p: &Path, more: bool) -> Result<std::fs::File, String> {
    let mut o = std::fs::OpenOptions::new();
    if more {
        o.append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    } else {
        o.write(true).create_new(true);
    }
    let f = o.open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if !f.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("{}: not a regular file", p.display()));
    }
    Ok(f)
}

/// Creates the directories of `rel` below `dir`: existing ones must be directories, not links
/// (which could lead elsewhere).
fn make_dirs(dir: &Path, rel: &str) -> Result<(), String> {
    let mut p = dir.to_path_buf();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{}: not a directory", p.display())),
            Err(_) => std::fs::create_dir(&p).map_err(|e| format!("{}: {e}", p.display()))?,
        }
    }
    Ok(())
}

/// The listing of `source` on the other side: entries relative to the source's parent.
fn parse_listing(out: &str) -> Result<Vec<Entry>, String> {
    let mut v = vec![];
    for l in out.lines() {
        let f: Vec<&str> = l.splitn(5, '|').collect();
        let [kind, size, mtime, mode, path] = f[..] else {
            return Err(format!(
                "unexpected listing line {l:?} (a file name with a line break?)"
            ));
        };
        let kind = kind.to_ascii_lowercase();
        let kind = if kind.contains("directory") {
            Kind::Dir
        } else if kind.contains("symbolic") {
            Kind::Link
        } else if kind.contains("regular") {
            Kind::File
        } else {
            continue;
        };
        let rel = path.strip_prefix("./").unwrap_or(path);
        if rel == "." {
            continue;
        }
        v.push(Entry {
            rel: rel.to_string(),
            kind,
            size: size.parse().map_err(|_| format!("bad size in {l:?}"))?,
            mtime: mtime.parse().map_err(|_| format!("bad time in {l:?}"))?,
            mode: u32::from_str_radix(mode, 8).map_err(|_| format!("bad mode in {l:?}"))? & 0o777,
        });
    }
    Ok(v)
}

/// Copies `source` from every target into local directory `dest` (into `dest/<node>/` when
/// there are several targets).
pub fn download(
    targets: &[NodeView],
    remote: &Remote,
    source: &str,
    dest: &str,
    progress: Option<&Progress>,
) -> Result<Vec<RunResult>> {
    let several = targets.len() > 1;
    remote.log_in(targets);
    Ok(super::parallel(targets, |n| {
        let dir = PathBuf::from(if several {
            format!("{dest}/{}", n.name)
        } else {
            dest.to_string()
        });
        let tally = Tally::new(progress);
        let stall = remote.timeout;
        let mut counted = false;
        let mut warnings = String::new();
        let mut r = with_retries(n, stall, &tally, || {
            download_once(
                n,
                remote,
                source,
                &dir,
                &tally,
                stall,
                progress,
                &mut counted,
                &mut warnings,
            )
        });
        if !warnings.trim().is_empty() {
            r.ok = false;
            r.exit_code = Some(1);
            r.stderr = format!("{}{}", warnings.trim_end(), if r.stderr.is_empty() { "" } else { "\n" }) + &r.stderr;
        }
        r
    }))
}

#[allow(clippy::too_many_arguments)]
fn download_once(
    n: &NodeView,
    remote: &Remote,
    source: &str,
    dir: &Path,
    tally: &Tally,
    stall: Duration,
    progress: Option<&Progress>,
    counted: &mut bool,
    warnings: &mut String,
) -> Result<(), Failed> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (parent, name) = split_path(source);
    let cd = format!("cd {} || exit 1", sh_path(&parent));
    let script = format!(
        "{cd}\n{}\nfind -H {} -exec stat $o \"$f\" {{}} +",
        stat_fmt("%F|%s|%Y|%a|%n", "%HT|%z|%m|%Lp|%N"),
        sh_quote(&dot(if name == "." { "" } else { &name }))
    );
    let o = run_watched(remote.command(n, &script), None, None, &tally.moved, stall);
    if o.broken() || o.stdout.is_empty() {
        step(o, "listing")?;
        return Err(format!("{source}: nothing there").into());
    }
    // Unreadable parts: copy the rest, and report them.
    *warnings = if o.code == Some(0) {
        String::new()
    } else {
        o.stderr.clone()
    };
    let entries = parse_listing(&o.stdout)?;
    let entries: Vec<Entry> = entries
        .into_iter()
        .map(|mut e| {
            // `cp node:/dir .` makes ./dir; `cp node:. .` the contents.
            if name == "." {
                e.rel = e.rel.trim_start_matches("./").to_string();
            }
            e
        })
        // (another copy's partial files, there)
        .filter(|e| !e.rel.ends_with(PART))
        .collect();
    for e in &entries {
        if !asked_for(&name, &e.rel) {
            return Err(format!("{}: refused ({} was asked for)", e.rel, name).into());
        }
        if inside(dir, &e.rel).is_none() {
            return Err(format!("{}: refused (outside the destination)", e.rel).into());
        }
    }
    if !*counted {
        if let Some(p) = progress {
            p.add_total(entries.iter().map(|e| e.size).sum());
        }
        *counted = true;
    }
    let mut small = vec![];
    let mut big = vec![];
    let mut there = 0;
    for e in &entries {
        let local = inside(dir, &e.rel).unwrap();
        match e.kind {
            Kind::Dir => make_dirs(dir, &e.rel)?,
            Kind::Link => small.push(e),
            Kind::File => {
                let same = std::fs::symlink_metadata(&local)
                    .is_ok_and(|m| m.is_file() && m.len() == e.size && mtime_of(&m) == e.mtime);
                if same {
                    there += e.size;
                } else if e.size >= BIG {
                    let part = inside(dir, &part_rel(&e.rel, e.size, e.mtime)).unwrap();
                    let off = std::fs::symlink_metadata(&part)
                        .ok()
                        .filter(|m| m.is_file() && m.len() <= e.size)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    there += off;
                    big.push((e, off));
                } else {
                    small.push(e);
                }
            }
        }
    }
    tally.restart(there);

    // Links and small files: one tar stream, unpacked here (nothing outside `dir`, no owners or
    // setuid bits from the other node).
    if !small.is_empty() {
        let list: Vec<u8> = small
            .iter()
            .flat_map(|e| format!("./{}\0", e.rel).into_bytes())
            .collect();
        let script = format!("{cd}\ntar -cf - --null -T -");
        let to = dir.to_path_buf();
        let t = tally.clone();
        let listed: HashMap<String, Kind> = small.iter().map(|e| (e.rel.clone(), e.kind)).collect();
        let sink: Sink = Box::new(move |out| {
            let mut archive = tar::Archive::new(t.reader(out));
            archive.set_preserve_permissions(false);
            archive.set_preserve_ownerships(false);
            archive.set_unpack_xattrs(false);
            let r = unpack_listed(&mut archive, &to, &listed);
            let _ = std::io::copy(&mut archive.into_inner(), &mut std::io::sink());
            r
        });
        let o = run_watched(
            remote.command(n, &script),
            Some(Box::new(std::io::Cursor::new(list))),
            Some(sink),
            &tally.moved,
            stall,
        );
        step(o, "copying")?;
    }

    for (e, off) in big {
        let local = inside(dir, &e.rel).unwrap();
        let part = inside(dir, &part_rel(&e.rel, e.size, e.mtime)).unwrap();
        if let Some((d, _)) = e.rel.rsplit_once('/') {
            make_dirs(dir, d)?;
        }
        if off == 0 {
            // Partial files of an earlier version of this file.
            let (d, nm) = (part.parent().unwrap_or(dir), e.rel.rsplit('/').next().unwrap_or(""));
            let prefix = part_prefix(nm);
            if let Ok(rd) = std::fs::read_dir(d) {
                for x in rd.flatten() {
                    let f = x.file_name().to_string_lossy().into_owned();
                    if f.starts_with(&prefix) && f.ends_with(PART) {
                        let _ = std::fs::remove_file(x.path());
                    }
                }
            }
        }
        let script = format!("{cd}\ntail -c +{} -- {}", off + 1, sh_quote(&dot(&e.rel)));
        let p = part.clone();
        let t = tally.clone();
        let want = e.size - off;
        let sink: Sink = Box::new(move |out| {
            let mut f = open_part(&p, off > 0)?;
            std::io::copy(&mut t.reader(out).take(want), &mut f).map_err(|e| format!("{}: {e}", p.display()))?;
            f.flush().map_err(|e| e.to_string())
        });
        let o = run_watched(remote.command(n, &script), None, Some(sink), &tally.moved, stall);
        step(o, &e.rel)?;
        let got = std::fs::symlink_metadata(&part).map(|m| m.len()).unwrap_or(0);
        if got != e.size {
            return Err(format!("{}: {got} of {} bytes (changed on {}?)", e.rel, e.size, n.name).into());
        }
        let f = open_part(&part, true)?;
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(e.mtime.max(0) as u64));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(e.mode));
        }
        drop(f);
        std::fs::rename(&part, &local).map_err(|err| format!("{}: {err}", local.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_on_the_node() {
        // `node:~` is the home directory there, not a directory named `~`.
        let remote = |s: &str| match super::super::parse_place(s) {
            super::super::Place::Remote(_, p) => p,
            super::super::Place::Local(_) => panic!("{s} is remote"),
        };
        assert_eq!(remote("pc:~"), "~/.");
        assert_eq!(remote("pc:~/"), "~/.");
        assert_eq!(remote("pc:~/videos"), "~/videos");
        assert_eq!(sh_path("~/."), "~/.");
        assert_eq!(sh_path("~/my videos"), "~/'my videos'");
        assert_eq!(sh_path("~"), "~");
        assert_eq!(sh_path("~bob/x"), "'~bob/x'");
        assert_eq!(sh_path("/data/x"), "/data/x");
        assert_eq!(sh_path(&join_dir("~/.", "a")), "~/./a");
        let (parent, name) = split_path("~/.");
        assert_eq!((parent.as_str(), name.as_str()), ("~", "."));
        let o = std::process::Command::new("sh")
            .args(["-c", &format!("echo {}", sh_path("~/my videos"))])
            .env("HOME", "/h")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "/h/my videos");
    }

    #[test]
    fn stamps() {
        assert_eq!(touch_stamp(0), "197001010000.00");
        assert_eq!(touch_stamp(1_765_380_000), "202512101520.00");
        assert_eq!(touch_stamp(951_782_400), "200002290000.00");
    }

    #[test]
    fn parts() {
        assert_eq!(part_rel("a/b.bin", 5, 7), "a/.b.bin.5-7.meshvpn-part");
        assert_eq!(part_rel("b", 5, 7), ".b.5-7.meshvpn-part");
        assert!(part_prefix(&"x".repeat(300)).len() < 200);
    }

    #[test]
    fn listing() {
        let gnu = "directory|4096|1700000000|755|./d\nregular file|12|1700000001|644|./d/a|b\n\
                   symbolic link|3|1700000002|777|./d/l\nfifo|0|1|644|./d/p\n";
        let v = parse_listing(gnu).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(
            (v[1].rel.as_str(), v[1].kind, v[1].size, v[1].mode),
            ("d/a|b", Kind::File, 12, 0o644)
        );
        let bsd = "Regular File|12|1700000001|644|./a\n";
        assert_eq!(parse_listing(bsd).unwrap()[0].kind, Kind::File);
        assert!(parse_listing("garbage").is_err());
    }

    /// The other side decides what its tar stream holds, not what is written here.
    #[cfg(unix)]
    #[test]
    fn unpacks_only_what_was_listed() {
        let base = std::env::temp_dir().join(format!("meshvpn-cp-{:x}", rand::random::<u64>()));
        let dir = base.join("dest");
        std::fs::create_dir_all(&dir).unwrap();
        let victim = base.join("victim");
        std::fs::write(&victim, "mine").unwrap();
        let part = part_rel("d/big", 9, 7);
        let mut b = tar::Builder::new(vec![]);
        let link = |b: &mut tar::Builder<Vec<u8>>, name: &str| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            b.append_link(&mut h, name, &victim).unwrap();
        };
        let file = |b: &mut tar::Builder<Vec<u8>>, name: &str| {
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            b.append_data(&mut h, name, &b"hi"[..]).unwrap();
        };
        link(&mut b, &part);
        file(&mut b, "./d/a");
        file(&mut b, "./d/unasked");
        link(&mut b, "./d/b"); // listed as a file
        link(&mut b, "./d/l");
        let listed = HashMap::from([
            ("d/a".to_string(), Kind::File),
            ("d/b".to_string(), Kind::File),
            ("d/l".to_string(), Kind::Link),
        ]);
        let bytes = b.into_inner().unwrap();
        unpack_listed(&mut tar::Archive::new(&bytes[..]), &dir, &listed).unwrap();
        let there = |n: &str| std::fs::symlink_metadata(dir.join(n)).is_ok();
        assert_eq!(std::fs::read(dir.join("d/a")).unwrap(), b"hi");
        assert!(there("d/l"));
        assert!(!there("d/unasked") && !there("d/b") && !there(&part));

        // A partial file that is a link is not written through, new or continued.
        std::os::unix::fs::symlink(&victim, dir.join(&part)).unwrap();
        assert!(open_part(&dir.join(&part), true).is_err());
        assert!(open_part(&dir.join(&part), false).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"mine");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn only_what_was_asked_for() {
        assert!(asked_for("d", "d") && asked_for("d", "d/a") && asked_for(".", "x/y"));
        assert!(!asked_for("d", "dd") && !asked_for("d", ".bashrc") && !asked_for("d", "e/d"));
    }

    #[test]
    fn stays_inside() {
        let d = Path::new("/x");
        assert!(inside(d, "a/b").is_some());
        assert!(inside(d, "a/../../etc").is_none());
        assert!(inside(d, "/etc").is_none());
    }
}
