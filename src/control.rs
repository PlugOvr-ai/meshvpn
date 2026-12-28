//! Local control socket used by `meshvpn status` / `meshvpn connect`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::node::{Node, Status};

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// For the installed extension (`crate::ext`); it decides what needs privileges.
    Ext {
        body: serde_json::Value,
    },
    /// For sshd's AuthorizedKeysCommand (runs as nobody).
    AuthorizedKeys {
        user: String,
    },
    SshList,
    /// `meshvpn net why`: test the direct path to a node; the answer is a `WhyReport` as JSON.
    NetWhy {
        node: String,
    },
    SshOverview,
    /// `meshvpn net env` (and so `launch`): direct paths to these nodes (ids in hex) before a
    /// job starts, in a network that links nodes on demand. Answers how many are direct.
    Connect {
        nodes: Vec<String>,
    },
    SshSetRules {
        rules: Vec<crate::config::SshAllow>,
        #[serde(default)]
        allow_all: Vec<String>,
    },
    SshAllow {
        who: String,
        users: Vec<String>,
    },
    SshDeny {
        who: String,
        users: Vec<String>,
    },
    AddPeer {
        addr: String,
    },
    Update {
        check_only: bool,
        force: bool,
    },
    Ban {
        who: String,
    },
    /// `meshvpn leave`: tell the network that this node leaves.
    Leave,
    /// `meshvpn invite`: a place where the new node and this one meet if neither can reach the
    /// other (hole punching). Answers the join hint for the invite, or an error if not possible.
    RegisterJoin {
        until: u64,
    },
    Rename {
        name: String,
    },
    /// `meshvpn exit offer [--stop]`.
    ExitOffer {
        on: bool,
    },
    /// `meshvpn exit use <node>` / `meshvpn exit off` (None).
    ExitUse {
        node: Option<String>,
    },
    /// `meshvpn lan add NAME ADDRESS`.
    LanAdd {
        name: String,
        lan: std::net::Ipv4Addr,
    },
    /// `meshvpn lan rm NAME`.
    LanRemove {
        name: String,
    },
    /// `meshvpn ssh default-user`: None clears it.
    LoginUser {
        user: Option<String>,
    },
    AdminStatus,
    /// GPU reservations on this node (allowed for every local user: they are advisory).
    GpuReserve {
        count: Option<u32>,
        indices: Option<Vec<u32>>,
        ttl_ms: u64,
        holder: String,
    },
    GpuRelease {
        id: String,
    },
    GpuRenew {
        id: String,
        ttl_ms: u64,
    },
    AdminEnable,
    /// `meshvpn volume ...` (`crate::volume`).
    VolumeCreate {
        name: String,
        nodes: Vec<String>,
        from: Option<String>,
        copies: u8,
    },
    VolumeList,
    VolumeDelete {
        name: String,
    },
    /// Local files into a volume (`dir` in it).
    VolumeUpload {
        name: String,
        dir: String,
        local: Vec<String>,
    },
    /// A file or directory of a volume into the local directory `dest`.
    VolumeDownload {
        name: String,
        path: String,
        dest: String,
    },
    VolumeRm {
        name: String,
        paths: Vec<String>,
    },
    /// Open network: accept a node as admin (its roster applies here).
    AdminTrust {
        who: String,
    },
    AdminChange {
        who: String,
        add: bool,
    },
    /// A signed invite ticket (managed networks; admins only).
    IssueTicket {
        uses: u32,
        valid_ms: u64,
        #[serde(default)]
        client: Option<crate::proto::ClientGrant>,
        /// The public half of the invite's one-time key (see `Ticket::key`).
        #[serde(default)]
        bind: Option<crate::keys::NodeId>,
    },
    /// A new admission from an invite's ticket (a client renewing).
    Readmit {
        ticket: crate::proto::SignedDoc,
        #[serde(default)]
        ticket_key: Option<String>,
    },
    Tags {
        add: Vec<String>,
        remove: Vec<String>,
    },
    Share {
        path: String,
        name: Option<String>,
    },
    Fetch {
        id: String,
        dest: String,
        /// Give the files to this user (the one behind sudo).
        owner: Option<u32>,
    },
    /// The fetches running on this node (JSON list).
    FetchProgress {
        #[serde(default)]
        id: Option<String>,
    },
    Unshare {
        id: String,
    },
    /// Ask these nodes (hex ids) to measure towards each other now.
    Measure {
        nodes: Vec<String>,
        bytes: u64,
    },
    /// Forget an offline node by name or id; `None` = all offline nodes.
    Forget {
        who: Option<String>,
    },
    /// Forget the nodes offline for longer than this (a request of its own: an older daemon
    /// refuses it instead of forgetting every offline node).
    ForgetOfflineSince {
        ms: u64,
        /// Only nodes with this tag.
        #[serde(default)]
        tag: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Status(Box<Status>),
    SshOverview(Box<crate::node::SshOverview>),
    Ok,
    Message { text: String },
    Error { message: String },
}

