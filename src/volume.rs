//! Volumes: storage made of the disks of a group of nodes (prototype).
//!
//! An admin makes a volume for a group of nodes (`meshvpn volume create NAME --nodes a,b,c`),
//! optionally filled from network storage that every node of the group has mounted at the same
//! path (`--from /mnt/lustre/imagenet`). The definition is an admin-signed document. The
//! volume's file list (the manifest) is kept by one node of the group, the lead, which numbers
//! its versions; the others follow it. The lead is the first node of the group (in its order)
//! that answers, if most of the group's nodes take it as theirs: when it is gone, the next one
//! takes over (with three nodes or more), after bringing its list up to the newest any of them
//! has. A change counts once most of the nodes have it, so the next lead has it too.
//!
//! Files are cut into chunks of 4 MB. Which nodes keep a chunk follows from the node ids and
//! the file's id alone (rendezvous hashing). Files copied in (`meshvpn volume cp`, from any
//! member - a laptop too) go straight to those nodes, in `copies` copies (2 by default: there is
//! nothing behind them); then the lead takes them into the file list. Files from the
//! network storage are copied by each node itself, its share of them, all nodes at once; until
//! then, and when that node is offline, they are read from the storage.
//!
//! Every node of the group mounts the volume read-only (FUSE) at `/volumes/NAME`, without root
//! at `~/volumes/NAME`: a chunk comes from its own disk or from a node that keeps it (chunk
//! server, port 7871, over the LAN where there is one). The kernel's page cache keeps what was
//! read in RAM. Files change only by `volume cp` and `volume rm`, never by writing into the
//! mount: every node sees the same files.

pub mod fuse;

use crate::keys::NodeId;
use crate::node::Node;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tracing::{info, warn};

/// Document kind of a volume's definition: `volume/<name>`.
pub const KIND_PREFIX: &str = "volume/";
const CHUNK: u64 = 4 << 20;
const STAGE_THREADS: usize = 8;
const FUSE_THREADS: usize = 16;
const MAX_FILES: usize = 20_000_000;
const MAX_NODES: usize = 256;
/// Chunks no file refers to are deleted after this long (an upload may not have committed yet).
const GC_AFTER: Duration = Duration::from_secs(3600);
/// ... and after this long whatever else is being copied in.
const STALE_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);
/// Files a commit may add at most (an upload sends more in several).
const COMMIT_FILES: usize = 5000;

/// A volume as the admins defined it (the data of its document).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Def {
    pub name: String,
    /// The nodes whose disks hold it; the first one keeps the file list.
    pub nodes: Vec<NodeId>,
    /// Network storage it was filled from (the same path on every node of the group).
    #[serde(default)]
    pub source: Option<String>,
    /// Copies of each chunk of a file copied in.
    pub copies: u8,
    /// When it was made (ms): a volume made again under the same name is another one.
    pub created: u64,
    #[serde(default)]
    pub removed: bool,
}

impl Def {
    /// This volume, as distinct from an earlier one of the same name.
    pub fn key(&self) -> String {
        format!("{}-{}", self.name, self.created)
    }

    /// The node that reads the storage's file list when the volume is made.
    pub fn keeper(&self) -> NodeId {
        self.nodes[0]
    }

    /// Nodes that make a majority of the group.
    fn majority(&self) -> usize {
        self.nodes.len() / 2 + 1
    }

    pub fn mount(&self) -> PathBuf {
        mount_root().join(&self.name)
    }

    fn store_dir(&self) -> PathBuf {
        store_root().join(self.key())
    }

    pub fn check(&self) -> Result<()> {
        valid_name(&self.name)?;
        if self.nodes.is_empty() || self.nodes.len() > MAX_NODES {
            bail!("a volume needs 1 to {MAX_NODES} nodes");
        }
        if self.copies == 0 || self.copies as usize > self.nodes.len().min(8) {
            bail!("copies: 1 to the number of nodes (at most 8)");
        }
        if self.source.as_ref().is_some_and(|s| !s.starts_with('/')) {
            bail!("the source must be an absolute path");
        }
        Ok(())
    }
}

pub fn valid_name(name: &str) -> Result<()> {
    let ok = (1..=48).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b));
    if !ok {
        bail!("volume names are 1 to 48 of a-z, 0-9, '-', '_', '.' (not starting with '.')");
    }
    Ok(())
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// `/volumes`, without root `~/volumes`.
pub fn mount_root() -> PathBuf {
    if crate::config::rootless() {
        home().join("volumes")
    } else {
        PathBuf::from("/volumes")
    }
}

fn store_root() -> PathBuf {
    if crate::config::rootless() {
        std::env::var_os("XDG_CACHE_HOME")
            .map_or_else(|| home().join(".cache"), PathBuf::from)
            .join("meshvpn/volumes")
    } else {
        PathBuf::from("/var/lib/meshvpn/volumes")
    }
}

/// The files of a volume, in one version.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Manifest {
    pub volume: String,
    pub version: u64,
    pub chunk: u64,
    /// Sorted by path.
    pub files: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// Relative, with `/`.
    pub path: String,
    /// 32 hex digits; a file copied in again gets a new one.
    pub id: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// The account that copied it in (resolved to its uid on each node); it and root may
    /// replace or remove the file. None: from the storage, with the storage's uid and gid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// From the network storage (read there until it is copied, and when its node is offline).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub src: bool,
    /// BLAKE3 of each chunk (hex), for files copied in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hashes: Vec<String>,
}

impl Entry {
    fn id128(&self) -> u128 {
        u128::from_str_radix(&self.id, 16).unwrap_or(0)
    }
}

/// Names in a path at most, and bytes in one (as Linux file systems have it).
const MAX_DEPTH: usize = 64;
const MAX_NAME: usize = 255;

fn valid_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 4096
        && !p.contains('\0')
        && p.split('/').count() <= MAX_DEPTH
        && !p
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == ".." || c.len() > MAX_NAME)
}

/// Is `path` one of `paths`, or in a directory that is?
fn covered(paths: &HashSet<&str>, path: &str) -> bool {
    !paths.is_empty() && (paths.contains(path) || path.match_indices('/').any(|(i, _)| paths.contains(&path[..i])))
}

impl Manifest {
    fn validate(&self) -> Result<()> {
        if !(64 * 1024..=64 * 1024 * 1024).contains(&self.chunk) || self.files.len() > MAX_FILES {
            bail!("bad file list");
        }
        if self.version > MAX_VERSION {
            bail!("bad file list (version)");
        }
        let mut ids = HashSet::with_capacity(self.files.len());
        let mut size = 0usize;
        for f in &self.files {
            check_entry(f, self.chunk)?;
            // One entry per id: rights are checked on the entry of the id that is read.
            if !ids.insert(f.id128()) {
                bail!("bad file list: {} has the id of another file", f.path);
            }
            size += entry_size(f);
        }
        if size > MAX_LIST_BYTES {
            bail!("the file list is too large ({} MB)", size >> 20);
        }
        Ok(())
    }

    fn chunks(&self, f: &Entry) -> u64 {
        f.size.div_ceil(self.chunk)
    }

    fn chunk_len(&self, f: &Entry, c: u64) -> u64 {
        f.size.saturating_sub(c * self.chunk).min(self.chunk)
    }

    /// Applies a commit (files copied in, paths removed); the version goes up by one.
    fn apply(&mut self, c: &Commit) -> Result<()> {
        if c.add.len() > COMMIT_FILES || c.remove.len() > COMMIT_FILES {
            bail!("too many files in one commit");
        }
        if c.add.is_empty() && c.remove.is_empty() {
            bail!("nothing to change");
        }
        // A file copied in has an id of its own: never one the list has (whose chunks are
        // another file's, and its rights).
        let mut ids: HashSet<u128> = self.files.iter().map(Entry::id128).collect();
        for e in &c.add {
            check_entry(e, self.chunk)?;
            if e.src {
                bail!("{}: files copied in are not from the storage", e.path);
            }
            if !ids.insert(e.id128()) {
                bail!("{}: its id is in use", e.path);
            }
        }
        // Built aside: a commit that doesn't fit leaves the list as it was.
        let removed: HashSet<&str> = c.remove.iter().map(String::as_str).collect();
        let added: HashSet<&str> = c.add.iter().map(|e| e.path.as_str()).collect();
        let mut files: Vec<Entry> = self
            .files
            .iter()
            .filter(|f| !covered(&removed, &f.path) && !added.contains(f.path.as_str()))
            .cloned()
            .collect();
        files.extend(c.add.iter().cloned());
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if c.add.is_empty() && files.len() == self.files.len() {
            bail!("nothing to remove");
        }
        if files.iter().map(entry_size).sum::<usize>() > MAX_LIST_BYTES {
            bail!("the volume's file list would be too large: remove files first");
        }
        fuse::Tree::build(&files)?;
        let version = self.version + 1;
        if version > MAX_VERSION {
            bail!("the file list has too many versions");
        }
        self.files = files;
        self.version = version;
        Ok(())
    }
}

fn check_entry(f: &Entry, chunk: u64) -> Result<()> {
    // Lowercase only: one spelling per id (the store goes by the number).
    if !valid_path(&f.path) || f.id.len() != 32 || !f.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        bail!("bad entry {:?}", f.path);
    }
    if f.size > chunk * u64::from(u32::MAX) {
        bail!("{}: too large", f.path);
    }
    if !f.src && f.hashes.len() as u64 != f.size.div_ceil(chunk) {
        bail!("{}: the chunk list doesn't match the size", f.path);
    }
    Ok(())
}

/// About what an entry takes in the file list as sent (JSON).
fn entry_size(e: &Entry) -> usize {
    160 + e.path.len() + e.owner.as_ref().map_or(0, String::len) + 67 * e.hashes.len()
}

/// The file list as sent at most (every node fetches it whole), and its versions.
const MAX_LIST_BYTES: usize = 512 << 20;
const MAX_VERSION: u64 = 1 << 52;

/// Files copied in (`add`) and paths removed (files, or directories with everything in them).
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Commit {
    pub add: Vec<Entry>,
    pub remove: Vec<String>,
}

fn mtime_ns(m: &std::fs::Metadata) -> i64 {
    m.mtime() * 1_000_000_000 + m.mtime_nsec()
}

fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Lists the regular files under `root` (links and special files are left out: their count).
pub fn scan(root: &Path, volume: &str) -> Result<(Manifest, u64)> {
    fn walk(root: &Path, rel: &str, out: &mut Vec<Entry>, skipped: &mut u64, salt: &str) -> Result<()> {
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let file_name = e.file_name();
            let Some(n) = file_name.to_str() else {
                *skipped += 1;
                continue;
            };
            let p = if rel.is_empty() {
                n.to_string()
            } else {
                format!("{rel}/{n}")
            };
            // (deeper than a volume takes, or too long to open)
            if !valid_path(&p) {
                *skipped += 1;
                continue;
            }
            let m = match std::fs::symlink_metadata(e.path()) {
                Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                    *skipped += 1;
                    continue;
                }
                m => m?,
            };
            if m.is_dir() {
                walk(root, &p, out, skipped, salt)?;
            } else if m.is_file() {
                // The same id for the same path in this volume: a node that lists the files again
                // after a crash keeps the chunks it copied.
                let id = blake3::hash(format!("{salt}\0{p}").as_bytes()).to_hex()[..32].to_string();
                out.push(Entry {
                    path: p,
                    id,
                    size: m.len(),
                    mtime_ns: mtime_ns(&m),
                    mode: m.mode() & 0o7777,
                    uid: m.uid(),
                    gid: m.gid(),
                    owner: None,
                    src: true,
                    hashes: vec![],
                });
                if out.len() > MAX_FILES {
                    bail!("more than {MAX_FILES} files");
                }
            } else {
                *skipped += 1;
            }
        }
        Ok(())
    }
    let mut files = vec![];
    let mut skipped = 0;
    walk(root, "", &mut files, &mut skipped, volume)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((
        Manifest {
            volume: volume.into(),
            version: 1,
            chunk: CHUNK,
            files,
        },
        skipped,
    ))
}

/// Network and cluster file systems: a volume's source must be on one. An admin decides what a
/// volume is, but not to copy a node's local files (`/root`, `/etc`) to the other nodes.
pub fn network_fs(path: &Path) -> Result<bool> {
    const TYPES: &[u32] = &[
        0x6969,      // NFS
        0x517b,      // SMB
        0xff53_4d42, // CIFS
        0xfe53_4d42, // SMB2
        0x0bd0_0bd0, // Lustre
        0x4750_4653, // GPFS / Spectrum Scale
        0x00c3_6400, // CephFS
        0x1983_0326, // BeeGFS
        0x0102_1997, // 9p
        0x5346_414f, // AFS
        0x6573_5546, // FUSE (sshfs, JuiceFS, ...)
        0x7461_636f, // OCFS2
        0x0116_1970, // GFS2
    ];
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: zeroed is a valid statfs; the path is a valid C string; the result is checked.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        bail!("{}: {}", path.display(), std::io::Error::last_os_error());
    }
    Ok(TYPES.contains(&((s.f_type as u64) as u32)))
}

/// The `k` nodes that keep chunk `chunk` of file `id`, best first (rendezvous hashing: a node
/// more or less moves only the chunks it takes or had).
fn keepers(nodes: &[NodeId], id: u128, chunk: u64, k: usize) -> Vec<NodeId> {
    let mut scored: Vec<(u64, NodeId)> = nodes
        .iter()
        .map(|n| {
            let mut h = blake3::Hasher::new();
            h.update(&n.0);
            h.update(&id.to_le_bytes());
            h.update(&chunk.to_le_bytes());
            (u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap()), *n)
        })
        .collect();
    scored.sort_by_key(|s| std::cmp::Reverse(s.0));
    scored.into_iter().take(k.max(1)).map(|(_, n)| n).collect()
}

