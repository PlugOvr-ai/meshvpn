//! `meshvpn desktop <node>`: serves the viewer on 127.0.0.1 and connects each browser tab to
//! the node's desktop session through SSH (`meshvpn desktop attach` there), so the logins,
//! rules and keys of `meshvpn ssh` apply unchanged.

use anyhow::{Context, Result, bail};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::proto;
use crate::agent::{NodeView, Remote};

const PAGE: &str = include_str!("viewer.html");

pub struct Target {
    pub node: NodeView,
    pub remote: Remote,
    /// "auto" (the node's choice), "system", "xfce", "mate", "cinnamon", "plain" or "screen".
    pub session: &'static str,
}

impl Target {
    /// For MESHVPN_DESKTOP_BRIDGE: no mesh lookup.
    pub fn test(name: &str, user: Option<&str>) -> Self {
        Target {
            node: NodeView::named(name),
            remote: Remote {
                user: user.map(String::from).unwrap_or_else(Remote::default_user),
                socks: false,
                timeout: std::time::Duration::from_secs(30),
                ..Default::default()
            },
            session: "auto",
        }
    }

    pub fn label(&self) -> String {
        format!("{}@{}", self.remote.user, self.node.name)
    }

    /// `meshvpn desktop attach` on the node. Tests can swap in another command with
    /// MESHVPN_DESKTOP_BRIDGE (e.g. `docker exec -i box meshvpn desktop attach`).
    fn command(&self) -> tokio::process::Command {
        self.std_command().into()
    }

    /// The same as a plain process (`desktop do`).
    pub fn std_command(&self) -> std::process::Command {
        if let Ok(cmd) = std::env::var("MESHVPN_DESKTOP_BRIDGE") {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(cmd);
            return c;
        }
        let mut script =
            "exec \"$(command -v meshvpn || echo \"$HOME/.local/bin/meshvpn\")\" desktop attach".to_string();
        // Only when asked: nodes before 0.13 don't know the option.
        if self.session != "auto" {
            script.push_str(&format!(" --session {}", self.session));
        }
        self.remote.command(&self.node, &script)
    }
}

/// A running viewer: its link (with the access token) and port.
pub struct Viewer {
    pub url: String,
    pub port: u16,
    pub activity: Arc<Activity>,
}

/// Browser tabs connected, and when the last one left (a viewer in the background ends when
/// nobody has used it for a while).
pub struct Activity {
    open: std::sync::atomic::AtomicUsize,
    last: std::sync::Mutex<std::time::Instant>,
}

impl Activity {
    fn touch(&self) {
        *self.last.lock().unwrap() = std::time::Instant::now();
    }

    /// Nobody connected, for how long.
    pub fn idle(&self) -> Option<std::time::Duration> {
        (self.open.load(std::sync::atomic::Ordering::SeqCst) == 0).then(|| self.last.lock().unwrap().elapsed())
    }
}

/// Serves the viewer for `target` in the background and returns its link. In an SSH session
/// (port 0) a fixed port from 7880 on, so the forwarding command stays the same.
pub fn start(target: Target, port: u16) -> Result<Viewer> {
    let listener = if port == 0 && ssh_session().is_some() {
        (7880..7900)
            .find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok())
            .map(Ok)
            .unwrap_or_else(|| std::net::TcpListener::bind(("127.0.0.1", 0)))
    } else {
        std::net::TcpListener::bind(("127.0.0.1", port))
    }
    .context("listening on 127.0.0.1")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let token: String = crate::keys::random32()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let url = format!("http://127.0.0.1:{port}/#{token}");
    let activity = Arc::new(Activity {
        open: 0.into(),
        last: std::sync::Mutex::new(std::time::Instant::now()),
    });
    let act = activity.clone();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Runtime::new() else { return };
        rt.block_on(async move {
            let Ok(listener) = TcpListener::from_std(listener) else {
                return;
            };
            let target = Arc::new(target);
            let tokens = Arc::new(std::sync::Mutex::new(Tokens {
                link: Some(token),
                sessions: std::collections::HashSet::new(),
            }));
            while let Ok((stream, _)) = listener.accept().await {
                let (target, tokens, act) = (target.clone(), tokens.clone(), act.clone());
                tokio::spawn(async move {
                    act.touch();
                    if let Err(e) = handle(stream, &target, &tokens, &act).await {
                        tracing::debug!("viewer connection: {e:#}");
                    }
                    act.touch();
                });
            }
        });
    });
    Ok(Viewer { url, port, activity })
}