/// The config directory is root-only (it holds the keys), so the default instance puts its
/// socket in /run where everyone can ask for the status. Everything else needs root; that is
/// checked per request with the caller's credentials.
/// Windows: a named pipe instead, `\\.\pipe\meshvpn` for the system install.
const RUN_DIR: &str = if cfg!(target_os = "linux") { "/run" } else { "/var/run" };

/// The name of a further network of the system install (`/etc/meshvpn/networks/<name>`).
fn system_network(dir: &Path) -> Option<String> {
    (dir.parent()? == Path::new("/etc/meshvpn").join("networks"))
        .then(|| crate::networks::name(dir))
        .flatten()
}

/// Further networks of the system install that run, by their sockets: what a user without root
/// can see of them.
pub fn running_system_networks() -> Vec<String> {
    #[cfg(unix)]
    {
        let mut out: Vec<String> = std::fs::read_dir(RUN_DIR)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let f = e.file_name().into_string().ok()?;
                let name = f.strip_prefix("meshvpn-")?.strip_suffix(".sock")?.to_string();
                let dir = crate::networks::dir_of(Path::new("/etc/meshvpn"), &name);
                (crate::networks::check_name(&name).is_ok() && is_running(&dir)).then_some(name)
            })
            .collect();
        out.sort();
        out
    }
    #[cfg(windows)]
    vec![]
}

/// Where a further network of the system install had its socket before 0.34.8 (its daemon
/// may still be an older one).
#[cfg(unix)]
fn old_socket_path(dir: &Path) -> Option<PathBuf> {
    system_network(dir).map(|_| dir.join("meshvpn.sock"))
}

pub fn socket_path(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        if dir == Path::new(crate::config::SYSTEM_DIR) {
            return PathBuf::from(r"\\.\pipe\meshvpn");
        }
        let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let hash = blake3::hash(abs.as_os_str().as_encoded_bytes()).to_hex();
        return PathBuf::from(format!(r"\\.\pipe\meshvpn-{}", &hash[..16]));
    }
    if dir == Path::new("/etc/meshvpn") {
        PathBuf::from(RUN_DIR).join("meshvpn.sock")
    } else if let Some(name) = system_network(dir) {
        // Next to the first one's: the directory is root's only, and users run commands too.
        PathBuf::from(RUN_DIR).join(format!("meshvpn-{name}.sock"))
    } else {
        let path = dir.join("meshvpn.sock");
        // Unix socket paths are limited to ~108 bytes; a deep directory gets one in /tmp.
        if path.as_os_str().len() < 100 {
            return path;
        }
        let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let hash = blake3::hash(abs.as_os_str().as_encoded_bytes()).to_hex();
        std::env::temp_dir().join(format!("meshvpn-{}.sock", &hash[..16]))
    }
}

pub async fn serve(node: Arc<Node>, path: PathBuf) {
    #[cfg(unix)]
    serve_unix(node, path).await;
    #[cfg(windows)]
    serve_pipe(node, path).await;
}