// --------------------------------------------------------------------------------- user rights

/// A local account: what the kernel checks file access with.
#[derive(Clone, Debug)]
pub struct Creds {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

/// The account `name` on this machine.
pub fn creds_of(name: &str) -> Option<Creds> {
    let c = std::ffi::CString::new(name).ok()?;
    // SAFETY: getpwnam_r with buffers of the given sizes; the results are checked.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwnam_r(c.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) != 0 || out.is_null() {
            return None;
        }
        let mut groups = vec![0 as libc::gid_t; 256];
        let mut n = groups.len() as libc::c_int;
        if libc::getgrouplist(c.as_ptr(), pw.pw_gid, groups.as_mut_ptr(), &mut n) < 0 {
            n = 0;
        }
        groups.truncate(n.max(0) as usize);
        Some(Creds {
            uid: pw.pw_uid,
            gid: pw.pw_gid,
            groups,
        })
    }
}

/// uid and gid of a file as this node shows them: the storage's, or its owner's here (an
/// account that doesn't exist here: nobody).
pub fn owner_ids(e: &Entry) -> (u32, u32) {
    type Ids = Option<(Instant, HashMap<String, (u32, u32)>)>;
    static CACHE: Mutex<Ids> = Mutex::new(None);
    let Some(name) = &e.owner else {
        return (e.uid, e.gid);
    };
    let mut c = CACHE.lock().unwrap();
    if c.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(60)) {
        *c = Some((Instant::now(), HashMap::new()));
    }
    let map = &mut c.as_mut().unwrap().1;
    *map.entry(name.clone())
        .or_insert_with(|| creds_of(name).map_or((65534, 65534), |c| (c.uid, c.gid)))
}

/// May `a` read `e`? As the kernel decides it for the mount: owner, group, others.
fn may_read(e: &Entry, a: &Creds) -> bool {
    if a.uid == 0 {
        return true;
    }
    let (uid, gid) = owner_ids(e);
    let bits = if a.uid == uid {
        e.mode >> 6
    } else if a.gid == gid || a.groups.contains(&gid) {
        e.mode >> 3
    } else {
        e.mode
    };
    bits & 0o4 != 0
}

/// May `a` replace or remove `e`? Its owner and root (directories are open to everyone with
/// access, as /tmp is: each changes only its own files).
fn may_change(e: &Entry, a: &Creds) -> bool {
    a.uid == 0 || owner_ids(e).0 == a.uid
}

/// Runs `f` with the file-system rights of `creds` (this thread only: Linux's fsuid, fsgid and
/// groups are per thread), so that the daemon opens and makes files as the user would - never
/// with root's rights on a user's behalf.
/// Fails if the switch didn't take (user namespaces, seccomp): never runs `f` as root then.
pub fn with_creds<T>(creds: Option<&Creds>, f: impl FnOnce() -> Result<T>) -> Result<T> {
    #[cfg(not(target_arch = "arm"))]
    use libc::{SYS_setfsgid as SETFSGID, SYS_setfsuid as SETFSUID, SYS_setgroups as SETGROUPS};
    #[cfg(target_arch = "arm")]
    use libc::{SYS_setfsgid32 as SETFSGID, SYS_setfsuid32 as SETFSUID, SYS_setgroups32 as SETGROUPS};
    let Some(c) = creds else { return f() };
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            // SAFETY: plain syscalls on this thread's credentials.
            unsafe {
                libc::syscall(SETFSUID, 0);
                libc::syscall(SETFSGID, 0);
                libc::syscall(SETGROUPS, 0, std::ptr::null::<libc::gid_t>());
            }
        }
    }
    let _back = Back;
    // SAFETY: as above; the groups outlive the call. The raw syscalls, not libc's wrappers:
    // those change every thread of the process. setfsuid/setfsgid report no errors: asked
    // with -1 they only say what is in force, which must be what was asked for.
    let ok = unsafe {
        libc::syscall(SETGROUPS, c.groups.len(), c.groups.as_ptr()) == 0 && {
            libc::syscall(SETFSGID, c.gid);
            libc::syscall(SETFSUID, c.uid);
            libc::syscall(SETFSGID, u32::MAX) as u32 == c.gid && libc::syscall(SETFSUID, u32::MAX) as u32 == c.uid
        }
    };
    if !ok {
        bail!("could not take on the user's rights (uid {}) here", c.uid);
    }
    f()
}

/// Who asks: a user (None: the node itself, for its own mount) on a node.
#[derive(Clone, Debug)]
pub struct Who {
    pub node: NodeId,
    pub user: Option<String>,
}

/// The account `who` works as on this node. Here: the user itself. From another node: the one
/// its SSH access here gives it (`meshvpn ssh allow`) - the account of the same name if it may
/// log in as that, else the first that isn't root, else root. Without SSH access, none: only
/// who could log in to a node works with its volumes.
///
/// Asked for every chunk a user reads: the answer is kept for `ACCOUNT_FOR` (a rule taken
/// back counts after that long).
fn account(node: &Node, who: &Who) -> Result<(String, Creds)> {
    type Known = HashMap<(NodeId, NodeId, String), (Instant, Result<(String, Creds), String>)>;
    static KNOWN: std::sync::LazyLock<Mutex<Known>> = std::sync::LazyLock::new(Mutex::default);
    let key = (node.id(), who.node, who.user.clone().unwrap_or_default());
    if let Some((at, r)) = KNOWN.lock().unwrap().get(&key)
        && at.elapsed() < ACCOUNT_FOR
    {
        return r.clone().map_err(|e| anyhow!(e));
    }
    let r = account_now(node, who).map_err(|e| format!("{e:#}"));
    let mut known = KNOWN.lock().unwrap();
    if known.len() >= 1024 {
        known.retain(|_, (at, _)| at.elapsed() < ACCOUNT_FOR);
        if known.len() >= 1024 {
            known.clear();
        }
    }
    known.insert(key, (Instant::now(), r.clone()));
    r.map_err(|e| anyhow!(e))
}

/// How long `account` keeps an answer.
const ACCOUNT_FOR: Duration = Duration::from_secs(10);

fn account_now(node: &Node, who: &Who) -> Result<(String, Creds)> {
    let user = who.user.clone().ok_or_else(|| anyhow!("no user"))?;
    if crate::config::rootless() {
        // A rootless install has one account, its own.
        let own = crate::sys::user_name_of(unsafe { libc::geteuid() }).ok_or_else(|| anyhow!("no account"))?;
        if who.node != node.id() && node.ssh_accounts(&who.node, &user).is_empty() {
            bail!(
                "{user}@{} has no SSH access to {}",
                node.node_names(&[who.node]).join(""),
                node.node_names(&[node.id()]).join("")
            );
        }
        let c = creds_of(&own).ok_or_else(|| anyhow!("no account {own}"))?;
        return Ok((own, c));
    }
    if who.node == node.id() {
        let c = creds_of(&user).ok_or_else(|| anyhow!("no account {user} here"))?;
        return Ok((user, c));
    }
    let mut accounts: Vec<(String, Creds)> = node
        .ssh_accounts(&who.node, &user)
        .into_iter()
        .filter_map(|a| creds_of(&a).map(|c| (a, c)))
        .collect();
    if accounts.is_empty() {
        bail!(
            "{user}@{} has no SSH access to {} (meshvpn ssh allow there)",
            node.node_names(&[who.node]).join(""),
            node.node_names(&[node.id()]).join("")
        );
    }
    accounts.sort_by_key(|(a, c)| (*a != user, c.uid == 0, a.clone()));
    Ok(accounts.swap_remove(0))
}

// ---------------------------------------------------------------------------------- the store

/// A node's chunks of one volume: `<dir>/<file id>/<chunk>`, written to a temporary name and
/// renamed (a crash leaves no half chunk under a real name).
struct Store {
    dir: PathBuf,
    have: RwLock<HashSet<(u128, u32)>>,
    /// When a chunk last came in (or the store was opened): while they come, an upload may be
    /// on its way.
    last_put: Mutex<Instant>,
}

impl Store {
    fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let mut have = HashSet::new();
        for d in std::fs::read_dir(dir)?.flatten() {
            let Some(id) = d.file_name().to_str().and_then(|n| u128::from_str_radix(n, 16).ok()) else {
                continue;
            };
            for c in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let name = c.file_name();
                let name = name.to_string_lossy();
                match name.parse::<u32>() {
                    Ok(n) => {
                        have.insert((id, n));
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(c.path()); // a temporary one
                    }
                }
            }
        }
        Ok(Store {
            dir: dir.into(),
            have: RwLock::new(have),
            last_put: Mutex::new(Instant::now()),
        })
    }

    fn path(&self, id: u128, chunk: u32) -> PathBuf {
        self.dir.join(format!("{id:032x}")).join(chunk.to_string())
    }

    fn has(&self, id: u128, chunk: u32) -> bool {
        self.have.read().unwrap().contains(&(id, chunk))
    }

    fn put(&self, id: u128, chunk: u32, bytes: &[u8]) -> Result<()> {
        let path = self.path(id, chunk);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".{chunk}.{}", rand::random::<u32>()));
        std::fs::write(&tmp, bytes)?;
        // Never over a chunk that is there (a link fails if the name exists).
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        linked.with_context(|| format!("chunk {chunk} of {id:032x} is here already"))?;
        self.have.write().unwrap().insert((id, chunk));
        *self.last_put.lock().unwrap() = Instant::now();
        Ok(())
    }

    /// `len` bytes from `within` of a chunk this node has, after `out` (left as it was if the
    /// read fails).
    fn read_into(&self, id: u128, chunk: u32, within: u64, len: u32, out: &mut Vec<u8>) -> Option<std::io::Result<()>> {
        let f = match self.open_chunk(id, chunk)? {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };
        let start = out.len();
        out.resize(start + len as usize, 0);
        let r = f.read_exact_at(&mut out[start..], within);
        if r.is_err() {
            out.truncate(start);
        }
        Some(r)
    }

    fn open_chunk(&self, id: u128, chunk: u32) -> Option<std::io::Result<std::fs::File>> {
        self.has(id, chunk).then(|| std::fs::File::open(self.path(id, chunk)))
    }

    /// Deletes the chunks of files the volume no longer has, left alone for `GC_AFTER` (a
    /// reader may still have them open). Of files that were never in the list (`removed`
    /// names those that were), only once no chunk came for that long: an upload sends chunks
    /// to every node in turn, and its files go into the list only at its end, which may be
    /// hours after their chunks came here. Returns how many files' chunks went.
    fn collect(&self, keep: &HashSet<u128>, removed: &HashSet<u128>) -> usize {
        let quiet = self.last_put.lock().unwrap().elapsed() >= GC_AFTER;
        let old: Vec<u128> = {
            let have = self.have.read().unwrap();
            let mut ids: Vec<u128> = have.iter().map(|(i, _)| *i).filter(|i| !keep.contains(i)).collect();
            ids.sort();
            ids.dedup();
            ids
        };
        let mut gone = 0;
        for id in old {
            let dir = self.dir.join(format!("{id:032x}"));
            let age = std::fs::metadata(&dir)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok());
            if age.is_some_and(|a| a >= GC_AFTER)
                // (never committed: after a while also while others go on copying in)
                && (quiet || removed.contains(&id) || age.is_some_and(|a| a >= STALE_AFTER))
                && std::fs::remove_dir_all(&dir).is_ok()
            {
                self.have.write().unwrap().retain(|(i, _)| *i != id);
                gone += 1;
            }
        }
        gone
    }

    /// Room for more: a tenth of the disk (at least 1 GB) stays free.
    fn room(&self) -> bool {
        let Ok(c) = std::ffi::CString::new(self.dir.as_os_str().as_encoded_bytes()) else {
            return false;
        };
        // SAFETY: zeroed is a valid statvfs; the result is checked.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return false;
        }
        let total = s.f_blocks as u64 * s.f_frsize as u64;
        let free = s.f_bavail as u64 * s.f_frsize as u64;
        // Inodes too (each chunk takes one; file systems without a count report 0).
        let inodes = s.f_files == 0 || s.f_favail as u64 > s.f_files as u64 / 10;
        free > (total / 10).max(1 << 30) && inodes
    }

    fn bytes(&self) -> u64 {
        let ids: HashSet<u128> = self.have.read().unwrap().iter().map(|(i, _)| *i).collect();
        ids.iter()
            .flat_map(|id| {
                std::fs::read_dir(self.dir.join(format!("{id:032x}")))
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .sum()
    }
}

// ------------------------------------------------------------------------------- one volume

/// How a node of a volume stands (`VolState`): its version of the file list and the list's
/// hash, which node it takes the list from, and whether it keeps it now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct State {
    pub version: u64,
    pub hash: String,
    #[serde(default)]
    pub lead: Option<NodeId>,
    #[serde(default)]
    pub leading: bool,
}

/// Which node keeps the file list, as this node sees it.
#[derive(Default)]
struct Lead {
    /// The first node of the group that answers (this one, if those before it don't).
    node: Option<NodeId>,
    /// This node keeps the list: it is the first that answers, and most nodes take it as theirs.
    leading: bool,
    /// When each other node of the group last answered.
    seen: HashMap<NodeId, Instant>,
}

/// A node not taking commits just now (asked again in a moment).
#[derive(Debug)]
pub struct NotLead(String);

impl std::fmt::Display for NotLead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotLead {}

/// A node counts as there while it answered in the last few seconds.
const ANSWERED: Duration = Duration::from_secs(5);
/// How long a commit waits for most of the nodes to have it.
const SPREAD: Duration = Duration::from_secs(10);

/// The file list in force, and which entry each file id is (ids are unique: `validate`).
struct Current {
    m: Manifest,
    ids: HashMap<u128, usize>,
}

