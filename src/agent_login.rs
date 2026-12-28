//! Password logins for nodes without an SSH key login: the password is asked once on the
//! terminal and used for every node that refuses the keys. Each such node gets one SSH
//! connection that the commands share (OpenSSH connection sharing). Unix only.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use super::{NodeView, Remote, RunResult};

/// The environment variable that hands the shared connections to a detached launcher.
const HANDOVER: &str = "MESHVPN_SSH_LOGINS";
/// For `meshvpn` started as ssh's askpass program: the file with the password.
const ASKPASS: &str = "MESHVPN_ASKPASS_FILE";

/// Shared connections of password logins, by node name. Clones share them; the last clone
/// closes the connections this process opened.
#[derive(Clone, Default)]
pub struct Logins(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    loaded: bool,
    /// A private directory for the sockets (and, for a moment, the password).
    dir: Option<PathBuf>,
    sockets: HashMap<String, PathBuf>,
    /// Nodes whose connections were handed on to another process (theirs to close now).
    handed: HashSet<String>,
    /// Asked already (the empty answer skips: no further asking).
    asked: bool,
    password: Option<String>,
    /// Nodes already checked for a key login (`Remote::log_in`).
    probed: HashSet<String>,
}

impl State {
    fn load(&mut self) {
        if std::mem::replace(&mut self.loaded, true) {
            return;
        }
        // Handed over by the process that started this one: ours now (closed when done).
        for line in std::env::var(HANDOVER).unwrap_or_default().lines() {
            if let Some((node, path)) = line.split_once('\t') {
                let path = PathBuf::from(path);
                self.dir = path.parent().map(PathBuf::from);
                self.sockets.insert(node.into(), path);
            }
        }
    }