#[cfg(unix)]
async fn serve_unix(node: Arc<Node>, path: PathBuf) {
    std::fs::remove_file(&path).ok();
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            warn!("control socket {}: {e}", path.display());
            return;
        }
    };
    crate::sys::set_mode(&path, 0o666).ok();
    let me = unsafe { libc::geteuid() };
    // Any local user may connect: each only so often at a time.
    let open: Arc<std::sync::Mutex<HashMap<u32, usize>>> = Arc::default();
    loop {
        // An error here is mostly "too many open files": that passes, and ending the loop
        // would leave the daemon deaf to `meshvpn` until it is restarted.
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            continue;
        };
        let cred = stream.peer_cred().ok();
        let uid = cred.map_or(u32::MAX, |c| c.uid());
        let slot = if uid == 0 || uid == me {
            None
        } else {
            let mut o = open.lock().unwrap();
            let n = o.entry(uid).or_default();
            if *n >= MAX_PER_USER {
                let _ = stream.try_write(b"{\"error\":{\"message\":\"too many meshvpn commands of yours at once\"}}\n");
                continue;
            }
            *n += 1;
            Some(Slot(open.clone(), uid))
        };
        let caller = crate::ext::Caller {
            privileged: cred.is_some_and(|c| c.uid() == 0 || c.uid() == me),
            user: cred.and_then(|c| crate::sys::user_name_of(c.uid())),
        };
        let node = node.clone();
        tokio::spawn(async move {
            handle(node, stream, caller).await;
            drop(slot);
        });
    }
}

/// Connections of one user (not root's, not our own) at a time.
#[cfg(unix)]
const MAX_PER_USER: usize = 64;

/// One of a user's connections, until dropped.
#[cfg(unix)]
struct Slot(Arc<std::sync::Mutex<HashMap<u32, usize>>>, u32);

#[cfg(unix)]
impl Drop for Slot {
    fn drop(&mut self) {
        let mut o = self.0.lock().unwrap();
        if let Some(n) = o.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                o.remove(&self.1);
            }
        }
    }
}

/// Read and write on the pipe: FILE_GENERIC_READ | FILE_GENERIC_WRITE without
/// FILE_CREATE_PIPE_INSTANCE.
#[cfg(windows)]
const PIPE_ACCESS: u32 = 0x12019b;

/// Windows: every local user may connect (like the Unix socket's 0666); administrators
/// (elevated processes) may change things.
#[cfg(windows)]
async fn serve_pipe(node: Arc<Node>, path: PathBuf) {
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

    let name = path.to_string_lossy().into_owned();
    // SYSTEM and administrators: everything; authenticated users: read and write, but not make
    // further instances of the pipe (which "generic write" includes: they'd get requests meant
    // for us).
    let sddl: Vec<u16> = format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;{PIPE_ACCESS:#x};;;AU)\0")
        .encode_utf16()
        .collect();
    // Lives as long as the daemon (never freed); kept as a number so the future stays Send.
    let sd = {
        let mut sd = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut())
        };
        if ok == 0 {
            warn!("control pipe {name}: {}", std::io::Error::last_os_error());
            return;
        }
        sd as usize
    };
    let create = |first: bool| {
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd as *mut _,
            bInheritHandle: 0,
        };
        // The first instance must be ours: nobody else may squat the name.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(&name, &mut sa as *mut _ as *mut _)
        }
    };
    let mut first = true;
    let mut warned = false;
    loop {
        let server = match create(first) {
            Ok(s) => s,
            Err(e) => {
                // Someone else has the name (then until they are gone), or a shortage that passes.
                if !std::mem::replace(&mut warned, true) {
                    warn!("control pipe {name}: {e} - trying again");
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        first = false;
        warned = false;
        if server.connect().await.is_err() {
            continue;
        }
        let mut pid = 0u32;
        let privileged = unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as _, &mut pid) } != 0
            && crate::sys::pid_elevated(pid);
        // Windows: who is behind the pipe isn't looked up (yet); elevated callers act as admins.
        let caller = crate::ext::Caller { privileged, user: None };
        tokio::spawn(handle(node.clone(), server, caller));
    }
}