impl Current {
    fn of(m: Manifest) -> Current {
        let ids = m.files.iter().enumerate().map(|(i, e)| (e.id128(), i)).collect();
        Current { m, ids }
    }

    fn entry(&self, id: u128) -> Option<&Entry> {
        self.ids.get(&id).map(|&i| &self.m.files[i])
    }
}

impl std::ops::Deref for Current {
    type Target = Manifest;
    fn deref(&self) -> &Manifest {
        &self.m
    }
}

/// The file list as it is sent, with its version and hash.
struct Wire {
    version: u64,
    bytes: Arc<Vec<u8>>,
    hash: String,
}

impl Wire {
    fn of(m: &Manifest) -> Result<Wire> {
        let bytes = serde_json::to_vec(m)?;
        let hash = blake3::hash(&bytes).to_hex().to_string();
        Ok(Wire {
            version: m.version,
            bytes: Arc::new(bytes),
            hash,
        })
    }
}

#[derive(Default)]
struct Stats {
    /// Chunks from the storage this node keeps, and how many of them it has.
    owned_chunks: AtomicU64,
    owned_bytes: AtomicU64,
    staged_chunks: AtomicU64,
    staged_bytes: AtomicU64,
    /// Files whose copy failed in the last pass (tried again).
    failed_files: AtomicU64,
    local_bytes: AtomicU64,
    remote_bytes: AtomicU64,
    source_bytes: AtomicU64,
    errors: AtomicU64,
    done: AtomicBool,
    stage_secs: AtomicU64,
    note: Mutex<Option<String>>,
}

impl Stats {
    fn note(&self, text: String) {
        let mut n = self.note.lock().unwrap();
        if n.as_deref() != Some(&text) {
            warn!("{text}");
        }
        *n = Some(text);
    }
}