    fn dir(&mut self) -> Result<PathBuf> {
        if let Some(d) = &self.dir {
            return Ok(d.clone());
        }
        let d = std::env::temp_dir().join(format!("meshvpn-ssh-{:016x}", rand::random::<u64>()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&d)?;
        self.dir = Some(d.clone());
        Ok(d)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(p) = self.password.as_mut() {
            // SAFETY: zero bytes are valid UTF-8.
            unsafe { p.as_bytes_mut().fill(0) };
        }
        for (node, path) in &self.sockets {
            if !self.handed.contains(node) {
                let _ = Command::new("ssh")
                    .arg("-S")
                    .arg(path)
                    .args(["-O", "exit", "meshvpn"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Logins {
    /// The shared connection to `node`, if there is a working one (re-made with the password
    /// if it broke).
    pub(super) fn socket(&self, remote: &Remote, node: &NodeView) -> Option<PathBuf> {
        let mut st = self.0.lock().unwrap();
        st.load();
        let path = st.sockets.get(&node.name)?.clone();
        if alive(&path) {
            return Some(path);
        }
        st.sockets.remove(&node.name);
        let password = st.password.clone()?;
        let path = master(remote, node, &mut st, Some(&password)).ok()?;
        st.sockets.insert(node.name.clone(), path.clone());
        Some(path)
    }

    /// Passes the connections on to a process started from here (`launch --detach`): an
    /// environment variable for it. That process closes them.
    pub fn hand_over(&self) -> (&'static str, String) {
        let mut st = self.0.lock().unwrap();
        st.load();
        let v = st
            .sockets
            .iter()
            .map(|(n, p)| format!("{n}\t{}\n", p.display()))
            .collect();
        let nodes: Vec<String> = st.sockets.keys().cloned().collect();
        st.handed.extend(nodes);
        st.dir = None; // the sockets live there
        (HANDOVER, v)
    }
}

impl Remote {
    /// Before work on `nodes`: those that refuse the key login get a password login (asked
    /// once on the terminal). Nothing happens without a terminal (scripts, agents).
    pub fn log_in(&self, nodes: &[NodeView]) {
        if cfg!(windows) || !can_ask() {
            return;
        }
        let todo: Vec<&NodeView> = {
            let mut st = self.logins.0.lock().unwrap();
            st.load();
            let st = &mut *st;
            nodes
                .iter()
                .filter(|n| !n.is_self && n.online && !st.sockets.contains_key(&n.name))
                .filter(|n| st.probed.insert(n.name.clone()))
                .collect()
        };
        let refused: Vec<&NodeView> = std::thread::scope(|s| {
            let probes: Vec<_> = todo
                .iter()
                .map(|n| {
                    s.spawn(move || {
                        let out = self.command(n, "true").stdin(Stdio::null()).output();
                        out.is_ok_and(|o| o.status.code() == Some(255) && refused(&String::from_utf8_lossy(&o.stderr)))
                    })
                })
                .collect();
            todo.iter()
                .zip(probes)
                .filter_map(|(n, p)| p.join().unwrap_or(false).then_some(*n))
                .collect()
        });
        // The password asked for the first is tried on all of them: they are all named.
        let all: Vec<String> = refused.iter().map(|n| self.destination(n)).collect();
        for n in refused {
            self.password_login(n, &all);
        }
    }

    /// After `r` from `node`: was the key login refused, and is there a password login now
    /// (then the command can run again - it never started)?
    pub fn recover(&self, node: &NodeView, r: &RunResult) -> bool {
        r.exit_code == Some(255)
            && refused(&r.stderr)
            && !node.is_self
            && !cfg!(windows)
            && can_ask()
            && self.password_login(node, &[self.destination(node)])
    }

    /// One password login to `node`: with the password asked for an earlier node, else asked
    /// now; if that one doesn't work here, ssh asks for this node's own.
    /// `all`: the logins this password is for, named in the prompt.
    fn password_login(&self, node: &NodeView, all: &[String]) -> bool {
        let mut st = self.logins.0.lock().unwrap();
        st.load();
        if st.sockets.contains_key(&node.name) {
            return true; // another thread did it meanwhile
        }
        let dest = self.destination(node);
        if !st.asked {
            st.asked = true;
            let which = if all.len() > 1 {
                "used for all of them"
            } else {
                "used for further nodes too"
            };
            let prompt = format!(
                "No SSH key login to {}.\nPassword ({which}; Enter skips): ",
                all.join(", ")
            );
            match read_password(&prompt) {
                Ok(Some(p)) if !p.is_empty() => st.password = Some(p),
                Ok(None) => std::process::exit(130), // Ctrl+C
                _ => {}
            }
        }
        let Some(password) = st.password.clone() else {
            return false;
        };
        let made = match master(self, node, &mut st, Some(&password)) {
            Ok(p) => Ok(p),
            Err(_) => {
                eprintln!("The password doesn't work for {dest} - its own password:");
                master(self, node, &mut st, None)
            }
        };
        match made {
            Ok(p) => {
                st.sockets.insert(node.name.clone(), p);
                true
            }
            Err(e) => {
                eprintln!("{e:#}");
                false
            }
        }
    }
}

/// ssh's words for a refused login that a password could get through
/// (`user@host: Permission denied (publickey,password).`).
fn refused(stderr: &str) -> bool {
    stderr.lines().any(|l| {
        l.split_once("Permission denied (")
            .is_some_and(|(_, m)| m.contains("password") || m.contains("keyboard-interactive"))
    })
}

/// A terminal to ask on.
fn can_ask() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

fn alive(path: &std::path::Path) -> bool {
    Command::new("ssh")
        .arg("-S")
        .arg(path)
        .args(["-O", "check", "meshvpn"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A background SSH connection to `node` that later commands share. With `password`, ssh
/// gets it from us (askpass, one try); without, ssh asks on the terminal.
fn master(remote: &Remote, node: &NodeView, st: &mut State, password: Option<&str>) -> Result<PathBuf> {
    let dir = st.dir()?;
    let path = dir.join(format!("{:08x}", rand::random::<u32>()));
    let mut c = remote.ssh();
    c.args(["-M", "-f", "-N", "-o", "ControlPersist=10m"])
        .arg("-S")
        .arg(&path);
    let secret = dir.join("p");
    if let Some(p) = password {
        write_private(&secret, p)?;
        let exe = crate::update::current_exe().unwrap_or_else(|_| "meshvpn".into());
        c.args(["-o", "BatchMode=no", "-o", "NumberOfPasswordPrompts=1"])
            .args(["-o", "PreferredAuthentications=keyboard-interactive,password"])
            .env("SSH_ASKPASS", exe)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(ASKPASS, &secret)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if std::env::var_os("DISPLAY").is_none() {
            c.env("DISPLAY", ":0"); // older OpenSSH uses askpass only with a display
        }
    } else {
        c.args(["-o", "PreferredAuthentications=keyboard-interactive,password"]);
    }
    let ok = c.arg(remote.destination(node)).status().is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(&secret);
    if ok && path.exists() {
        Ok(path)
    } else {
        anyhow::bail!("could not log in to {}", remote.destination(node))
    }
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(text.as_bytes())
}

/// `meshvpn` started by ssh as its askpass program: print the password for a password prompt
/// (and nothing for anything else, such as a key's passphrase). True: this was such a start.
pub fn askpass() -> bool {
    let Some(file) = std::env::var_os(ASKPASS) else {
        return false;
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A ProxyCommand (`meshvpn nc`) inherits the variable too: that one is no prompt.
    let [prompt] = args.as_slice() else {
        return false;
    };
    if !prompt.to_lowercase().contains("password") {
        std::process::exit(1);
    }
    match std::fs::read_to_string(file) {
        Ok(p) => {
            println!("{p}");
            std::process::exit(0)
        }
        Err(_) => std::process::exit(1),
    }
}

/// Reads a line from the terminal without showing it. None: Ctrl+C.
#[cfg(unix)]
fn read_password(prompt: &str) -> std::io::Result<Option<String>> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let fd = tty.as_raw_fd();
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let old = t;
    // No echo; Ctrl+C ends the line (so the terminal is never left without echo).
    t.c_lflag &= !(libc::ECHO | libc::ISIG);
    t.c_lflag |= libc::ECHONL | libc::ICANON;
    t.c_cc[libc::VEOL] = 3;
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
    (&tty).write_all(prompt.as_bytes())?;
    // Line by line (canonical mode): a read ends at Enter or Ctrl+C.
    let mut line = Vec::new();
    let r = loop {
        let mut buf = [0u8; 256];
        match (&tty).read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(k) => {
                line.extend_from_slice(&buf[..k]);
                if matches!(line.last(), Some(b'\n' | 3)) {
                    break Ok(());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
    let text = String::from_utf8_lossy(&line).into_owned();
    line.fill(0);
    r?;
    if text.ends_with('\u{3}') {
        let _ = (&tty).write_all(b"\n");
        return Ok(None);
    }
    Ok(Some(text.trim_end_matches(['\r', '\n']).to_string()))
}

#[cfg(not(unix))]
fn read_password(_prompt: &str) -> std::io::Result<Option<String>> {
    Ok(Some(String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_logins() {
        assert!(refused("cw@gpu1.mesh: Permission denied (publickey,password)."));
        assert!(refused(
            "Warning: x\nroot@a.mesh: Permission denied (keyboard-interactive).\n"
        ));
        assert!(
            !refused("root@a.mesh: Permission denied (publickey)."),
            "no password there"
        );
        assert!(!refused("ls: cannot open directory '/root': Permission denied"));
        assert!(!refused("ssh: connect to host a.mesh port 22: Connection refused"));
    }
}