/// One request and its answer.
async fn handle<S: AsyncRead + AsyncWrite + Unpin + Send>(node: Arc<Node>, stream: S, caller: crate::ext::Caller) {
    let privileged = caller.privileged;
    let (r, mut w) = tokio::io::split(stream);
    let mut line = String::new();
    // Any local user may connect: one request line, at most 1 MB.
    // Soon: a connection that says nothing isn't kept.
    let mut r = BufReader::new(r.take(1 << 20));
    let read = r.read_line(&mut line);
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(10), read).await,
        Ok(Ok(_))
    ) {
        return;
    }
    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Status) => {
            let mut st = node.status();
            if let Some(e) = crate::ext::get() {
                let n = node.clone();
                st.extension = tokio::task::spawn_blocking(move || e.status(&crate::ext::Ctx { node: n }))
                    .await
                    .ok()
                    .flatten();
            }
            Response::Status(Box::new(st))
        }
        Ok(Request::Ext { body }) => match crate::ext::get() {
            Some(e) => {
                let n = node.clone();
                let r =
                    tokio::task::spawn_blocking(move || e.control(&crate::ext::Ctx { node: n }, body, &caller)).await;
                match r {
                    Ok(Ok(v)) => Response::Message { text: v.to_string() },
                    Ok(Err(e)) => Response::Error {
                        message: format!("{e:#}"),
                    },
                    Err(e) => Response::Error { message: e.to_string() },
                }
            }
            None => Response::Error {
                message: "this meshvpn has no extension for that".into(),
            },
        },
        Ok(Request::AuthorizedKeys { user }) => Response::Message {
            text: node.authorized_keys(&user),
        },
        Ok(Request::SshList) => Response::Message { text: node.ssh_list() },
        Ok(Request::NetWhy { node: who }) => match node.why(&who).await {
            Ok(report) => Response::Message {
                text: serde_json::to_string(&report).unwrap_or_default(),
            },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::GpuReserve {
            count,
            indices,
            ttl_ms,
            holder,
        }) => lease_reply(node.gpu_reserve(count, indices, ttl_ms, holder, caller.user.clone())),
        Ok(Request::GpuRelease { id }) => lease_reply(node.gpu_release(&id, &caller)),
        Ok(Request::GpuRenew { id, ttl_ms }) => lease_reply(node.gpu_renew(&id, ttl_ms, &caller)),
        Ok(Request::AdminStatus) => Response::Message {
            text: node.admin_status().to_string(),
        },
        Ok(Request::SshOverview) => Response::SshOverview(Box::new(node.ssh_overview())),
        // Test data only for the node's owner (it loads the paths to the nodes measured).
        Ok(Request::Measure { bytes, .. }) if bytes > 0 && !privileged => Response::Error {
            message: "measuring with test data needs root (sudo) or the node's owner".into(),
        },
        Ok(Request::Measure { nodes, bytes }) => {
            let ids = nodes
                .iter()
                .filter_map(|n| crate::keys::Key32::from_hex(n).ok())
                .collect();
            match node.start_measure(ids, bytes) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        // Allowed for everyone: it only opens paths that traffic would open anyway.
        Ok(Request::Connect { nodes }) => {
            let ids: Vec<_> = nodes
                .iter()
                .filter_map(|n| crate::keys::Key32::from_hex(n).ok())
                .collect();
            let direct = node.open_paths(&ids, std::time::Duration::from_secs(5)).await;
            Response::Message {
                text: direct.to_string(),
            }
        }
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeList) => Response::Message {
            text: node.volumes.status(&node).to_string(),
        },
        #[cfg(not(target_os = "linux"))]
        Ok(
            Request::VolumeList
            | Request::VolumeCreate { .. }
            | Request::VolumeDelete { .. }
            | Request::VolumeUpload { .. }
            | Request::VolumeDownload { .. }
            | Request::VolumeRm { .. },
        ) => Response::Error {
            message: "volumes are for Linux nodes".into(),
        },
        // Every user: with its own rights (see `volume_caller`).
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeUpload { name, dir, local }) => match volume_caller(&caller) {
            Ok((user, creds)) => json_reply(
                node.volumes
                    .upload(
                        &node,
                        &name,
                        &dir,
                        local.into_iter().map(PathBuf::from).collect(),
                        user,
                        creds,
                    )
                    .await,
            ),
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeDownload { name, path, dest }) => match volume_caller(&caller) {
            Ok((user, creds)) => json_reply(
                node.volumes
                    .download(&node, &name, &path, PathBuf::from(dest), user, creds)
                    .await,
            ),
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeRm { name, paths }) => match volume_caller(&caller) {
            Ok((user, _)) => json_reply(
                node.volumes
                    .remove(&node, &name, paths, user)
                    .await
                    .map(|v| serde_json::json!({ "version": v })),
            ),
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(_) if !privileged => Response::Error {
            message: "permission denied - try again with sudo".into(),
        },
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeCreate {
            name,
            nodes,
            from,
            copies,
        }) => json_reply(node.volume_create(name, nodes, from, copies)),
        #[cfg(target_os = "linux")]
        Ok(Request::VolumeDelete { name }) => match node.volume_delete(&name) {
            Ok(()) => Response::Ok,
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::AddPeer { addr }) => match node.add_peer(addr) {
            Ok(()) => {
                node.dial_now();
                Response::Ok
            }
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::ForgetOfflineSince { ms, tag }) => {
            match node.forget_offline_since(std::time::Duration::from_millis(ms), tag.as_deref()) {
                Ok(text) => Response::Message { text },
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        Ok(Request::Forget { who }) => match node.forget(who.as_deref()) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::SshAllow { who, users }) => match node.ssh_allow(&who, users) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::SshDeny { who, users }) => match node.ssh_deny(&who, users) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::SshSetRules { rules, allow_all }) => match node.ssh_set_rules(rules, allow_all) {
            Ok(()) => Response::Ok,
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Tags { add, remove }) => match node.set_tags(add, remove) {
            Ok(tags) => Response::Message { text: tags.join(",") },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Share { path, name }) => {
            let n = node.clone();
            let res = tokio::task::spawn_blocking(move || crate::share::share(&n.shares, Path::new(&path), name))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);
            match res {
                Ok(s) => {
                    node.objects_changed();
                    Response::Message {
                        text: serde_json::json!({
                            "id": s.id, "name": s.manifest.name, "size": s.manifest.total,
                            "files": s.manifest.files.len(),
                        })
                        .to_string(),
                    }
                }
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        Ok(Request::Fetch { id, dest, owner }) => {
            let holders = node.holders(&id);
            match crate::share::fetch(node.clone(), &id, Path::new(&dest), owner, holders).await {
                Ok(r) => Response::Message {
                    text: serde_json::to_string(&r).unwrap(),
                },
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        Ok(Request::FetchProgress { id }) => Response::Message {
            text: node.shares.progress(id.as_deref()).to_string(),
        },
        Ok(Request::Unshare { id }) => {
            if node.shares.remove(&id) {
                node.objects_changed();
                Response::Ok
            } else {
                Response::Error {
                    message: format!("object {id} not found here"),
                }
            }
        }
        Ok(Request::AdminEnable) => match node.admin_enable() {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::AdminTrust { who }) => match node.admin_trust(&who) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::AdminChange { who, add }) => match node.admin_change(&who, add) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Readmit { ticket, ticket_key }) => match node.readmit(ticket, ticket_key) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::IssueTicket {
            uses,
            valid_ms,
            client,
            bind,
        }) => match node.issue_ticket(uses, valid_ms, client, bind) {
            Ok((ticket, admins)) => Response::Message {
                text: serde_json::json!({ "ticket": ticket, "admins": admins }).to_string(),
            },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::ExitOffer { on }) => match node.set_exit_offer(on) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::LanAdd { name, lan }) => match node.lan_add(&name, lan) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::LanRemove { name }) => match node.lan_remove(&name) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::ExitUse { node: via }) => match node.set_exit_via(via) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::LoginUser { user }) => match node.set_login_user(user) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Rename { name }) => match node.rename(&name) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::RegisterJoin { until }) => match node.register_join(until) {
            Ok(hint) => Response::Message {
                text: serde_json::to_string(&hint).unwrap_or_default(),
            },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Leave) => match node.leave() {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Ban { who }) => match node.ban(&who) {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Ok(Request::Update { check_only, force }) => match node.update_now(check_only, force).await {
            Ok(text) => Response::Message { text },
            Err(e) => Response::Error {
                message: format!("{e:#}"),
            },
        },
        Err(e) => Response::Error { message: e.to_string() },
    };
    let mut out = serde_json::to_vec(&resp).unwrap();
    out.push(b'\n');
    let _ = w.write_all(&out).await;
}