fn open_source(source: &str, f: &Entry) -> Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let path = Path::new(source).join(&f.path);
    // Part by part from the source, following no link on the way: a directory someone swapped
    // for a link (to /etc) leads nowhere. And within the source's file system only.
    let open_at = |dir: Option<&OwnedFd>, name: &str, flags: i32| -> Result<OwnedFd> {
        let c = std::ffi::CString::new(name)?;
        let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
        // SAFETY: a valid C string and descriptor; the result is checked and then owned.
        let fd = unsafe { libc::openat(at, c.as_ptr(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(anyhow!(std::io::Error::last_os_error()))
                .with_context(|| format!("opening {}", path.display()));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let root = open_at(None, source, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let dev = std::fs::File::from(root.try_clone()?).metadata()?.dev();
    let parts: Vec<&str> = f.path.split('/').collect();
    let mut dir = root;
    for p in &parts[..parts.len() - 1] {
        dir = open_at(Some(&dir), p, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
    }
    let file = std::fs::File::from(open_at(
        Some(&dir),
        parts[parts.len() - 1],
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )?);
    let m = file.metadata()?;
    if !m.is_file() || m.dev() != dev || m.len() != f.size || mtime_ns(&m) != f.mtime_ns {
        bail!("{} changed on the storage since the volume was made", path.display());
    }
    Ok(file)
}

/// What everything that works on one volume shares: the file list, the store (None on a node
/// that only copies in or out), reading.
struct Vol {
    def: Def,
    me: NodeId,
    node: Arc<Node>,
    rt: tokio::runtime::Handle,
    pool: Arc<crate::share::Pool>,
    store: Option<Arc<Store>>,
    stats: Stats,
    man: RwLock<Arc<Current>>,
    wire: RwLock<Arc<Wire>>,
    /// Source files opened (and checked) for reads: a few (each is a descriptor).
    open_src: Mutex<HashMap<String, Arc<std::fs::File>>>,
    lead: Mutex<Lead>,
    /// The newest version each other node of the group fetched (a commit waits for most).
    fetched: Mutex<HashMap<NodeId, u64>>,
    /// Fetching a new version the lead told of (one at a time).
    nudged: AtomicBool,
    /// Commits taken (`COMMIT_*`): tokens left, when.
    commits: Mutex<Option<(f32, Instant)>>,
    ahead: Ahead,
    bad: Arc<Bad>,
    /// Files that left the list since the start (their chunks go after `GC_AFTER`).
    removed: Mutex<HashSet<u128>>,
}

/// What this node's mount reads in order from other nodes: fetched ahead, a few pieces at once
/// (the kernel reads a FUSE file 128 kB at a time, a round trip each). Each piece goes once the
/// kernel has read all of it (its page cache has it then).
#[derive(Default)]
struct Ahead {
    /// By file and piece (`PIECE` bytes each).
    slots: Mutex<HashMap<(u128, u64), Arc<Slot>>>,
    /// Where the last read of each file ended: a read that goes on from about there is in order.
    ends: Mutex<HashMap<u128, u64>>,
    /// Buffers of pieces read, for the next ones (no new memory for every piece); some may
    /// still be on their way to the kernel.
    free: Mutex<Vec<Arc<Vec<u8>>>>,
}

struct Slot {
    /// None: being fetched; Some(None): it failed.
    data: Mutex<Option<Option<Arc<Vec<u8>>>>>,
    ready: std::sync::Condvar,
    /// Bytes the kernel has read of it.
    used: AtomicU64,
    at: Instant,
}

/// Pieces fetched ahead: their size (each its own request, several at once), how many ahead of
/// a reader, how many at most (per volume).
const PIECE: u64 = 1 << 20;
const AHEAD_PIECES: u64 = 8;
const AHEAD_SLOTS: usize = 64;
/// A piece fetched ahead that nobody read this long goes.
const AHEAD_KEEP: Duration = Duration::from_secs(20);

/// Chunks a node sent with other bytes than their hash says: not asked of it for a while.
#[derive(Default)]
struct Bad(Mutex<HashMap<(NodeId, u128, u64), Instant>>);

const BAD_FOR: Duration = Duration::from_secs(600);

impl Bad {
    fn note(&self, node: &Node, keeper: NodeId, e: &Entry, c: u64) {
        let mut bad = self.0.lock().unwrap();
        if bad.len() >= 4096 {
            bad.retain(|_, at| at.elapsed() < BAD_FOR);
            if bad.len() >= 4096 {
                bad.clear();
            }
        }
        if bad.insert((keeper, e.id128(), c), Instant::now()).is_none() {
            let name = node.node_names(&[keeper]).join("");
            warn!(
                "volume: {:?}: chunk {c} on {name} is not what its hash says: not used",
                e.path
            );
        }
    }

    fn has(&self, keeper: NodeId, id: u128, c: u64) -> bool {
        let bad = self.0.lock().unwrap();
        bad.get(&(keeper, id, c)).is_some_and(|at| at.elapsed() < BAD_FOR)
    }
}

impl Ahead {
    /// None of the `n` pieces from `p` is there or on its way?
    fn none(&self, id: u128, p: u64, n: u64) -> bool {
        let slots = self.slots.lock().unwrap();
        !(p..p + n).any(|p| slots.contains_key(&(id, p)))
    }

    /// Slots for the `n` pieces from `p`; None: one is there already, or there is no room.
    fn take_slots(&self, id: u128, p: u64, n: u64) -> Option<Vec<Arc<Slot>>> {
        let mut slots = self.slots.lock().unwrap();
        if (p..p + n).any(|p| slots.contains_key(&(id, p))) {
            return None;
        }
        // Full: what nobody read for a while goes (a reader that stopped, bytes the page
        // cache had); still full: none fetched ahead (the readers read as before).
        if slots.len() + n as usize > AHEAD_SLOTS {
            slots.retain(|_, s| s.at.elapsed() < AHEAD_KEEP);
            if slots.len() + n as usize > AHEAD_SLOTS {
                return None;
            }
        }
        let new = |p| {
            let s = Arc::new(Slot {
                data: Mutex::new(None),
                ready: std::sync::Condvar::new(),
                used: AtomicU64::new(0),
                at: Instant::now(),
            });
            slots.insert((id, p), s.clone());
            s
        };
        Some((p..p + n).map(new).collect())
    }

    /// A buffer for a piece: one that was read, if there is one.
    fn buffer(&self) -> Vec<u8> {
        let mut free = self.free.lock().unwrap();
        let done = free.iter().position(|b| Arc::strong_count(b) == 1);
        let mut buf = done
            .and_then(|i| Arc::try_unwrap(free.swap_remove(i)).ok())
            .unwrap_or_default();
        buf.clear();
        buf
    }

    /// Is a read of file `id` from `pos` in order? And notes where it ends.
    fn in_order(&self, id: u128, pos: u64, end: u64) -> bool {
        let mut ends = self.ends.lock().unwrap();
        if ends.len() >= 4096 {
            ends.clear();
        }
        // (the kernel's reads come on several threads: not quite one after the other)
        let ok = pos == 0 || ends.get(&id).is_some_and(|&e| pos.abs_diff(e) <= 2 * CHUNK);
        ends.insert(id, end);
        ok
    }

    fn drop_slot(&self, key: (u128, u64), slot: &Arc<Slot>) {
        let mut slots = self.slots.lock().unwrap();
        if slots.get(&key).is_some_and(|s| Arc::ptr_eq(s, slot)) {
            slots.remove(&key);
        }
        drop(slots);
        if let Some(buf) = slot.data.lock().unwrap().take().flatten() {
            let mut free = self.free.lock().unwrap();
            if free.len() < AHEAD_SLOTS / 2 {
                free.push(buf);
            }
        }
    }
}

/// Commits a volume takes at once, and per second after that.
const COMMIT_BURST: f32 = 20.0;
const COMMIT_RATE: f32 = 2.0;
/// A chunk goes out within this long (a reader that doesn't read holds nothing longer).
const SEND_WITHIN: Duration = Duration::from_secs(30);

impl Vol {
    fn new(
        def: Def,
        node: &Arc<Node>,
        pool: Arc<crate::share::Pool>,
        store: Option<Arc<Store>>,
        m: Manifest,
    ) -> Result<Vol> {
        Ok(Vol {
            def,
            me: node.id(),
            node: node.clone(),
            rt: tokio::runtime::Handle::current(),
            pool,
            store,
            stats: Stats::default(),
            wire: RwLock::new(Arc::new(Wire::of(&m)?)),
            man: RwLock::new(Arc::new(Current::of(m))),
            open_src: Mutex::new(HashMap::new()),
            lead: Mutex::new(Lead::default()),
            fetched: Mutex::new(HashMap::new()),
            nudged: AtomicBool::new(false),
            commits: Mutex::new(None),
            ahead: Ahead::default(),
            bad: Arc::default(),
            removed: Mutex::new(HashSet::new()),
        })
    }

    fn state(&self) -> State {
        let w = self.wire.read().unwrap().clone();
        let l = self.lead.lock().unwrap();
        State {
            version: w.version,
            hash: w.hash.clone(),
            lead: l.node,
            leading: l.leading,
        }
    }

    fn leading(&self) -> bool {
        self.lead.lock().unwrap().leading
    }

    fn manifest(&self) -> Arc<Current> {
        self.man.read().unwrap().clone()
    }

    fn source_file(&self, e: &Entry) -> Result<Arc<std::fs::File>, i32> {
        let Some(source) = &self.def.source else {
            return Err(libc::EIO);
        };
        if let Some(f) = self.open_src.lock().unwrap().get(&e.id) {
            return Ok(f.clone());
        }
        let f = Arc::new(open_source(source, e).map_err(|err| {
            self.stats.errors.fetch_add(1, Relaxed);
            self.stats.note(format!("volume {}: {err:#}", self.def.name));
            libc::EIO
        })?);
        let mut open = self.open_src.lock().unwrap();
        if open.len() >= 32 {
            open.clear();
        }
        open.insert(e.id.clone(), f.clone());
        Ok(f)
    }

    fn copies(&self, e: &Entry) -> usize {
        if e.src { 1 } else { self.def.copies as usize }
    }

    /// `len` bytes at `pos` of `e`, all in chunk `c`; `user`: for whom (None: this node's mount).
    #[allow(clippy::too_many_arguments)]
    fn piece(
        &self,
        e: &Entry,
        chunk: u64,
        c: u64,
        pos: u64,
        len: u32,
        user: Option<&str>,
        in_order: bool,
        out: &mut fuse::Data,
    ) -> Result<(), i32> {
        let id = e.id128();
        let within = pos - c * chunk;
        // A whole chunk is checked against its hash (of files copied in: the storage's have none).
        let want = (within == 0 && len as u64 == e.size.saturating_sub(c * chunk).min(chunk))
            .then(|| e.hashes.get(c as usize))
            .flatten();
        let good = |bytes: &[u8]| want.is_none_or(|h| blake3::hash(bytes).to_hex().as_str() == h);
        let start = out.len();
        let here = self
            .store
            .as_ref()
            .and_then(|s| s.read_into(id, c as u32, within, len, out));
        if matches!(here, Some(Ok(()))) && !good(&out[start..]) {
            self.bad_chunk(self.me, e, c);
            out.truncate(start);
        } else if let Some(Ok(())) = here {
            self.stats.local_bytes.fetch_add(len as u64, Relaxed);
            return Ok(());
        }
        if user.is_none() && self.ahead_read(e, chunk, c, within, len, in_order, out) {
            self.stats.remote_bytes.fetch_add(len as u64, Relaxed);
            return Ok(());
        }
        for keeper in keepers(&self.def.nodes, id, c, self.copies(e)) {
            if keeper == self.me || self.is_bad(keeper, id, c) {
                continue;
            }
            let key = self.def.key();
            let fetch = self
                .pool
                .volume_read_into(&self.node, keeper, &key, user, &e.id, c as u32, within, len, out);
            // The timer must be made inside the runtime: this is one of the FUSE threads.
            let got = self
                .rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(10), fetch).await });
            if let Ok(Ok(true)) = got
                && out.len() == start + len as usize
            {
                if !good(&out[start..]) {
                    self.bad_chunk(keeper, e, c);
                    out.truncate(start);
                    continue;
                }
                self.stats.remote_bytes.fetch_add(len as u64, Relaxed);
                return Ok(());
            }
            out.truncate(start);
        }
        if !e.src {
            self.stats.errors.fetch_add(1, Relaxed);
            return Err(libc::EIO); // every node that keeps it is offline (or has other bytes)
        }
        // Not copied yet, or its node is offline: from the network storage.
        let src = self.source_file(e)?;
        let start = out.len();
        out.resize(start + len as usize, 0);
        src.read_exact_at(&mut out[start..], pos).map_err(|_| libc::EIO)?;
        self.stats.source_bytes.fetch_add(len as u64, Relaxed);
        Ok(())
    }

    /// `len` bytes at `within` of chunk `c` of `e` from pieces fetched ahead (`Ahead`): ones
    /// fetched already or being fetched, or (`in_order`) ones fetched now, with the next few.
    /// False: none (then as before, just the bytes asked for).
    #[allow(clippy::too_many_arguments)]
    fn ahead_read(
        &self,
        e: &Entry,
        chunk: u64,
        c: u64,
        within: u64,
        len: u32,
        in_order: bool,
        out: &mut fuse::Data,
    ) -> bool {
        if !chunk.is_multiple_of(PIECE) || len == 0 {
            return false;
        }
        let id = e.id128();
        let (pos, end) = (c * chunk + within, c * chunk + within + len as u64);
        let (first, last) = (pos / PIECE, (end - 1) / PIECE);
        if in_order {
            let pieces = e.size.div_ceil(PIECE);
            // (the piece read now only from its start: of one read in part, the rest as before)
            let from = if pos % PIECE == 0 { first } else { first + 1 };
            let to = (first + AHEAD_PIECES).min(pieces);
            let mut p = from;
            while p < to {
                let pc = p * PIECE / chunk;
                // From a chunk's start: all of it, to check it against its hash.
                let n = if (p * PIECE).is_multiple_of(chunk) && !e.hashes.is_empty() {
                    (chunk / PIECE).min(pieces - p)
                } else {
                    1
                };
                if self.store.as_ref().is_some_and(|s| s.has(id, pc as u32)) {
                    p += 1;
                } else if n > 1 && self.ahead.none(id, p, n) {
                    self.fetch_ahead(e, chunk, p, n);
                    p += n;
                } else {
                    self.fetch_ahead(e, chunk, p, 1);
                    p += 1;
                }
            }
        }
        let start = out.mark();
        for p in first..=last {
            let key = (id, p);
            let Some(slot) = self.ahead.slots.lock().unwrap().get(&key).cloned() else {
                out.back_to(start);
                return false;
            };
            let data = {
                let d = slot.data.lock().unwrap();
                let (d, _) = slot
                    .ready
                    .wait_timeout_while(d, Duration::from_secs(15), |d| d.is_none())
                    .unwrap();
                d.clone().flatten()
            };
            let (from, to) = (pos.max(p * PIECE) - p * PIECE, end.min((p + 1) * PIECE) - p * PIECE);
            let Some(data) = data.filter(|d| to as usize <= d.len()) else {
                self.ahead.drop_slot(key, &slot);
                out.back_to(start);
                return false;
            };
            let all = data.len() as u64;
            // (sent from the piece itself: no copy)
            out.hold(data, from as usize, to as usize);
            if slot.used.fetch_add(to - from, Relaxed) + (to - from) >= all {
                self.ahead.drop_slot(key, &slot);
            }
        }
        true
    }

    /// The `n` pieces of `e` from `p` (`PIECE` bytes each, all of one chunk) fetched in the
    /// background. All of a chunk that has a hash: checked against it.
    fn fetch_ahead(&self, e: &Entry, chunk: u64, p: u64, n: u64) {
        let id = e.id128();
        let Some(slots) = self.ahead.take_slots(id, p, n) else {
            return;
        };
        let c = p * PIECE / chunk;
        let whole = (p * PIECE).is_multiple_of(chunk) && ((p + n) * PIECE).min(e.size) == ((c + 1) * chunk).min(e.size);
        let want = whole.then(|| e.hashes.get(c as usize).cloned()).flatten();
        // (where each piece is in the chunk, its length, a buffer for it)
        let mut parts: Vec<(u64, usize, Vec<u8>)> = (p..p + n)
            .map(|p| {
                let off = p * PIECE;
                let len = e.size.saturating_sub(off).min(PIECE) as usize;
                (off % chunk, len, self.ahead.buffer())
            })
            .collect();
        let keepers: Vec<NodeId> = keepers(&self.def.nodes, id, c, self.copies(e))
            .into_iter()
            .filter(|k| *k != self.me && !self.is_bad(*k, id, c))
            .collect();
        let (pool, node, vol) = (self.pool.clone(), self.node.clone(), self.def.key());
        let (bad, e) = (self.bad.clone(), e.clone());
        self.rt.spawn(async move {
            let mut got = None;
            for k in keepers {
                let fetches = parts.iter_mut().map(|(within, len, buf)| {
                    let (pool, node, vol, file) = (&pool, &node, &vol, &e.id);
                    async move {
                        buf.clear();
                        let fetch =
                            pool.volume_read_into(node, k, vol, None, file, c as u32, *within, *len as u32, buf);
                        matches!(tokio::time::timeout(Duration::from_secs(10), fetch).await, Ok(Ok(true)))
                            && buf.len() == *len
                    }
                });
                if !futures_util::future::join_all(fetches).await.into_iter().all(|ok| ok) {
                    continue;
                }
                let Some(want) = &want else {
                    got = Some(parts);
                    break;
                };
                let want = want.clone();
                let checked = tokio::task::spawn_blocking(move || {
                    let mut h = blake3::Hasher::new();
                    parts.iter().for_each(|(_, _, b)| {
                        h.update(b);
                    });
                    (h.finalize().to_hex().as_str() == want, parts)
                });
                let Ok((good, back)) = checked.await else { break };
                if good {
                    got = Some(back);
                    break;
                }
                parts = back;
                bad.note(&node, k, &e, c);
            }
            let mut got = got.map(Vec::into_iter);
            for slot in slots {
                let data = got.as_mut().and_then(Iterator::next).map(|(_, _, b)| Arc::new(b));
                *slot.data.lock().unwrap() = Some(data);
                slot.ready.notify_all();
            }
        });
    }

    fn bad_chunk(&self, keeper: NodeId, e: &Entry, c: u64) {
        self.stats.errors.fetch_add(1, Relaxed);
        self.bad.note(&self.node, keeper, e, c);
    }

    fn is_bad(&self, keeper: NodeId, id: u128, c: u64) -> bool {
        self.bad.has(keeper, id, c)
    }

    /// `size` bytes of `e` from `off` (fewer at its end) into `out`, which is cleared first (a
    /// buffer used again and again: no new memory for every read).
    fn read_entry(&self, e: &Entry, off: u64, size: u32, user: Option<&str>, out: &mut fuse::Data) -> Result<(), i32> {
        out.clear();
        if off >= e.size {
            return Ok(());
        }
        let chunk = self.manifest().chunk;
        let end = off.saturating_add(size as u64).min(e.size);
        let in_order = user.is_none() && self.ahead.in_order(e.id128(), off, end);
        let mut pos = off;
        while pos < end {
            let c = pos / chunk;
            let stop = ((c + 1) * chunk).min(end);
            self.piece(e, chunk, c, pos, (stop - pos) as u32, user, in_order, out)?;
            pos = stop;
        }
        Ok(())
    }

    /// A new version of the file list: the mount shows it, and chunks no file needs any more
    /// go (after a while).
    fn set_manifest(&self, m: Manifest, mount: Option<&fuse::Mount>) -> Result<()> {
        let tree = fuse::Tree::build(&m.files)?;
        let wire = Wire::of(&m)?;
        if let Some(mount) = mount {
            mount.update(tree);
        }
        {
            // Files that leave the list (removed, replaced): their chunks may go.
            let old = self.manifest();
            let now: HashSet<u128> = m.files.iter().map(Entry::id128).collect();
            let mut removed = self.removed.lock().unwrap();
            removed.extend(old.files.iter().map(Entry::id128).filter(|i| !now.contains(i)));
            removed.retain(|i| !now.contains(i));
        }
        *self.man.write().unwrap() = Arc::new(Current::of(m));
        *self.wire.write().unwrap() = Arc::new(wire);
        Ok(())
    }

    fn collect(&self) {
        if let Some(store) = &self.store {
            let keep: HashSet<u128> = self.manifest().files.iter().map(Entry::id128).collect();
            let removed = self.removed.lock().unwrap().clone();
            let gone = store.collect(&keep, &removed);
            // (what is no longer here needs no note)
            let have: HashSet<u128> = store.have.read().unwrap().iter().map(|(i, _)| *i).collect();
            self.removed.lock().unwrap().retain(|i| have.contains(i));
            if gone > 0 {
                info!(
                    "volume {}: deleted the chunks of {gone} file(s) it no longer has",
                    self.def.name
                );
            }
        }
    }
}

struct Reader(Arc<Vol>);

impl fuse::Source for Reader {
    fn read(&self, e: &Entry, off: u64, size: u32, out: &mut fuse::Data) -> Result<(), i32> {
        self.0.read_entry(e, off, size, None, out)
    }
}

/// Copies this node's chunks of the files from the storage, `STAGE_THREADS` files at a time,
/// again and again until it has them all (and when the list changes).
fn stage(vol: &Vol, stop: &AtomicBool) {
    let Some(store) = &vol.store else { return };
    let Some(source) = vol.def.source.clone() else {
        vol.stats.done.store(true, Relaxed);
        return;
    };
    let started = Instant::now();
    let mut seen = 0u64;
    let mut retry_at: Option<Instant> = None;
    while !stop.load(Relaxed) {
        let man = vol.manifest();
        if man.version == seen && retry_at.is_none_or(|t| Instant::now() < t) {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        seen = man.version;
        let (mut owned, mut owned_bytes, mut staged, mut staged_bytes) = (0, 0, 0, 0);
        let mut work: Vec<(&Entry, Vec<u32>)> = vec![];
        for e in man.files.iter().filter(|e| e.src) {
            let mut todo = vec![];
            for c in 0..man.chunks(e) {
                if keepers(&vol.def.nodes, e.id128(), c, 1)[0] != vol.me {
                    continue;
                }
                let len = man.chunk_len(e, c);
                owned += 1;
                owned_bytes += len;
                if store.has(e.id128(), c as u32) {
                    staged += 1;
                    staged_bytes += len;
                } else {
                    todo.push(c as u32);
                }
            }
            if !todo.is_empty() {
                work.push((e, todo));
            }
        }
        let s = &vol.stats;
        s.owned_chunks.store(owned, Relaxed);
        s.owned_bytes.store(owned_bytes, Relaxed);
        s.staged_chunks.store(staged, Relaxed);
        s.staged_bytes.store(staged_bytes, Relaxed);
        if work.is_empty() {
            if !s.done.swap(true, Relaxed) {
                s.stage_secs.store(started.elapsed().as_secs(), Relaxed);
                info!(
                    "volume {}: this node's {} from the storage are on its disk ({} s)",
                    vol.def.name,
                    crate::cli::human_bytes(owned_bytes),
                    started.elapsed().as_secs()
                );
            }
            retry_at = None;
            continue;
        }
        s.done.store(false, Relaxed);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let full = AtomicBool::new(false);
        let failed = AtomicU64::new(0);
        let puts = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for _ in 0..STAGE_THREADS {
                sc.spawn(|| {
                    let mut buf = vec![0u8; man.chunk as usize];
                    'files: loop {
                        let Some((e, chunks)) = work.get(next.fetch_add(1, Relaxed)) else {
                            return;
                        };
                        let file = match open_source(&source, e) {
                            Ok(x) => x,
                            Err(err) => {
                                failed.fetch_add(1, Relaxed);
                                s.note(format!("volume {}: {err:#}", vol.def.name));
                                continue;
                            }
                        };
                        for &c in chunks {
                            if stop.load(Relaxed) || full.load(Relaxed) {
                                return;
                            }
                            if puts.fetch_add(1, Relaxed).is_multiple_of(16) && !store.room() {
                                full.store(true, Relaxed);
                                s.note(format!(
                                    "volume {}: the disk of {} is nearly full - the rest is read from the storage",
                                    vol.def.name,
                                    store.dir.display()
                                ));
                                return;
                            }
                            let len = man.chunk_len(e, c as u64) as usize;
                            if let Err(err) = file.read_exact_at(&mut buf[..len], c as u64 * man.chunk) {
                                failed.fetch_add(1, Relaxed);
                                s.note(format!("volume {}: reading {}: {err}", vol.def.name, e.path));
                                continue 'files;
                            }
                            if let Err(err) = store.put(e.id128(), c, &buf[..len]) {
                                s.note(format!(
                                    "volume {}: writing to {}: {err:#}",
                                    vol.def.name,
                                    store.dir.display()
                                ));
                                full.store(true, Relaxed);
                                return;
                            }
                            s.staged_chunks.fetch_add(1, Relaxed);
                            s.staged_bytes.fetch_add(len as u64, Relaxed);
                        }
                    }
                });
            }
        });
        s.failed_files.store(failed.load(Relaxed), Relaxed);
        // Whatever failed (or didn't fit) is tried again in a while (at once with a new list);
        // else one more look, which finds everything here.
        retry_at = Some(
            Instant::now()
                + Duration::from_secs(if failed.load(Relaxed) > 0 || full.load(Relaxed) {
                    30
                } else {
                    0
                }),
        );
    }
}

