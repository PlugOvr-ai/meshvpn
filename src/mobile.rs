//! meshvpn inside an app - iOS's Packet Tunnel extension, later Android's VpnService - instead
//! of as its own process: the app hands over the system's IP packets (`packet_in`) and takes
//! the mesh's through a callback; mesh names are answered by a small DNS server inside the
//! tunnel (`node::APP_DNS`). No TUN device, no programs started, no files outside `dir`.
//!
//! The C functions for Swift are in `mobile/` (a static library around these).

use anyhow::{Context, Result, anyhow, bail};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

use crate::config::{Config, Invite};
pub use crate::node::AppSink;
use crate::node::{Embedded, Node};

struct Running {
    node: Arc<Node>,
    stop: Arc<Notify>,
    thread: Option<std::thread::JoinHandle<()>>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Joins the network of `invite` as `name`: a node of its own in `dir` (the app's folder),
/// set up for a phone - it only connects out, starts no servers, changes nothing outside
/// `dir`. Returns the network's name.
pub fn join(dir: &Path, invite: &str, name: &str) -> Result<String> {
    let inv = Invite::decode(invite.trim())?;
    if let Some(ticket) = &inv.ticket {
        let t = ticket
            .open::<crate::proto::Ticket>(|t| t.issuer)
            .context("the invite is damaged")?;
        if crate::gpu::now_ms() > t.expires {
            bail!("this invite has expired - ask for a new one");
        }
    }
    let key = crate::keys::unb64_32(&inv.key)?;
    std::fs::create_dir_all(dir)?;
    let mut cfg = Config::new(crate::config::sanitize_name(name), inv.network, key);
    cfg.network_id = inv.id;
    cfg.key_version = inv.v;
    cfg.trusted_admins = inv.admins;
    cfg.ticket = inv.ticket;
    cfg.ticket_key = inv.ticket_key;
    cfg.join = inv.join;
    cfg.bootstrap = inv.bootstrap;
    phone_settings(&mut cfg);
    let _ = std::fs::remove_file(crate::config::SavedState::path(dir));
    cfg.save(dir)?;
    Ok(cfg.network)
}

/// What a phone does differently: connects out only (it is behind its carrier's NAT anyway),
/// no SSH server, no keys or hosts files, no router ports.
fn phone_settings(cfg: &mut Config) {
    cfg.listen = None;
    cfg.manage_hosts = false;
    cfg.port_mapping = false;
    cfg.publish_ssh_keys = false;
    cfg.ssh_server = crate::config::SshServer::Never;
    cfg.tags = vec!["phone".into()];
}

/// Is `dir` set up (`join`)?
pub fn joined(dir: &Path) -> bool {
    Config::path(dir).exists()
}

/// Starts the node of `dir` on a thread of its own; `sink` gets the IP packets for the system.
/// Returns once it runs (or failed to start).
pub fn start(dir: &Path, sink: AppSink) -> Result<()> {
    let mut running = RUNNING.lock().unwrap();
    if running.is_some() {
        bail!("already running");
    }
    let dir: PathBuf = dir.to_path_buf();
    init_logging(&dir);
    let mut cfg = Config::load(&dir).context("not set up - join a network first")?;
    phone_settings(&mut cfg);
    crate::networks::set_current(&dir);
    let stop = Arc::new(Notify::new());
    let (tx, rx) = tokio::sync::oneshot::channel();
    *LAST_ERROR.lock().unwrap() = None;
    let e = Embedded {
        sink,
        stop: stop.clone(),
        started: tx,
    };
    let thread = std::thread::Builder::new().name("meshvpn".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                *LAST_ERROR.lock().unwrap() = Some(format!("{e}"));
                return;
            }
        };
        if let Err(e) = rt.block_on(crate::node::run_with(dir, cfg, Some(e))) {
            tracing::error!("meshvpn ended: {e:#}");
            *LAST_ERROR.lock().unwrap() = Some(format!("{e:#}"));
        }
    })?;
    match rx.blocking_recv() {
        Ok(node) => {
            *running = Some(Running {
                node,
                stop,
                thread: Some(thread),
            });
            Ok(())
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow!(
                "{}",
                LAST_ERROR
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "meshvpn didn't start".into())
            ))
        }
    }
}

/// Stops the node (its state is saved).
pub fn stop() {
    let r = RUNNING.lock().unwrap().take();
    if let Some(mut r) = r {
        r.stop.notify_one();
        if let Some(t) = r.thread.take() {
            let _ = t.join();
        }
    }
}

fn node() -> Option<Arc<Node>> {
    RUNNING.lock().unwrap().as_ref().map(|r| r.node.clone())
}

/// An IP packet from the system.
pub fn packet_in(pkt: &[u8]) {
    if let Some(n) = node() {
        n.packet_from_app(pkt);
    }
}

/// What the app tells the system about the tunnel: addresses, routes, MTU, DNS.
pub fn tunnel_settings() -> Result<String> {
    let n = node().ok_or_else(|| anyhow!("not running"))?;
    Ok(n.app_settings().to_string())
}