/// Who copies into or out of a volume: the calling user, with its own file rights (the daemon
/// runs as root, the files are the user's). A rootless install works for its owner only.
#[cfg(target_os = "linux")]
fn volume_caller(caller: &crate::ext::Caller) -> anyhow::Result<(Option<String>, Option<crate::volume::Creds>)> {
    if crate::config::rootless() {
        if !caller.privileged {
            anyhow::bail!("this meshvpn runs for its owner only (a rootless install)");
        }
        return Ok((caller.user.clone(), None));
    }
    let user = caller
        .user
        .clone()
        .ok_or_else(|| anyhow::anyhow!("who is asking is unknown"))?;
    let creds = crate::volume::creds_of(&user).ok_or_else(|| anyhow::anyhow!("no account {user}"))?;
    Ok((Some(user), (creds.uid != 0).then_some(creds)))
}

#[cfg(target_os = "linux")]
fn json_reply(r: anyhow::Result<serde_json::Value>) -> Response {
    match r {
        Ok(v) => Response::Message { text: v.to_string() },
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

fn lease_reply(r: anyhow::Result<crate::proto::Lease>) -> Response {
    match r {
        Ok(l) => Response::Message {
            text: serde_json::to_string(&l).unwrap(),
        },
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

pub fn is_running(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        let path = socket_path(dir);
        (ours(&path, dir) && std::os::unix::net::UnixStream::connect(path).is_ok())
            || old_socket_path(dir).is_some_and(|p| std::os::unix::net::UnixStream::connect(p).is_ok())
    }
    #[cfg(windows)]
    {
        open_pipe(&socket_path(dir)).is_ok()
    }
}

/// A socket in the shared temporary directory (a deep `dir`, see `socket_path`) may be anyone's:
/// only root's, our own, or the owner's of `dir` counts.
#[cfg(unix)]
fn ours(path: &Path, dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !path.starts_with(std::env::temp_dir()) || path.starts_with(dir) {
        return true;
    }
    let Ok(m) = std::fs::symlink_metadata(path) else {
        return true; // not there: connecting says so
    };
    let uid = m.uid();
    uid == 0 || uid == unsafe { libc::geteuid() } || std::fs::metadata(dir).is_ok_and(|d| d.uid() == uid)
}

#[cfg(unix)]
async fn connect(path: &Path, dir: &Path) -> std::io::Result<UnixStream> {
    if !ours(path, dir) {
        return Err(std::io::Error::other(format!(
            "{} belongs to another user, not to meshvpn",
            path.display()
        )));
    }
    UnixStream::connect(path).await
}

/// Opens the pipe with the rights every user has on it.
#[cfg(windows)]
fn open_pipe(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION};
    std::fs::OpenOptions::new()
        .access_mode(PIPE_ACCESS)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        // Whoever answers can't act as us.
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)
}

/// The pipe; all instances busy for a moment means wait and retry.
#[cfg(windows)]
async fn connect(path: &Path, dir: &Path) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    const ERROR_PIPE_BUSY: i32 = 231;
    for _ in 0..50 {
        match open_pipe(path) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            Err(e) => return Err(e),
            Ok(f) => {
                // The system's daemon runs as SYSTEM or an administrator: no other user's
                // program may pose as it while it is stopped.
                if dir.starts_with(crate::config::SYSTEM_DIR) && !crate::sys::pipe_of_admins(f.as_raw_handle()) {
                    return Err(std::io::Error::other(
                        "the control pipe belongs to another user, not to meshvpn",
                    ));
                }
                // SAFETY: a pipe opened for overlapped I/O, handed over.
                return unsafe {
                    tokio::net::windows::named_pipe::NamedPipeClient::from_raw_handle(f.into_raw_handle())
                };
            }
        }
    }
    Err(std::io::Error::other("meshvpn's control pipe is busy"))
}

pub async fn request(dir: &Path, req: &Request) -> Result<Response> {
    let path = socket_path(dir);
    let stream = connect(&path, dir).await;
    #[cfg(unix)]
    let stream = match (stream, old_socket_path(dir)) {
        (Err(e), Some(old)) => connect(&old, dir).await.map_err(|_| e),
        (s, _) => s,
    };
    let stream = stream.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            anyhow::anyhow!(
                "meshvpn is not running - start it with `{}` (or `{}`)",
                crate::config::hint("sudo meshvpn up"),
                crate::config::hint("sudo meshvpn install")
            )
        }
        std::io::ErrorKind::PermissionDenied => anyhow::anyhow!("permission denied - try again with sudo"),
        _ => anyhow::Error::from(e),
    })?;
    let (r, mut w) = tokio::io::split(stream);
    let mut msg = serde_json::to_vec(req)?;
    msg.push(b'\n');
    w.write_all(&msg).await?;
    let mut line = String::new();
    BufReader::new(r).read_line(&mut line).await?;
    let resp: Response = serde_json::from_str(&line).context("bad response from daemon")?;
    if let Response::Error { message } = &resp {
        bail!("{message}");
    }
    Ok(resp)
}