// ---------------------------------------------------------------------------------- volumes

struct Active {
    vol: Arc<Vol>,
    stop: Arc<AtomicBool>,
    mount: Mutex<Option<fuse::Mount>>,
    stager: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Active {
    fn shutdown(&self) {
        self.stop.store(true, Relaxed);
        drop(self.mount.lock().unwrap().take());
        if let Some(t) = self.stager.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

/// The volumes of this node: the file lists in `<dir>/volumes`, the chunks under `store_root()`.
pub struct Volumes {
    dir: PathBuf,
    active: Mutex<HashMap<String, Arc<Active>>>,
    /// Volumes that could not start: (key, when, why) - tried again after a few seconds.
    failed: Mutex<HashMap<String, (String, Instant, String)>>,
    pool: Arc<crate::share::Pool>,
    /// One commit at a time on the node that keeps a file list.
    commit_lock: tokio::sync::Mutex<()>,
}

impl Volumes {
    pub fn new(node_dir: &Path) -> Self {
        Volumes {
            dir: node_dir.join("volumes"),
            active: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
            pool: Arc::new(crate::share::Pool::new()),
            commit_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn manifest_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn load_manifest(&self, key: &str) -> Option<Manifest> {
        let m: Manifest = serde_json::from_slice(&std::fs::read(self.manifest_path(key)).ok()?).ok()?;
        m.validate().ok()?;
        Some(m)
    }

    fn save_manifest(&self, m: &Manifest) -> Result<()> {
        crate::config::create_dir(&self.dir)?;
        let path = self.manifest_path(&m.volume);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(m)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    fn vol(&self, key: &str) -> Option<Arc<Vol>> {
        self.active
            .lock()
            .unwrap()
            .values()
            .find(|a| a.vol.def.key() == key)
            .map(|a| a.vol.clone())
    }

    // ------------------------------------------------------------- for the chunk server

    /// May `who` see the volume (its file list)? Its nodes (for their mounts), and users with
    /// SSH access here.
    fn sees(&self, v: &Vol, who: &Who) -> bool {
        (who.user.is_none() && v.def.nodes.contains(&who.node)) || account(&v.node, who).is_ok()
    }

    /// The version of the file list (on the node that keeps it; nodes of 0.34.0 ask this).
    pub fn head(&self, key: &str, who: &Who) -> Option<Vec<u8>> {
        let v = self.vol(key)?;
        (v.leading() && self.sees(&v, who)).then(|| v.manifest().version.to_be_bytes().to_vec())
    }

    /// How this node stands in the volume (every node of it answers).
    pub fn state(&self, key: &str, who: &Who) -> Option<Vec<u8>> {
        let v = self.vol(key)?;
        if !self.sees(&v, who) {
            return None;
        }
        serde_json::to_vec(&v.state()).ok()
    }

    pub fn manifest_bytes(&self, key: &str, who: &Who) -> Option<Arc<Vec<u8>>> {
        let v = self.vol(key)?;
        if !self.sees(&v, who) {
            return None;
        }
        let w = v.wire.read().unwrap().clone();
        if who.user.is_none() && who.node != v.me && v.def.nodes.contains(&who.node) {
            let mut f = v.fetched.lock().unwrap();
            let n = f.entry(who.node).or_default();
            *n = (*n).max(w.version);
        }
        Some(w.bytes.clone())
    }

    /// Would a chunk of `len` bytes be taken (`put`)? Asked before its bytes are read.
    pub fn put_check(&self, key: &str, who: &Who, id: &str, chunk: u32, len: u32) -> Result<()> {
        let v = self.vol(key).ok_or_else(|| anyhow!("no volume {key} here"))?;
        account(&v.node, who)?;
        let store = v
            .store
            .as_ref()
            .ok_or_else(|| anyhow!("this node doesn't keep {key}"))?;
        if len == 0 || len as u64 > v.manifest().chunk {
            bail!("a chunk of {len} bytes");
        }
        if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            bail!("bad id");
        }
        let id = u128::from_str_radix(id, 16)?;
        // Files in the list don't change: their chunks are never replaced.
        if v.manifest().entry(id).is_some() || store.has(id, chunk) {
            bail!("chunk {chunk} of {id:032x} is here already");
        }
        if !store.room() {
            bail!("the disk of {} is nearly full", v.node.node_names(&[v.me]).join(""));
        }
        Ok(())
    }

    /// Would a commit from `who` be taken here (`commit`)? Asked before it is read.
    pub fn commit_check(&self, key: &str, who: &Who) -> Result<()> {
        let v = self.vol(key).ok_or_else(|| anyhow!("no volume {key} here"))?;
        if !v.leading() {
            let lead = v.lead.lock().unwrap().node;
            let why = match lead {
                Some(l) if l != v.me => format!(
                    "{} keeps the file list of {}",
                    v.node.node_names(&[l]).join(""),
                    v.def.name
                ),
                _ => format!(
                    "not enough nodes of {} answer: changes wait until most of them are back (reading works)",
                    v.def.name
                ),
            };
            return Err(NotLead(why).into());
        }
        account(&v.node, who)?;
        Ok(())
    }

    /// Sends bytes of a chunk this node keeps on `sock` (the chunk server's connection: the
    /// length, the bytes and, with `mac`, their tag), if it is here and for `who`: a user reads
    /// only what its account here may read; the volume's nodes read for their mounts, where the
    /// kernel checks. Ok(false): not sent (nothing was written). Without tags (through the
    /// mesh) straight from the file, with tags read and tagged first. Blocking: called on a
    /// thread of its own. Returns `mac` for the next answer.
    #[allow(clippy::too_many_arguments)]
    pub fn send_local(
        &self,
        sock: &std::os::fd::OwnedFd,
        key: &str,
        who: &Who,
        id: &str,
        chunk: u32,
        within: u64,
        len: u32,
        mut mac: Option<crate::share::Mac>,
    ) -> (std::io::Result<bool>, Option<crate::share::Mac>) {
        let r = self.send_chunk(sock, key, who, id, chunk, within, len, &mut mac);
        (r, mac)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_chunk(
        &self,
        sock: &std::os::fd::OwnedFd,
        key: &str,
        who: &Who,
        id: &str,
        chunk: u32,
        within: u64,
        len: u32,
        mac: &mut Option<crate::share::Mac>,
    ) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let fd = sock.as_raw_fd();
        let Some(v) = self.vol(key) else { return Ok(false) };
        let m = v.manifest();
        let Some(end) = within.checked_add(len as u64) else {
            return Ok(false);
        };
        if len as u64 > m.chunk || end > m.chunk {
            return Ok(false);
        }
        let Ok(id) = u128::from_str_radix(id, 16) else {
            return Ok(false);
        };
        if !(who.user.is_none() && v.def.nodes.contains(&who.node)) {
            let Ok((_, creds)) = account(&v.node, who) else {
                return Ok(false);
            };
            if !m.entry(id).is_some_and(|e| may_read(e, &creds)) {
                return Ok(false);
            }
        }
        let Some(Ok(f)) = v.store.as_ref().and_then(|s| s.open_chunk(id, chunk)) else {
            return Ok(false);
        };
        if f.metadata()?.len() < end {
            return Ok(false);
        }
        let deadline = Instant::now() + SEND_WITHIN;
        match mac {
            None => {
                // (MSG_MORE: with the kernel's TLS, in one record with the first bytes)
                send_more(fd, &(len as u64).to_be_bytes(), libc::MSG_MORE, deadline)?;
                sendfile_all(fd, &f, within, len as u64, deadline)?;
            }
            Some(mac) => {
                thread_local! {
                    static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
                }
                BUF.with_borrow_mut(|buf| -> std::io::Result<()> {
                    buf.resize(len as usize, 0);
                    f.read_exact_at(buf, within)?;
                    let tag = mac.tag(len as u64, buf);
                    send_all(fd, &(len as u64).to_be_bytes(), deadline)?;
                    send_all(fd, buf, deadline)?;
                    send_all(fd, &tag, deadline)
                })?;
            }
        }
        Ok(true)
    }

    /// A chunk copied in: kept if this node is one of the volume's, `who` has SSH access here,
    /// there is room, and it is what its hash says.
    pub fn put(&self, key: &str, who: &Who, id: &str, chunk: u32, hash: &str, data: &[u8]) -> Result<()> {
        self.put_check(key, who, id, chunk, data.len() as u32)?;
        let v = self.vol(key).ok_or_else(|| anyhow!("no volume {key} here"))?;
        let store = v
            .store
            .as_ref()
            .ok_or_else(|| anyhow!("this node doesn't keep {key}"))?;
        if blake3::hash(data).to_hex().as_str() != hash {
            bail!("the chunk is not what its hash says");
        }
        store.put(u128::from_str_radix(id, 16)?, chunk, data)
    }

    /// A commit, on the node that keeps the file list, for `who` (it needs SSH access here; the
    /// files become its account's, and it may replace and remove only its own). Returns the
    /// new version.
    pub async fn commit(&self, key: &str, who: &Who, mut c: Commit) -> Result<u64> {
        self.commit_check(key, who)?;
        // Every version is sent whole to every node: not more than a few a second.
        {
            let v = self.vol(key).ok_or_else(|| anyhow!("no volume {key} here"))?;
            let mut rate = v.commits.lock().unwrap();
            let t = rate.map_or(COMMIT_BURST, |(t, at)| {
                (t + at.elapsed().as_secs_f32() * COMMIT_RATE).min(COMMIT_BURST)
            });
            if t < 1.0 {
                bail!("too many changes of {} at once: try again in a moment", v.def.name);
            }
            *rate = Some((t - 1.0, Instant::now()));
        }
        let _one = self.commit_lock.lock().await;
        self.commit_check(key, who)?;
        let v = self.vol(key).ok_or_else(|| anyhow!("no volume {key} here"))?;
        let (name, creds) = account(&v.node, who)?;
        let a = self
            .active
            .lock()
            .unwrap()
            .values()
            .find(|a| a.vol.def.key() == key)
            .cloned();
        // On a thread: the whole list is gone through, built anew and written.
        let version = tokio::task::spawn_blocking({
            let (v, dir, this) = (v.clone(), self.dir.clone(), self.manifest_path(key));
            move || -> Result<u64> {
                if c.remove.len() > COMMIT_FILES {
                    bail!("too many files in one commit");
                }
                let mut m = (*v.manifest()).clone();
                {
                    let added: HashSet<&str> = c.add.iter().map(|e| e.path.as_str()).collect();
                    let removed: HashSet<&str> = c.remove.iter().map(String::as_str).collect();
                    for f in &m.files {
                        if (added.contains(f.path.as_str()) || covered(&removed, &f.path)) && !may_change(f, &creds) {
                            bail!("{}:{} is not yours ({name}) to replace or remove", v.def.name, f.path);
                        }
                    }
                }
                for e in &mut c.add {
                    e.owner = Some(name.clone());
                    e.mode &= 0o777;
                }
                m.apply(&c)?;
                let version = m.version;
                crate::config::create_dir(&dir)?;
                let tmp = this.with_extension("tmp");
                std::fs::write(&tmp, serde_json::to_vec(&m)?)?;
                std::fs::rename(tmp, this)?;
                if let Some(a) = a {
                    a.vol.set_manifest(m, a.mount.lock().unwrap().as_ref())?;
                }
                Ok(version)
            }
        })
        .await??;
        // The others fetch it now (not at their next round).
        for &n in v.def.nodes.iter().filter(|n| **n != v.me) {
            let (node, pool, key) = (v.node.clone(), v.pool.clone(), v.def.key());
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), pool.volume_nudge(&node, n, &key)).await;
            });
        }
        // Done once most of the nodes have it: then the next lead has it too.
        let need = v.def.majority() - 1;
        let have = || v.fetched.lock().unwrap().values().filter(|&&n| n >= version).count();
        let until = Instant::now() + SPREAD;
        while have() < need && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if have() < need {
            bail!(
                "{}: version {version} is on {} of {} nodes only so far - it may be lost if this node goes away",
                v.def.name,
                have() + 1,
                v.def.nodes.len()
            );
        }
        Ok(version)
    }

    /// `from` says there is a new version of the file list: fetched now if `from` keeps it.
    pub fn nudged(&self, node: &Arc<Node>, key: &str, from: NodeId) {
        let a = self.active.lock().unwrap().get(key).cloned();
        let Some(a) = a else { return };
        let v = &a.vol;
        if from == v.me || v.lead.lock().unwrap().node != Some(from) || v.nudged.swap(true, Relaxed) {
            return;
        }
        let node = node.clone();
        tokio::spawn(async move {
            if let Err(e) = node.volumes.adopt(&node, &a, from).await {
                warn!("volume {}: the file list: {e:#}", a.vol.def.name);
            }
            a.vol.nudged.store(false, Relaxed);
        });
    }

    pub fn shutdown(&self) {
        let all: Vec<Arc<Active>> = self.active.lock().unwrap().drain().map(|(_, a)| a).collect();
        for a in all {
            a.shutdown();
        }
    }

    // ---------------------------------------------------------------- following the defs

    /// Starts the volumes of this node's groups, follows their file lists, stops the others.
    pub async fn run(node: Arc<Node>) {
        raise_open_files();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut round = 0u64;
        loop {
            if round.is_multiple_of(3) {
                node.volumes.reconcile(&node).await;
            }
            node.volumes.follow(&node).await;
            if round.is_multiple_of(300) {
                let all: Vec<Arc<Vol>> = node
                    .volumes
                    .active
                    .lock()
                    .unwrap()
                    .values()
                    .map(|a| a.vol.clone())
                    .collect();
                let _ = tokio::task::spawn_blocking(move || all.iter().for_each(|v| v.collect())).await;
            }
            round += 1;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn reconcile(&self, node: &Arc<Node>) {
        let me = node.id();
        let defs = node.volume_defs();
        let wanted: HashMap<String, Def> = defs
            .iter()
            .filter(|d| !d.removed && d.nodes.contains(&me) && d.check().is_ok())
            .map(|d| (d.key(), d.clone()))
            .collect();
        let stopping: Vec<Arc<Active>> = {
            let mut active = self.active.lock().unwrap();
            let gone: Vec<String> = active.keys().filter(|k| !wanted.contains_key(*k)).cloned().collect();
            gone.iter().filter_map(|k| active.remove(k)).collect()
        };
        for a in stopping {
            info!("volume {}: stopping here", a.vol.def.name);
            let _ = tokio::task::spawn_blocking(move || a.shutdown()).await;
        }
        // What this node keeps of volumes it is no longer in (or that are gone).
        for d in &defs {
            if !wanted.contains_key(&d.key()) && (d.store_dir().exists() || self.manifest_path(&d.key()).exists()) {
                info!("volume {}: removing this node's copy", d.name);
                let (dir, list) = (d.store_dir(), self.manifest_path(&d.key()));
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(dir);
                    let _ = std::fs::remove_file(list);
                })
                .await;
            }
        }
        for (key, def) in wanted {
            if self.active.lock().unwrap().contains_key(&key) {
                continue;
            }
            if self
                .failed
                .lock()
                .unwrap()
                .get(&def.name)
                .is_some_and(|(k, at, _)| *k == key && at.elapsed() < Duration::from_secs(3))
            {
                continue;
            }
            match self.start(node, &def).await {
                Ok(a) => {
                    self.failed.lock().unwrap().remove(&def.name);
                    self.active.lock().unwrap().insert(key, a);
                }
                Err(e) => {
                    let why = format!("{e:#}");
                    let mut failed = self.failed.lock().unwrap();
                    if failed.get(&def.name).is_none_or(|(k, _, w)| *k != key || *w != why) {
                        warn!("volume {}: {why} (tried again every few seconds)", def.name);
                    }
                    failed.insert(def.name.clone(), (key, Instant::now(), why));
                }
            }
        }
    }

    /// Every volume of this node, at once: who keeps the file list, and its newest version.
    async fn follow(&self, node: &Arc<Node>) {
        let all: Vec<Arc<Active>> = self.active.lock().unwrap().values().cloned().collect();
        let mut set = tokio::task::JoinSet::new();
        for a in all {
            let node = node.clone();
            set.spawn(async move { node.volumes.round(&node, &a).await });
        }
        set.join_all().await;
    }

    /// What the other nodes of the volume say (for `user`: only those where it has access
    /// answer; `Ok(None)`: the node is there but doesn't answer this).
    async fn states(&self, node: &Arc<Node>, def: &Def, user: Option<&str>) -> Vec<(NodeId, Result<Option<State>>)> {
        let mut set = tokio::task::JoinSet::new();
        for &n in def.nodes.iter().filter(|n| **n != node.id()) {
            let (node, pool, key, user) = (node.clone(), self.pool.clone(), def.key(), user.map(String::from));
            set.spawn(async move {
                let ask = pool.volume_state(&node, n, &key, user.as_deref());
                let r = match tokio::time::timeout(Duration::from_secs(3), ask).await {
                    Ok(Ok(Some(b))) => serde_json::from_slice::<State>(&b).map(Some).map_err(Into::into),
                    Ok(Ok(None)) => Ok(None),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(anyhow!("no answer")),
                };
                (n, r)
            });
        }
        set.join_all().await
    }

    /// One round for one volume: which node keeps the file list (the first that answers; it
    /// keeps it if most take it as theirs, and once it has the newest version any of them
    /// has), and the list from it when it changed.
    async fn round(&self, node: &Arc<Node>, a: &Active) {
        let v = &a.vol;
        let answers: Vec<(NodeId, State)> = self
            .states(node, &v.def, None)
            .await
            .into_iter()
            .filter_map(|(n, r)| Some((n, r.ok()??)))
            .collect();
        let now = Instant::now();
        let mine = v.state();
        let (lead, from, votes) = {
            let mut l = v.lead.lock().unwrap();
            for (n, _) in &answers {
                l.seen.insert(*n, now);
            }
            let there = |n: &NodeId| l.seen.get(n).is_some_and(|t| t.elapsed() < ANSWERED);
            decide(&v.def.nodes, v.me, there, &answers, &mine)
        };
        if let Some(n) = from
            && let Err(e) = self.adopt(node, a, n).await
        {
            warn!(
                "volume {}: the file list from {}: {e:#}",
                v.def.name,
                node.node_names(&[n]).join("")
            );
        }
        // Leading once it has the newest list of those that answered.
        let newest = answers.iter().map(|(_, st)| st.version).max().unwrap_or(0);
        let leading = lead == v.me && votes && v.state().version >= newest;
        let version = v.state().version;
        let mut l = v.lead.lock().unwrap();
        if (l.node, l.leading) != (Some(lead), leading) {
            let name = node.node_names(&[lead]).join("");
            match (leading, lead == v.me) {
                (true, _) => info!(
                    "volume {}: this node keeps the file list (version {version})",
                    v.def.name
                ),
                (false, true) => info!(
                    "volume {}: waiting for most of its nodes to answer before taking changes",
                    v.def.name
                ),
                (false, false) => info!("volume {}: {name} keeps the file list", v.def.name),
            }
        }
        l.node = Some(lead);
        l.leading = leading;
    }

    /// `from`'s file list, if it is newer than ours or the same version told otherwise.
    async fn adopt(&self, node: &Arc<Node>, a: &Active, from: NodeId) -> Result<()> {
        let v = &a.vol;
        let m = self.fetch_from(node, &v.def, from, None).await?;
        let mine = v.state();
        if m.version < mine.version || (m.version == mine.version && Wire::of(&m)?.hash == mine.hash) {
            return Ok(());
        }
        self.save_manifest(&m)?;
        v.set_manifest(m, a.mount.lock().unwrap().as_ref())
    }

    async fn fetch_from(&self, node: &Node, def: &Def, from: NodeId, user: Option<&str>) -> Result<Manifest> {
        let bytes = tokio::time::timeout(
            Duration::from_secs(120),
            self.pool.volume_manifest(node, from, &def.key(), user),
        )
        .await??
        .ok_or_else(|| anyhow!("no file list from {}", node.node_names(&[from]).join("")))?;
        let m: Manifest = serde_json::from_slice(&bytes)?;
        m.validate()?;
        if m.volume != def.key() {
            bail!("the file list of another volume");
        }
        Ok(m)
    }

    /// The node to take the file list from: the lead, else the one with the newest version.
    /// For `user`, the error says why there is none.
    async fn best(&self, node: &Arc<Node>, def: &Def, user: Option<&str>) -> Result<(NodeId, State)> {
        let answers = self.states(node, def, user).await;
        let refused = answers.iter().any(|(_, r)| matches!(r, Ok(None)));
        let mut ok: Vec<(NodeId, State)> = answers.into_iter().filter_map(|(n, r)| Some((n, r.ok()??))).collect();
        ok.sort_by_key(|(_, st)| (st.leading, st.version));
        if let Some(best) = ok.pop() {
            return Ok(best);
        }
        Err(match user {
            // The nodes answer a user only if it could log in there.
            Some(u) if refused => anyhow!(
                "{u} may not use volume {}: that needs SSH access to its nodes (meshvpn ssh allow there)",
                def.name
            ),
            _ if refused => anyhow!("the nodes of {} don't have it running yet", def.name),
            _ => anyhow!("none of the nodes of {} answers", def.name),
        })
    }

    /// The file list to start with: our saved copy, the newest another node of the group has,
    /// or a new one (on the first node: an empty volume, or the files of the source).
    async fn first_manifest(&self, node: &Arc<Node>, def: &Def) -> Result<Manifest> {
        if let Some(m) = self.load_manifest(&def.key()) {
            return Ok(m);
        }
        let m = match self.best(node, def, None).await {
            Ok((n, _)) => self.fetch_from(node, def, n, None).await?,
            Err(_) if def.keeper() == node.id() => match &def.source {
                Some(src) => {
                    let (src, key) = (PathBuf::from(src), def.key());
                    let (m, skipped) = tokio::task::spawn_blocking(move || scan(&src, &key)).await??;
                    info!(
                        "volume {}: {} files on the storage{}",
                        def.name,
                        m.files.len(),
                        if skipped > 0 {
                            format!(" ({skipped} links and special files left out)")
                        } else {
                            String::new()
                        }
                    );
                    m
                }
                None => Manifest {
                    volume: def.key(),
                    version: 1,
                    chunk: CHUNK,
                    files: vec![],
                },
            },
            Err(e) => return Err(e.context(format!("the file list of {}", def.name))),
        };
        self.save_manifest(&m)?;
        Ok(m)
    }

    async fn start(&self, node: &Arc<Node>, def: &Def) -> Result<Arc<Active>> {
        def.check()?;
        if let Some(src) = &def.source
            && !network_fs(Path::new(src)).with_context(|| format!("the source {src} is not here"))?
        {
            bail!("{src} is not on a network file system on this node");
        }
        let m = self.first_manifest(node, def).await?;
        let tree = fuse::Tree::build(&m.files)?;
        let dir = def.store_dir();
        let store = Arc::new(tokio::task::spawn_blocking(move || Store::open(&dir)).await??);
        let vol = Arc::new(Vol::new(def.clone(), node, self.pool.clone(), Some(store), m)?);
        let path = def.mount();
        let reader = Arc::new(Reader(vol.clone()));
        let user = crate::config::rootless();
        let mount = tokio::task::spawn_blocking(move || fuse::mount(&path, tree, reader, FUSE_THREADS, user)).await??;
        let stop = Arc::new(AtomicBool::new(false));
        let stager = {
            let (vol, stop) = (vol.clone(), stop.clone());
            std::thread::Builder::new()
                .name(format!("volume-copy-{}", def.name))
                .spawn(move || stage(&vol, &stop))?
        };
        info!(
            "volume {}: mounted at {} ({} files)",
            def.name,
            def.mount().display(),
            vol.manifest().files.len()
        );
        Ok(Arc::new(Active {
            vol,
            stop,
            mount: Mutex::new(Some(mount)),
            stager: Mutex::new(Some(stager)),
        }))
    }

    // ------------------------------------------------------------------- copying in and out

    /// The volume to copy into or out of, as this node can use it: its own (a node of the
    /// volume), or one that reads through the others.
    async fn handle(&self, node: &Arc<Node>, name: &str, user: Option<&str>) -> Result<Arc<Vol>> {
        let def = node
            .volume_defs()
            .into_iter()
            .find(|d| d.name == name && !d.removed)
            .ok_or_else(|| anyhow!("no volume {name} (see meshvpn volume list)"))?;
        if let Some(v) = self.vol(&def.key()) {
            return Ok(v);
        }
        let (from, _) = self.best(node, &def, user).await?;
        let m = self
            .fetch_from(node, &def, from, user)
            .await
            .with_context(|| format!("the file list of {name}"))?;
        Ok(Arc::new(Vol::new(def, node, self.pool.clone(), None, m)?))
    }

    /// A commit to the node that keeps the file list (asked again for a while when there is
    /// none just now, or it changes).
    async fn send_commit(&self, node: &Arc<Node>, v: &Vol, user: Option<&str>, c: Commit) -> Result<u64> {
        let body = serde_json::to_vec(&c)?;
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let err = match self.try_commit(node, v, user, &c, &body).await {
                Ok(n) => return Ok(n),
                Err((e, false)) => return Err(e),
                Err((e, true)) => e,
            };
            if Instant::now() > until {
                return Err(err);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// The error, and whether to ask again.
    async fn try_commit(
        &self,
        node: &Arc<Node>,
        v: &Vol,
        user: Option<&str>,
        c: &Commit,
        body: &[u8],
    ) -> Result<u64, (anyhow::Error, bool)> {
        // A node of the volume knows the lead; the others ask.
        let lead = match v.store {
            Some(_) => v.lead.lock().unwrap().node,
            None => match self.best(node, &v.def, user).await {
                Ok((n, st)) if st.leading => Some(n),
                Ok(_) => None,
                Err(e) => return Err((e, false)),
            },
        };
        let Some(lead) = lead else {
            return Err((anyhow!("no node of {} keeps its file list just now", v.def.name), true));
        };
        if lead == v.me {
            let who = Who {
                node: v.me,
                user: user.map(String::from),
            };
            return self.commit(&v.def.key(), &who, c.clone()).await.map_err(|e| {
                let again = e.downcast_ref::<NotLead>().is_some();
                (e, again)
            });
        }
        let name = node.node_names(&[lead]).join("");
        let answer = tokio::time::timeout(
            Duration::from_secs(120),
            self.pool.volume_commit(node, lead, &v.def.key(), user, body),
        )
        .await
        .map_err(|_| (anyhow!("{name} doesn't answer"), true))?
        .map_err(|e| (e, true))?
        .ok_or_else(|| (anyhow!("{name} refused the files"), false))?;
        let r: serde_json::Value = serde_json::from_slice(&answer).map_err(|e| (e.into(), false))?;
        match (r["version"].as_u64(), r["error"].as_str()) {
            (Some(n), _) => Ok(n),
            (_, Some(e)) => Err((anyhow!("{e}"), r["retry"] == true)),
            _ => Err((anyhow!("no answer from {name}"), false)),
        }
    }

    /// `meshvpn volume cp LOCAL... NAME:DIR`: every file into the volume (under DIR, with its
    /// name; directories with what is in them), for `user` (its files are read with `creds`).
    pub async fn upload(
        &self,
        node: &Arc<Node>,
        name: &str,
        dir: &str,
        local: Vec<PathBuf>,
        user: Option<String>,
        creds: Option<Creds>,
    ) -> Result<serde_json::Value> {
        let v = self.handle(node, name, user.as_deref()).await?;
        let dir = dir.trim_matches('/').to_string();
        if !dir.is_empty() && !valid_path(&dir) {
            bail!("bad path {dir:?} in the volume");
        }
        // (local file, path in the volume)
        let files = tokio::task::spawn_blocking({
            let (dir, creds) = (dir.clone(), creds.clone());
            move || -> Result<Vec<(PathBuf, String)>> {
                with_creds(creds.as_ref(), || -> Result<Vec<(PathBuf, String)>> {
                    let mut out = vec![];
                    for p in &local {
                        let base = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .ok_or_else(|| anyhow!("{}: no usable name", p.display()))?;
                        let target = if dir.is_empty() {
                            base.to_string()
                        } else {
                            format!("{dir}/{base}")
                        };
                        let m = std::fs::metadata(p).with_context(|| p.display().to_string())?;
                        if m.is_dir() {
                            let (list, _) = scan(p, "")?;
                            out.extend(
                                list.files
                                    .into_iter()
                                    .map(|e| (p.join(&e.path), format!("{target}/{}", e.path))),
                            );
                        } else {
                            out.push((p.clone(), target));
                        }
                    }
                    Ok(out)
                })
            }
        })
        .await??;
        let started = Instant::now();
        let chunk = v.manifest().chunk;
        let bytes = Arc::new(AtomicU64::new(0));
        let sem = Arc::new(tokio::sync::Semaphore::new(8));
        let mut set = tokio::task::JoinSet::new();
        for (local, path) in files {
            let (v, sem, bytes) = (v.clone(), sem.clone(), bytes.clone());
            let (this, user, creds) = (node.clone(), user.clone(), creds.clone());
            set.spawn(async move {
                let _p = sem.acquire_owned().await;
                upload_file(&this, &v, &local, path, chunk, &bytes, user.as_deref(), creds).await
            });
        }
        let mut add = vec![];
        let mut version = 0;
        let mut count = 0;
        while let Some(r) = set.join_next().await {
            add.push(r??);
            count += 1;
            if add.len() >= COMMIT_FILES {
                let c = Commit {
                    add: std::mem::take(&mut add),
                    remove: vec![],
                };
                version = self.send_commit(node, &v, user.as_deref(), c).await?;
            }
        }
        if !add.is_empty() {
            version = self
                .send_commit(node, &v, user.as_deref(), Commit { add, remove: vec![] })
                .await?;
        }
        let secs = started.elapsed().as_secs_f64();
        let b = bytes.load(Relaxed);
        Ok(serde_json::json!({
            "volume": name, "files": count, "bytes": b, "seconds": secs,
            "mb_s": b as f64 / secs.max(1e-6) / 1e6, "version": version,
        }))
    }

    /// `meshvpn volume rm NAME:PATH...`.
    pub async fn remove(&self, node: &Arc<Node>, name: &str, paths: Vec<String>, user: Option<String>) -> Result<u64> {
        let v = self.handle(node, name, user.as_deref()).await?;
        let paths: Vec<String> = paths.iter().map(|p| p.trim_matches('/').to_string()).collect();
        let m = v.manifest();
        for p in &paths {
            let dir = format!("{p}/");
            if !valid_path(p) || !m.files.iter().any(|f| f.path == *p || f.path.starts_with(&dir)) {
                bail!("{name}:{p} is not there");
            }
        }
        self.send_commit(
            node,
            &v,
            user.as_deref(),
            Commit {
                add: vec![],
                remove: paths,
            },
        )
        .await
    }

    /// `meshvpn volume cp NAME:PATH LOCAL`: a file or directory of the volume into the local
    /// directory `dest`, for `user`: only what it may read; the files are made with `creds`.
    pub async fn download(
        &self,
        node: &Arc<Node>,
        name: &str,
        path: &str,
        dest: PathBuf,
        user: Option<String>,
        creds: Option<Creds>,
    ) -> Result<serde_json::Value> {
        let v = self.handle(node, name, user.as_deref()).await?;
        let path = path.trim_matches('/').to_string();
        let m = v.manifest();
        let dir = format!("{path}/");
        let base = path.rsplit('/').next().unwrap_or("").to_string();
        // (entry, path below dest)
        let picked: Vec<(Entry, String)> = m
            .files
            .iter()
            .filter_map(|f| {
                if path.is_empty() {
                    Some((f.clone(), f.path.clone()))
                } else if f.path == path {
                    Some((f.clone(), base.clone()))
                } else {
                    f.path
                        .strip_prefix(&dir)
                        .map(|rest| (f.clone(), format!("{base}/{rest}")))
                }
            })
            .collect();
        if picked.is_empty() {
            bail!("{name}:{path} is not there");
        }
        // What the user may read, as the mount would let it (the nodes check it again).
        let reader = match &creds {
            Some(c) => c.clone(),
            None => creds_of(user.as_deref().unwrap_or("root")).unwrap_or(Creds {
                uid: unsafe { libc::geteuid() },
                gid: unsafe { libc::getegid() },
                groups: vec![],
            }),
        };
        if let Some((e, _)) = picked.iter().find(|(e, _)| !may_read(e, &reader)) {
            bail!("{name}:{}: permission denied", e.path);
        }
        let started = Instant::now();
        let v2 = v.clone();
        let vname = name.to_string();
        let (count, bytes) = tokio::task::spawn_blocking(move || -> Result<(usize, u64)> {
            with_creds(creds.as_ref(), || -> Result<(usize, u64)> {
                // As root: not into a directory others can change (they could swap a part
                // of the path for a link while the files are written).
                if creds.is_none() {
                    // SAFETY: plain getter.
                    let me = unsafe { libc::geteuid() };
                    crate::share::safe_destination(&dest, (me != 0).then_some(me))?;
                }
                std::fs::create_dir_all(&dest).with_context(|| dest.display().to_string())?;
                let dest = dest.canonicalize()?;
                let mut created = vec![];
                let mut bytes = 0;
                let mut data = fuse::Data::default();
                let chunk = v2.manifest().chunk;
                for (e, rel) in &picked {
                    let target = crate::share::inside(&dest, rel, &mut created)?;
                    let mut o = std::fs::OpenOptions::new();
                    // Its own mode (the umask applies): a private file stays private here.
                    o.write(true)
                        .create(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .mode(e.mode & 0o777);
                    let file = o.open(&target).with_context(|| target.display().to_string())?;
                    // (a pipe would hold this thread for good)
                    if !file.metadata()?.is_file() {
                        bail!("{} is not a regular file", target.display());
                    }
                    file.set_len(0)?;
                    let mut off = 0;
                    while off < e.size {
                        // (whole chunks: checked against their hashes)
                        let want = (e.size - off).min(chunk) as u32;
                        v2.read_entry(e, off, want, user.as_deref(), &mut data)
                            .map_err(|errno| {
                                anyhow!("{vname}:{}: {}", e.path, std::io::Error::from_raw_os_error(errno))
                            })?;
                        if data.total() == 0 {
                            break;
                        }
                        for part in data.parts() {
                            file.write_all_at(part, off)?;
                            off += part.len() as u64;
                        }
                    }
                    bytes += e.size;
                }
                Ok((picked.len(), bytes))
            })
        })
        .await??;
        let secs = started.elapsed().as_secs_f64();
        Ok(serde_json::json!({
            "volume": name, "files": count, "bytes": bytes, "seconds": secs,
            "mb_s": bytes as f64 / secs.max(1e-6) / 1e6,
        }))
    }

    /// `meshvpn volume list`: every volume, and how this node is doing with its own.
    pub fn status(&self, node: &Node) -> serde_json::Value {
        let defs = node.volume_defs();
        let active = self.active.lock().unwrap();
        let failed = self.failed.lock().unwrap();
        let list: Vec<serde_json::Value> = defs
            .iter()
            .filter(|d| !d.removed)
            .map(|d| {
                let here = active.get(&d.key()).map(|a| {
                    let (v, s) = (&a.vol, &a.vol.stats);
                    let m = v.manifest();
                    serde_json::json!({
                        "mounted": a.mount.lock().unwrap().is_some(),
                        "version": m.version,
                        "files": m.files.len(),
                        "bytes": m.files.iter().map(|f| f.size).sum::<u64>(),
                        "stored_bytes": v.store.as_ref().map_or(0, |s| s.bytes()),
                        "owned_bytes": s.owned_bytes.load(Relaxed),
                        "staged_bytes": s.staged_bytes.load(Relaxed),
                        "staged": s.done.load(Relaxed),
                        "stage_secs": s.stage_secs.load(Relaxed),
                        "failed_files": s.failed_files.load(Relaxed),
                        "read_local_bytes": s.local_bytes.load(Relaxed),
                        "read_remote_bytes": s.remote_bytes.load(Relaxed),
                        "read_source_bytes": s.source_bytes.load(Relaxed),
                        "errors": s.errors.load(Relaxed),
                        "note": s.note.lock().unwrap().clone(),
                        "lead": v.lead.lock().unwrap().node.map(|n| node.node_names(&[n]).join("")),
                        "leading": v.leading(),
                    })
                });
                serde_json::json!({
                    "name": d.name,
                    "source": d.source,
                    "copies": d.copies,
                    "mount": d.mount(),
                    "nodes": node.node_names(&d.nodes),
                    "member": d.nodes.contains(&node.id()),
                    "here": here,
                    "error": failed.get(&d.name).filter(|(k, _, _)| *k == d.key()).map(|(_, _, e)| e.clone()),
                })
            })
            .collect();
        serde_json::json!({ "volumes": list })
    }
}

/// One file into the volume: each chunk to the nodes that keep it. The entry for the commit.
#[allow(clippy::too_many_arguments)]
async fn upload_file(
    node: &Arc<Node>,
    v: &Vol,
    local: &Path,
    path: String,
    chunk: u64,
    bytes: &AtomicU64,
    user: Option<&str>,
    creds: Option<Creds>,
) -> Result<Entry> {
    if !valid_path(&path) {
        bail!("bad path {path:?}");
    }
    // Opened with the user's rights: what it can't read, it can't copy in.
    let opened = local.to_path_buf();
    let file = Arc::new(
        tokio::task::spawn_blocking(move || {
            with_creds(creds.as_ref(), || {
                Ok(std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&opened)?)
            })
        })
        .await?
        .with_context(|| local.display().to_string())?,
    );
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", local.display());
    }
    let id = new_id();
    let id128 = u128::from_str_radix(&id, 16)?;
    let size = meta.len();
    let mut hashes = vec![];
    for c in 0..size.div_ceil(chunk) {
        let len = size.saturating_sub(c * chunk).min(chunk) as usize;
        let f = file.clone();
        let data = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut buf = vec![0u8; len];
            f.read_exact_at(&mut buf, c * chunk)?;
            Ok(buf)
        })
        .await??;
        let hash = blake3::hash(&data).to_hex().to_string();
        let mut stored = 0;
        let mut why = String::new();
        for k in keepers(&v.def.nodes, id128, c, v.def.copies as usize) {
            let r = if k == v.me {
                let who = Who {
                    node: v.me,
                    user: user.map(String::from),
                };
                node.volumes.put(&v.def.key(), &who, &id, c as u32, &hash, &data)
            } else {
                match tokio::time::timeout(
                    Duration::from_secs(60),
                    v.pool
                        .volume_put(node, k, &v.def.key(), user, &id, c as u32, &hash, &data),
                )
                .await
                {
                    Ok(Ok(Some(_))) => Ok(()),
                    Ok(Ok(None)) => Err(anyhow!("refused (SSH access there, room on its disk?)")),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(anyhow!("timed out")),
                }
            };
            match r {
                Ok(()) => stored += 1,
                Err(e) => why = format!("{}: {e:#}", node.node_names(&[k]).join("")),
            }
        }
        // One copy is enough to go on (the others are missing until it is copied again).
        if stored == 0 {
            bail!("{}: no node took chunk {c} ({why})", local.display());
        }
        if stored < v.def.copies {
            warn!(
                "volume {}: {path}: chunk {c} in {stored} of {} copies ({why})",
                v.def.name, v.def.copies
            );
        }
        bytes.fetch_add(len as u64, Relaxed);
        hashes.push(hash);
    }
    Ok(Entry {
        path,
        id,
        size,
        mtime_ns: mtime_ns(&meta),
        mode: meta.mode() & 0o777,
        uid: 0,
        gid: 0,
        // The node that keeps the list sets it (whose the file is isn't the sender's to say).
        owner: None,
        src: false,
        hashes,
    })
}