/// How long a viewer in the background waits for a browser, and lives after the last tab
/// closed.
const IDLE_END: std::time::Duration = std::time::Duration::from_secs(600);

/// `meshvpn desktop <node> --json`: the viewer in a process of its own (it outlives this
/// command); returns what it wrote on start: {url, port, pid, ...}. `args`: this command's
/// arguments for that process (it gets `--serve-to`), `env`: password logins for it.
pub fn background(args: &[std::ffi::OsString], env: Option<(&str, String)>) -> Result<serde_json::Value> {
    let dir = std::env::temp_dir().join(format!("meshvpn-viewer-{:016x}", rand::random::<u64>()));
    // The file has the viewer's address with its secret.
    #[cfg_attr(windows, allow(unused_mut))]
    let mut make = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(&dir)?;
    let file = dir.join("viewer.json");
    let exe = crate::update::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .arg("--serve-to")
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some((k, v)) = env {
        cmd.env(k, v);
    }
    crate::sys::detach(&mut cmd);
    let mut child = cmd.spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let result = loop {
        if let Ok(text) = std::fs::read_to_string(&file)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            break Ok(v);
        }
        if let Ok(Some(_)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut err);
            }
            break Err(anyhow::anyhow!("{}", err.trim().trim_start_matches("error: ")));
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err(anyhow::anyhow!("the viewer did not start"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The viewer process of `background`: serves, writes its link to `file`, ends after
/// IDLE_END without a browser.
pub fn serve_to(target: Target, port: u16, file: &std::path::Path) -> Result<()> {
    let (label, node, user) = (target.label(), target.node.name.clone(), target.remote.user.clone());
    let v = start(target, port)?;
    let info = serde_json::json!({
        "url": v.url,
        "port": v.port,
        "pid": std::process::id(),
        "node": node,
        "user": user,
        "desktop": label,
        "ends": format!("{} minutes after the last browser tab closed (or kill the pid)", IDLE_END.as_secs() / 60),
    });
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, info.to_string())?;
    std::fs::rename(&tmp, file)?;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(5));
        if v.activity.idle().is_some_and(|d| d >= IDLE_END) {
            return Ok(());
        }
    }
}

/// `meshvpn desktop <node>`: print the link (clickable in the terminal), open a browser only
/// with `--open`, serve until Ctrl+C. Opening by default started an X browser under WSL.
pub fn run(target: Target, port: u16, open_browser: bool) -> Result<()> {
    let label = target.label();
    // No key for the node: log in once now (password), every tab uses that connection.
    if std::env::var_os("MESHVPN_DESKTOP_BRIDGE").is_none() {
        target.remote.log_in(std::slice::from_ref(&target.node));
    }
    let v = start(target, port)?;
    println!("Desktop of {label}: {}", terminal_link(&v.url));
    match ssh_hint(v.port) {
        Some(lines) => {
            for l in lines {
                println!("{l}");
            }
        }
        None => {
            if !open_browser {
                println!("Ctrl+click the link (or copy it into a browser on this machine).");
            } else if !open_url(&v.url) {
                println!("(open it in a browser on this machine)");
            }
        }
    }
    println!("Press Ctrl+C to stop.");
    loop {
        std::thread::park();
    }
}

/// (server address, server port, user) when running inside an SSH login.
pub fn ssh_session() -> Option<(String, u16, String)> {
    let c = std::env::var("SSH_CONNECTION").ok()?;
    let f: Vec<&str> = c.split_whitespace().collect();
    let (ip, port) = (f.get(2)?.to_string(), f.get(3)?.parse().ok()?);
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| Remote::default_user());
    Some((ip, port, user))
}

/// How to reach a viewer on this machine from the computer the SSH login came from.
pub fn ssh_hint(port: u16) -> Option<Vec<String>> {
    let (ip, sport, user) = ssh_session()?;
    let host = if ip.contains(':') { format!("[{ip}]") } else { ip };
    let p = if sport == 22 {
        String::new()
    } else {
        format!(" -p {sport}")
    };
    Some(vec![
        "You are logged in over SSH, so open it on the computer you came from:".into(),
        format!("  ssh -L {port}:127.0.0.1:{port}{p} {user}@{host}"),
        "  (or in this SSH session: press Enter, type ~C, then".into(),
        format!("   -L {port}:127.0.0.1:{port} and Enter) - then open the link there."),
    ])
}