/// `meshvpn status --json`.
pub fn status_json() -> Result<String> {
    let n = node().ok_or_else(|| anyhow!("not running"))?;
    Ok(serde_json::to_string(&n.status())?)
}

/// Why the node isn't running, if it ended or didn't start.
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().unwrap().clone()
}

fn init_logging(dir: &Path) {
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("meshvpn.log"))
    else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init();
}

// ----------------------------------------------------------------------------- DNS

const DNS_TTL: u32 = 60;

/// The answer to DNS query `q` (a UDP payload): A records of mesh names (`resolve`), nothing
/// for other names (the system asks only for its match domains).
pub(crate) fn dns_reply(q: &[u8], resolve: impl Fn(&str) -> Option<Ipv4Addr>) -> Option<Vec<u8>> {
    if q.len() < 12 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) != 1 {
        return None;
    }
    // The question: labels up to the root, then type and class.
    let mut i = 12;
    let mut labels = vec![];
    loop {
        let len = usize::from(*q.get(i)?);
        if len == 0 {
            i += 1;
            break;
        }
        if len > 63 || labels.len() > 32 {
            return None;
        }
        labels.push(String::from_utf8_lossy(q.get(i + 1..i + 1 + len)?).to_lowercase());
        i += 1 + len;
    }
    let qtype = u16::from_be_bytes([*q.get(i)?, *q.get(i + 1)?]);
    let question = &q[12..i + 4];
    let name = labels.join(".");
    let (rcode, ip) = if name == "mesh" || name.ends_with(".mesh") {
        match resolve(&name) {
            Some(ip) => (0, (qtype == 1).then_some(ip)),
            None => (3, None), // NXDOMAIN
        }
    } else {
        (5, None) // REFUSED
    };
    let mut r = Vec::with_capacity(question.len() + 28);
    r.extend_from_slice(&q[..2]);
    // Response, authoritative, recursion desired as asked, available.
    r.push(0x84 | (q[2] & 0x01));
    r.push(0x80 | rcode);
    r.extend_from_slice(&[0, 1, 0, u8::from(ip.is_some()), 0, 0, 0, 0]);
    r.extend_from_slice(question);
    if let Some(ip) = ip {
        r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        r.extend_from_slice(&DNS_TTL.to_be_bytes());
        r.extend_from_slice(&[0, 4]);
        r.extend_from_slice(&ip.octets());
    }
    Some(r)
}

/// An IPv4/UDP packet (UDP checksum left out, as IPv4 allows).
pub(crate) fn udp_packet(src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, payload: &[u8]) -> Vec<u8> {
    let total = 28 + payload.len();
    let mut p = Vec::with_capacity(total);
    p.extend_from_slice(&[0x45, 0]);
    p.extend_from_slice(&(total as u16).to_be_bytes());
    p.extend_from_slice(&[0, 0, 0x40, 0, 64, 17, 0, 0]);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    let sum = checksum(&p[..20]);
    p[10..12].copy_from_slice(&sum.to_be_bytes());
    p.extend_from_slice(&sport.to_be_bytes());
    p.extend_from_slice(&dport.to_be_bytes());
    p.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(payload);
    p
}

pub(crate) fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = data
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.extend_from_slice(&[0, (qtype >> 8) as u8, qtype as u8, 0, 1]);
        q
    }

    #[test]
    fn dns_answers_mesh_names() {
        let ip = Ipv4Addr::new(100, 64, 1, 2);
        let resolve = |n: &str| (n == "nas.mesh").then_some(ip);
        let r = dns_reply(&query("NAS.mesh", 1), resolve).unwrap();
        assert_eq!(&r[..2], &[0x12, 0x34]);
        assert_eq!(r[3] & 0x0f, 0);
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
        assert_eq!(&r[r.len() - 4..], &ip.octets());
        // AAAA: the name exists, no record
        let r = dns_reply(&query("nas.mesh", 28), resolve).unwrap();
        assert_eq!((r[3] & 0x0f, r[7]), (0, 0));
        // unknown mesh name, other names
        assert_eq!(dns_reply(&query("gone.mesh", 1), resolve).unwrap()[3] & 0x0f, 3);
        assert_eq!(dns_reply(&query("example.com", 1), resolve).unwrap()[3] & 0x0f, 5);
        // answers are never answered
        let mut a = query("nas.mesh", 1);
        a[2] |= 0x80;
        assert!(dns_reply(&a, resolve).is_none());
    }

    #[test]
    fn udp_packets_are_valid() {
        let p = udp_packet(
            Ipv4Addr::new(100, 100, 100, 100),
            53,
            Ipv4Addr::new(100, 64, 0, 9),
            5353,
            b"hi",
        );
        assert_eq!(p.len(), 30);
        assert_eq!(checksum(&p[..20]), 0);
        assert_eq!(&p[28..], b"hi");
    }
}