/// One round's decision on a node of a volume, from what the others answered: the lead (the
/// first node of the group that answered, `there`; this one if none before it did), the node
/// to take a newer file list from (on the lead: the one with the newest; elsewhere: the lead,
/// when its list is newer or the same version with other content), and whether most of the
/// group takes this node as its lead.
fn decide(
    nodes: &[NodeId],
    me: NodeId,
    there: impl Fn(&NodeId) -> bool,
    answers: &[(NodeId, State)],
    mine: &State,
) -> (NodeId, Option<NodeId>, bool) {
    let lead = nodes.iter().copied().find(|n| *n == me || there(n)).unwrap_or(me);
    if lead != me {
        let from = answers
            .iter()
            .find(|(n, st)| {
                *n == lead && (st.version > mine.version || (st.version == mine.version && st.hash != mine.hash))
            })
            .map(|(n, _)| *n);
        return (lead, from, false);
    }
    let from = answers
        .iter()
        .filter(|(_, st)| st.version > mine.version)
        .max_by_key(|(_, st)| st.version)
        .map(|(n, _)| *n);
    let votes = 1 + answers.iter().filter(|(_, st)| st.lead == Some(me)).count();
    (lead, from, votes > nodes.len() / 2)
}

/// Waits (blocking) until the non-blocking socket `fd` takes more, until `deadline` at most.
fn writable(fd: i32, deadline: Instant) -> std::io::Result<()> {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
    if ms == 0 {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    // SAFETY: one valid pollfd.
    match unsafe { libc::poll(&mut p, 1, ms) } {
        0 => Err(std::io::ErrorKind::TimedOut.into()),
        n if n < 0 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Whether to try again (after waiting for `fd` to take more).
fn again(fd: i32, deadline: Instant) -> std::io::Result<()> {
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EAGAIN) => writable(fd, deadline),
        Some(libc::EINTR) => Ok(()),
        _ => Err(e),
    }
}

/// All of `buf` onto the non-blocking socket `fd`, waiting when it is full.
fn send_all(fd: i32, buf: &[u8], deadline: Instant) -> std::io::Result<()> {
    send_more(fd, buf, 0, deadline)
}

/// `send_all` with `flags`.
fn send_more(fd: i32, mut buf: &[u8], flags: i32, deadline: Instant) -> std::io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL | flags) };
        if n < 0 {
            again(fd, deadline)?;
        } else {
            buf = &buf[n as usize..];
        }
    }
    Ok(())
}