/// The URL as a terminal hyperlink (OSC 8) when stdout is a terminal; terminals without
/// hyperlinks ignore the escape and show the plain URL, which most of them link by themselves.
pub fn terminal_link(url: &str) -> String {
    use std::io::IsTerminal;
    // Windows: only Windows Terminal; the old console window would print the escape as text.
    let capable = if cfg!(windows) {
        std::env::var_os("WT_SESSION").is_some()
    } else {
        std::env::var("TERM").map_or(true, |t| t != "dumb")
    };
    if std::io::stdout().is_terminal() && capable {
        format!("\x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\")
    } else {
        url.to_string()
    }
}

fn own_port(s: &TcpStream) -> u16 {
    s.local_addr().map(|a| a.port()).unwrap_or(0)
}

/// Is the connection from 127.0.0.1:`port` to our `ours` one of this user's (or root's)? The
/// kernel lists each socket's owner in /proc/net/tcp. Where it can't tell (no /proc): yes.
fn peer_is_us(port: u16, ours: u16) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(mut table) = std::fs::read_to_string("/proc/net/tcp") else {
            return true;
        };
        // An IPv6 socket may connect to 127.0.0.1 too: it is in the other table.
        table.push_str(&std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default());
        const MAPPED: &str = "0000000000000000FFFF0000";
        let (local, remote) = (format!("0100007F:{port:04X}"), format!("0100007F:{ours:04X}"));
        let me = unsafe { libc::geteuid() };
        let owner = table.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let is = |a: &str, b: &str| a.strip_prefix(MAPPED).unwrap_or(a) == b;
            (f.len() > 7 && is(f[1], &local) && is(f[2], &remote)).then(|| f[7].parse::<u32>().ok())
        });
        match owner {
            Some(Some(uid)) => uid == me || uid == 0,
            // In WSL a browser in Windows connects from outside Linux (mirrored networking): no
            // Linux socket is its end. Other Linux users' programs always show in the table.
            None => crate::sys::wsl(),
            Some(None) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (port, ours);
        true
    }
}

pub fn open_url(url: &str) -> bool {
    for cmd in ["xdg-open", "open", "wslview"] {
        let ok = std::process::Command::new(cmd)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
        if ok {
            return true;
        }
    }
    false
}

async fn read_head(stream: &mut TcpStream) -> Result<String> {
    let mut head = vec![];
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut b).await? == 0 || head.len() > 16384 {
            bail!("bad request");
        }
        head.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// Who may use the viewer: the link's token, once (it may show in the list of processes, as an
/// argument of the browser), swapped for a session token the page keeps.
struct Tokens {
    link: Option<String>,
    sessions: std::collections::HashSet<String>,
}

async fn handle(
    mut stream: TcpStream,
    target: &Target,
    tokens: &std::sync::Mutex<Tokens>,
    activity: &Activity,
) -> Result<()> {
    let head = read_head(&mut stream).await?;
    let mut lines = head.lines();
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let header = |name: &str| {
        head.lines()
            .skip(1)
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)))
            .map(|(_, v)| v.trim().to_string())
    };
    let given = path
        .split_once("token=")
        .map(|(_, t)| t.split('&').next().unwrap_or_default().to_string());
    // Only this page itself (same address and port; a POST from it), never another site.
    let own = format!(
        "http://127.0.0.1:{}",
        stream.local_addr().map(|a| a.port()).unwrap_or(0)
    );
    let same_origin =
        header("Origin").is_none_or(|o| o == own) && header("Host").is_some_and(|h| own.ends_with(&format!("//{h}")));
    let method = head.split_whitespace().next().unwrap_or_default().to_string();
    if path.starts_with("/session") {
        // The link may show in the list of processes (the browser's argument): only this
        // user's own programs redeem it, not another local user who saw it first.
        let ours = stream
            .peer_addr()
            .is_ok_and(|a| peer_is_us(a.port(), own_port(&stream)));
        let session = (method == "POST" && same_origin && ours)
            .then(|| {
                let mut t = tokens.lock().unwrap();
                match (&t.link, &given) {
                    (Some(l), Some(g)) if l == g => {
                        t.link = None;
                        let s: String = crate::keys::random32().iter().map(|b| format!("{b:02x}")).collect();
                        t.sessions.insert(s.clone());
                        Some(s)
                    }
                    _ => None,
                }
            })
            .flatten();
        let resp = match session {
            Some(s) => {
                let body = format!("{{\"session\":\"{s}\"}}");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }
            None => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        };
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }
    if !path.starts_with("/ws") {
        let body = PAGE.replace("__TITLE__", &html_escape(&target.label()));
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }
    // The page passes its session token; other sites can't know it.
    let ok_token = same_origin && given.is_some_and(|g| tokens.lock().unwrap().sessions.contains(&g));
    let (Some(key), true) = (header("Sec-WebSocket-Key"), ok_token) else {
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await?;
        return Ok(());
    };
    let accept = {
        use base64::Engine;
        use sha1::Digest;
        let mut h = sha1::Sha1::new();
        h.update(key.as_bytes());
        h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        base64::engine::general_purpose::STANDARD.encode(h.finalize())
    };
    stream
        .write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    stream.set_nodelay(true).ok();
    activity.open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let r = bridge(stream, target).await;
    activity.touch();
    activity.open.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    r
}

/// One browser tab <-> `meshvpn desktop attach` on the node.
async fn bridge(stream: TcpStream, target: &Target) -> Result<()> {
    let mut cmd = target.command();
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (mut ws_r, ws_w) = stream.into_split();
    let ws_w = Arc::new(tokio::sync::Mutex::new(ws_w));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = proto::frame(proto::S_NOTICE, format!("cannot run ssh: {e}").as_bytes());
            ws_send(&ws_w, &msg).await?;
            return Ok(());
        }
    };
    let mut to_remote = child.stdin.take().unwrap();
    let mut from_remote = child.stdout.take().unwrap();
    let mut errors = child.stderr.take().unwrap();

    // node -> browser: one WebSocket message per protocol message
    let w = ws_w.clone();
    let down = tokio::spawn(async move {
        let mut buf = vec![];
        let mut chunk = vec![0u8; 256 * 1024];
        loop {
            match from_remote.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    let Ok(msgs) = proto::split(&mut buf) else { break };
                    for m in msgs {
                        if ws_send(&w, &m).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });
    // browser -> node
    let up = async {
        while let Ok(Some(m)) = ws_read(&mut ws_r, &ws_w).await {
            if to_remote.write_all(&m).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
    let _ = child.start_kill();
    // If ssh failed, tell the browser why.
    let mut err = String::new();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), errors.read_to_string(&mut err)).await;
    if !err.trim().is_empty() {
        let msg = proto::frame(proto::S_NOTICE, format!("connection ended: {}", err.trim()).as_bytes());
        let _ = ws_send(&ws_w, &msg).await;
    }
    Ok(())
}

async fn ws_send(w: &tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>, data: &[u8]) -> Result<()> {
    let mut f = Vec::with_capacity(data.len() + 10);
    f.push(0x82); // FIN + binary
    match data.len() {
        n if n < 126 => f.push(n as u8),
        n if n < 65536 => {
            f.push(126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    f.extend_from_slice(data);
    w.lock().await.write_all(&f).await?;
    Ok(())
}

/// The next data message (continuations joined, pings answered); None when closed.
async fn ws_read(
    r: &mut tokio::net::tcp::OwnedReadHalf,
    w: &tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>,
) -> Result<Option<Vec<u8>>> {
    let mut msg = vec![];
    loop {
        let mut h = [0u8; 2];
        if r.read_exact(&mut h).await.is_err() {
            return Ok(None);
        }
        let (fin, op) = (h[0] & 0x80 != 0, h[0] & 0x0f);
        let masked = h[1] & 0x80 != 0;
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b).await?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).await?;
            len = u64::from_be_bytes(b);
        }
        if len > proto::MAX_MESSAGE as u64 {
            bail!("message too large");
        }
        let mut mask = [0u8; 4];
        if masked {
            r.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len as usize];
        r.read_exact(&mut payload).await?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        match op {
            0x8 => return Ok(None),
            0x9 => {
                let mut f = vec![0x8a, payload.len().min(125) as u8];
                f.extend_from_slice(&payload[..payload.len().min(125)]);
                w.lock().await.write_all(&f).await?;
            }
            0xa => {}
            _ => {
                msg.extend_from_slice(&payload);
                if fin {
                    return Ok(Some(msg));
                }
            }
        }
    }
}

/// Text for an HTML page.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_of_our_own_is_ours() {
        use super::peer_is_us;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = l.local_addr().unwrap().port();
        let c = std::net::TcpStream::connect(("127.0.0.1", ours)).unwrap();
        let port = c.local_addr().unwrap().port();
        assert!(peer_is_us(port, ours));
        // No such connection: not ours.
        assert!(!peer_is_us(port.wrapping_add(1), ours));
    }

    #[test]
    fn titles_are_escaped() {
        assert_eq!(super::html_escape("a<script>&\"'"), "a&lt;script&gt;&amp;&quot;&#39;");
    }
}