/// `len` bytes of `f` from `off` onto the non-blocking socket `fd`, by the kernel (sendfile).
fn sendfile_all(fd: i32, f: &std::fs::File, off: u64, len: u64, deadline: Instant) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let (Ok(mut off), Ok(end)) = (
        libc::off_t::try_from(off),
        libc::off_t::try_from(off.saturating_add(len)),
    ) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    while off < end {
        // SAFETY: valid descriptors; sendfile advances `off`.
        let n = unsafe { libc::sendfile(fd, f.as_raw_fd(), &mut off, (end - off) as usize) };
        match n {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n if n < 0 => again(fd, deadline)?,
            _ => {}
        }
    }
    Ok(())
}

/// A node serving many files (and FUSE) needs more descriptors than the usual 1024.
fn raise_open_files() {
    // SAFETY: zeroed is a valid rlimit; the results are checked.
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 && r.rlim_cur < r.rlim_max {
            r.rlim_cur = r.rlim_max.min(1 << 20);
            libc::setrlimit(libc::RLIMIT_NOFILE, &r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b: u8) -> NodeId {
        crate::keys::Key32([b; 32])
    }

    #[test]
    fn the_first_that_answers_leads_with_most_votes() {
        let nodes = [id(1), id(2), id(3)];
        let st = |version, hash: &str, lead: Option<NodeId>| State {
            version,
            hash: hash.into(),
            lead,
            leading: false,
        };
        let mine = st(5, "x", None);
        // All there: 1 leads; 2 follows it.
        let all = |_: &NodeId| true;
        let answers = [(id(2), st(5, "x", Some(id(1)))), (id(3), st(5, "x", Some(id(1))))];
        assert_eq!(decide(&nodes, id(1), all, &answers, &mine), (id(1), None, true));
        let answers2 = [(id(1), st(6, "y", Some(id(1)))), (id(3), st(5, "x", Some(id(1))))];
        assert_eq!(
            decide(&nodes, id(2), all, &answers2, &mine),
            (id(1), Some(id(1)), false)
        );
        // Same version, other list: the lead's wins.
        let answers3 = [(id(1), st(5, "z", Some(id(1))))];
        assert_eq!(decide(&nodes, id(2), all, &answers3, &mine).1, Some(id(1)));
        // 1 gone: 2 leads once 3 takes it as its lead, after taking 3's newer list.
        let not1 = |n: &NodeId| *n != id(1);
        let answers4 = [(id(3), st(7, "w", Some(id(2))))];
        assert_eq!(
            decide(&nodes, id(2), not1, &answers4, &mine),
            (id(2), Some(id(3)), true)
        );
        let answers5 = [(id(3), st(5, "x", None))];
        assert_eq!(decide(&nodes, id(2), not1, &answers5, &mine), (id(2), None, false));
        // Alone of three, or one of two: no lead.
        assert_eq!(decide(&nodes, id(2), |_| false, &[], &mine), (id(2), None, false));
        assert_eq!(decide(&nodes[..2], id(2), |_| false, &[], &mine), (id(2), None, false));
        assert_eq!(decide(&nodes[..1], id(1), |_| false, &[], &mine), (id(1), None, true));
    }

    #[test]
    fn reads_in_order_are_told_from_jumps() {
        let a = Ahead::default();
        assert!(a.in_order(1, 0, 128 << 10));
        assert!(a.in_order(1, 128 << 10, 256 << 10));
        // (a little out of order: the kernel's threads)
        assert!(a.in_order(1, 512 << 10, 640 << 10));
        assert!(a.in_order(1, 384 << 10, 512 << 10));
        // A jump far away, then on from there.
        assert!(!a.in_order(1, 100 * CHUNK, 100 * CHUNK + 4096));
        assert!(a.in_order(1, 100 * CHUNK + 4096, 100 * CHUNK + 8192));
        // Another file, not from its start.
        assert!(!a.in_order(2, 5 * CHUNK, 5 * CHUNK + 4096));
    }

    #[test]
    fn chunks_spread_evenly_and_stay_put() {
        let three = [id(1), id(2), id(3)];
        let mut count: HashMap<NodeId, usize> = HashMap::new();
        for c in 0..3000 {
            *count.entry(keepers(&three, 42, c, 1)[0]).or_default() += 1;
        }
        assert!(count.values().all(|n| (850..1150).contains(n)), "{count:?}");
        // A fourth node takes about a quarter, only from the others: nothing moves between them.
        let four = [id(1), id(2), id(3), id(4)];
        let mut moved = 0;
        for c in 0..3000 {
            let (a, b) = (keepers(&three, 7, c, 1)[0], keepers(&four, 7, c, 1)[0]);
            if a != b {
                assert_eq!(b, id(4));
                moved += 1;
            }
        }
        assert!((600..900).contains(&moved), "{moved}");
        // Two copies: on two different nodes, the first as with one.
        for c in 0..100 {
            let two = keepers(&three, 9, c, 2);
            assert!(two.len() == 2 && two[0] != two[1] && two[0] == keepers(&three, 9, c, 1)[0]);
        }
    }

    #[test]
    fn store_keeps_chunks_across_restarts() {
        let dir = std::env::temp_dir().join(format!("meshvpn-vol-{}", rand::random::<u64>()));
        {
            let s = Store::open(&dir).unwrap();
            s.put(3, 0, b"hello").unwrap();
            s.put(3, 1, b"world!").unwrap();
            let mut out = b"x".to_vec();
            s.read_into(3, 1, 1, 4, &mut out).unwrap().unwrap();
            assert_eq!(out, b"xorld");
            assert!(s.read_into(3, 1, 4, 4, &mut out).unwrap().is_err());
            assert_eq!(out, b"xorld");
        }
        // A temporary file of a crash is cleaned away.
        std::fs::write(dir.join(format!("{:032x}", 3u128)).join(".2.123"), b"half").unwrap();
        let s = Store::open(&dir).unwrap();
        let mut out = vec![];
        s.read_into(3, 0, 0, 5, &mut out).unwrap().unwrap();
        assert_eq!(out, b"hello");
        assert!(s.has(3, 1) && !s.has(3, 2) && !s.has(4, 0));
        // Fresh chunks of files the list doesn't have stay (an upload may commit them yet).
        assert_eq!(s.collect(&HashSet::new(), &HashSet::new()), 0);
        // Old ones too while chunks still come in (an upload going on) - unless they left the
        // list; once none came for a while, all of them.
        let old = SystemTime::now() - GC_AFTER - Duration::from_secs(60);
        s.put(5, 0, b"other").unwrap();
        for id in [3u128, 5] {
            std::fs::File::open(dir.join(format!("{id:032x}")))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        assert_eq!(s.collect(&HashSet::new(), &HashSet::new()), 0);
        assert_eq!(s.collect(&HashSet::new(), &HashSet::from([5])), 1);
        assert!(s.has(3, 0) && !s.has(5, 0));
        *s.last_put.lock().unwrap() = Instant::now() - GC_AFTER;
        assert_eq!(s.collect(&HashSet::from([7]), &HashSet::new()), 1);
        assert!(!s.has(3, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entry(p: &str, size: u64) -> Entry {
        Entry {
            path: p.into(),
            id: new_id(),
            size,
            mtime_ns: 0,
            mode: 0o644,
            uid: 0,
            gid: 0,
            owner: None,
            src: false,
            hashes: vec!["00".repeat(32); size.div_ceil(CHUNK) as usize],
        }
    }

    #[test]
    fn paths_and_what_they_cover() {
        let deep = |n: usize| vec!["d"; n].join("/");
        assert!(valid_path("a/b.txt") && valid_path(&deep(MAX_DEPTH)) && valid_path(&"n".repeat(MAX_NAME)));
        for bad in ["", "/a", "a//b", "a/../b", "a/.", "a\0b"] {
            assert!(!valid_path(bad), "{bad:?}");
        }
        assert!(!valid_path(&deep(MAX_DEPTH + 1)) && !valid_path(&"n".repeat(MAX_NAME + 1)));
        let gone = HashSet::from(["a/b", "c"]);
        assert!(covered(&gone, "a/b") && covered(&gone, "a/b/x/y") && covered(&gone, "c/z"));
        assert!(!covered(&gone, "a") && !covered(&gone, "a/bc") && !covered(&gone, "cc/z"));
        assert!(!covered(&HashSet::new(), "a"));
    }

    #[test]
    fn rights_as_the_kernel_has_them() {
        let mut e = entry("f", 1);
        (e.uid, e.gid, e.mode) = (1000, 100, 0o640);
        let who = |uid, gid, groups: &[u32]| Creds {
            uid,
            gid,
            groups: groups.to_vec(),
        };
        assert!(may_read(&e, &who(1000, 1000, &[])), "owner");
        assert!(may_read(&e, &who(1001, 5, &[100])), "group");
        assert!(!may_read(&e, &who(1001, 5, &[6])), "others");
        assert!(may_read(&e, &who(0, 0, &[])), "root");
        e.mode = 0o604;
        assert!(
            !may_read(&e, &who(1001, 100, &[])),
            "group bits count for the group, not others'"
        );
        assert!(may_read(&e, &who(1002, 7, &[])));
        assert!(may_change(&e, &who(1000, 1, &[])) && may_change(&e, &who(0, 0, &[])));
        assert!(!may_change(&e, &who(1001, 100, &[100])));
        // An owner by name that this machine doesn't have: nobody's.
        e.owner = Some("no-such-account-here".into());
        assert_eq!(owner_ids(&e), (65534, 65534));
        assert!(!may_change(&e, &who(1000, 100, &[])));
    }

    #[test]
    fn commits() {
        let mut m = Manifest {
            volume: "v-1".into(),
            version: 1,
            chunk: CHUNK,
            files: vec![],
        };
        m.apply(&Commit {
            add: vec![entry("a/b.bin", 10), entry("a/c.bin", CHUNK + 1), entry("d.bin", 0)],
            remove: vec![],
        })
        .unwrap();
        assert_eq!(m.version, 2);
        // A file replaced keeps its path, with a new id.
        let again = entry("a/b.bin", 20);
        m.apply(&Commit {
            add: vec![again.clone()],
            remove: vec![],
        })
        .unwrap();
        assert_eq!(m.files.len(), 3);
        assert!(m.files.contains(&again));
        // A file where a directory is: refused, nothing changes.
        assert!(
            m.apply(&Commit {
                add: vec![entry("a", 1)],
                remove: vec![]
            })
            .is_err()
        );
        assert_eq!((m.version, m.files.len()), (3, 3));
        // A directory removed with what is in it.
        m.apply(&Commit {
            add: vec![],
            remove: vec!["a".into()],
        })
        .unwrap();
        assert_eq!(m.files.len(), 1);
        // Another file's id (its chunks, under other rights), in any spelling: refused.
        let mut theirs = entry("steal", 4);
        theirs.id = m.files[0].id.clone();
        assert!(
            m.apply(&Commit {
                add: vec![theirs.clone()],
                remove: vec![]
            })
            .is_err()
        );
        theirs.id = theirs.id.to_uppercase();
        assert!(
            m.apply(&Commit {
                add: vec![theirs],
                remove: vec![]
            })
            .is_err()
        );
        let one = entry("twice", 1);
        assert!(
            m.apply(&Commit {
                add: vec![
                    one.clone(),
                    Entry {
                        path: "twice2".into(),
                        ..one
                    }
                ],
                remove: vec![]
            })
            .is_err()
        );
        // Nothing to do: no new version (every node would fetch the list for nothing).
        assert!(m.apply(&Commit::default()).is_err());
        assert!(
            m.apply(&Commit {
                add: vec![],
                remove: vec!["not/there".into()]
            })
            .is_err()
        );
        assert_eq!(m.version, 4);
        // A list with two entries of one id is refused.
        let mut twice = m.clone();
        let mut copy = twice.files[0].clone();
        copy.path = "copy".into();
        twice.files.push(copy);
        assert!(twice.validate().is_err());
        // Paths that lead out, and chunk lists that don't fit.
        let mut bad = entry("x", 10);
        bad.path = "../etc/passwd".into();
        assert!(
            m.apply(&Commit {
                add: vec![bad],
                remove: vec![]
            })
            .is_err()
        );
        let mut bad = entry("x", 10);
        bad.hashes.clear();
        assert!(
            m.apply(&Commit {
                add: vec![bad],
                remove: vec![]
            })
            .is_err()
        );
        assert!(fuse::Tree::build(&m.files).is_ok());
    }
}
