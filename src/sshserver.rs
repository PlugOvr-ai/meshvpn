//! The built-in SSH server: `ssh user@node.mesh` works on machines without an sshd (typically
//! containers). Only reachable through the mesh; logins follow the same rules as the sshd
//! integration (`meshvpn ssh allow`), with the keys the nodes publish, each only from its own
//! node. Shells with a terminal, commands, sftp/scp and `-L` port forwarding.
//!
//! As root it logs users in as themselves (setgroups/setgid/setuid in the child); a rootless
//! meshvpn can only log in its own user.

use russh::keys::{PrivateKey, ssh_key};
use russh::{MethodKind, MethodSet, SshId};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::keys::Identity;

// Sessions: Unix only (pseudo-terminals, logging users in as themselves).
#[cfg(unix)]
mod server;
#[cfg(unix)]
pub use server::*;

/// Windows: no built-in SSH server (yet) - other nodes log in through the mesh where an sshd runs.
#[cfg(windows)]
pub async fn serve<S>(
    _node: Arc<crate::node::Node>,
    _stream: S,
    _peer: std::net::SocketAddr,
    _local: std::net::SocketAddr,
) {
}

#[cfg(windows)]
pub async fn listen(_node: Arc<crate::node::Node>, _listener: tokio::net::TcpListener) {}

#[cfg(windows)]
pub fn sftp_server() -> anyhow::Result<()> {
    anyhow::bail!("the built-in SSH server isn't available on Windows")
}

/// The SSH host key, derived from the node identity: stable across restarts and the same
/// key every other node already knows (they get it with the node's record).
pub fn host_key(ident: &Identity) -> PrivateKey {
    let seed = blake3::derive_key("meshvpn ssh host key v1", &ident.signing.to_bytes());
    let pair = ssh_key::private::Ed25519Keypair::from_seed(&seed);
    PrivateKey::from(pair)
}

/// `ssh-ed25519 AAAA...` of the host key.
pub fn host_key_line(ident: &Identity) -> String {
    host_key(ident).public_key().to_openssh().unwrap_or_default()
}

pub fn config(ident: &Identity) -> Arc<russh::server::Config> {
    Arc::new(russh::server::Config {
        server_id: SshId::Standard(format!("SSH-2.0-meshvpn_{}", env!("CARGO_PKG_VERSION")).into()),
        methods: MethodSet::from(&[MethodKind::PublicKey][..]),
        auth_rejection_time: Duration::from_millis(300),
        auth_rejection_time_initial: Some(Duration::ZERO),
        keys: vec![host_key(ident)],
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        nodelay: true,
        ..Default::default()
    })
}

/// Paths where a system sshd would live: if one is installed, kernel mode leaves port 22 to it.
pub fn sshd_installed() -> bool {
    ["/usr/sbin/sshd", "/usr/bin/sshd", "/usr/local/sbin/sshd", "/sbin/sshd"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// The host key a running sshd presents (published so other nodes can verify it).
pub fn sshd_host_key() -> Option<String> {
    let text = std::fs::read_to_string("/etc/ssh/ssh_host_ed25519_key.pub").ok()?;
    let mut parts = text.split_whitespace();
    Some(format!("{} {}", parts.next()?, parts.next()?))
}

/// The host key that the SSH server on this machine's port `port` presents: the one ssh clients
/// will see, whatever the server is (OpenSSH with only some keys or algorithms enabled, a
/// hardened or FIPS setup, dropbear, a container). Asked like `ssh-keyscan` does; else
/// `ssh-keyscan` itself; else the first HostKey of sshd's own configuration (`sshd -T`).
/// `None` if none of them knows.
pub async fn probe_host_key(port: u16) -> Option<String> {
    if let Some(k) = probe_russh(port).await {
        return Some(k);
    }
    tracing::debug!("ssh: no host key from the server on port {port} by asking it; trying ssh-keyscan and sshd -T");
    let keyscan = tokio::task::spawn_blocking(move || keyscan(port)).await.ok().flatten();
    if keyscan.is_some() {
        return keyscan;
    }
    tokio::task::spawn_blocking(sshd_config_host_key).await.ok().flatten()
}

/// `<type> <base64>` from a known_hosts or .pub line (any fields before the type are skipped).
fn key_of_line(line: &str) -> Option<String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    words
        .windows(2)
        .map(|w| format!("{} {}", w[0], w[1]))
        .find(|k| crate::proto::valid_host_key(k))
}

/// The key the server sends during the key exchange; every algorithm russh has is offered, so
/// servers that allow only some (ECDH over NIST curves, older DH groups, CTR/CBC ciphers,
/// SHA-1 MACs) answer too.
async fn probe_russh(port: u16) -> Option<String> {
    use russh::{cipher, kex, mac};
    struct Grab(Arc<std::sync::Mutex<Option<String>>>);
    impl russh::client::Handler for Grab {
        type Error = russh::Error;
        async fn check_server_key(&mut self, key: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
            *self.0.lock().unwrap() = key.public_key().to_openssh().ok();
            // Only the key was wanted: no login.
            Ok(false)
        }
    }
    let mut kexes: Vec<kex::Name> = russh::Preferred::DEFAULT.kex.to_vec();
    let more = [
        kex::ECDH_SHA2_NISTP256,
        kex::ECDH_SHA2_NISTP384,
        kex::ECDH_SHA2_NISTP521,
        kex::DH_G14_SHA1,
        kex::DH_GEX_SHA1,
        kex::DH_G1_SHA1,
    ];
    // Before the extension markers (ext-info-c, strict kex), which stay last.
    let at = kexes
        .iter()
        .position(|k| *k == kex::EXTENSION_SUPPORT_AS_CLIENT)
        .unwrap_or(kexes.len());
    for (i, k) in more.into_iter().enumerate() {
        kexes.insert(at + i, k);
    }
    let preferred = russh::Preferred {
        kex: kexes.into(),
        cipher: vec![
            cipher::CHACHA20_POLY1305,
            cipher::AES_256_GCM,
            cipher::AES_128_GCM,
            cipher::AES_256_CTR,
            cipher::AES_192_CTR,
            cipher::AES_128_CTR,
            cipher::AES_256_CBC,
            cipher::AES_192_CBC,
            cipher::AES_128_CBC,
        ]
        .into(),
        mac: vec![
            mac::HMAC_SHA512_ETM,
            mac::HMAC_SHA256_ETM,
            mac::HMAC_SHA512,
            mac::HMAC_SHA256,
            mac::HMAC_SHA1_ETM,
            mac::HMAC_SHA1,
        ]
        .into(),
        ..russh::Preferred::DEFAULT
    };
    let cfg = Arc::new(russh::client::Config {
        preferred,
        ..Default::default()
    });
    let got = Arc::new(std::sync::Mutex::new(None));
    for addr in ["127.0.0.1", "::1"] {
        let grab = Grab(got.clone());
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            russh::client::connect(cfg.clone(), (addr, port), grab),
        )
        .await;
        let key = got.lock().unwrap().take();
        if let Some(k) = key.as_deref().and_then(key_of_line) {
            return Some(k);
        }
        if let Ok(Err(e)) = res {
            tracing::debug!("ssh: asking {addr}:{port} for its host key: {e:?}");
        }
    }
    None
}

/// `ssh-keyscan` (OpenSSH's client tools), if installed.
fn keyscan(port: u16) -> Option<String> {
    let out = std::process::Command::new("ssh-keyscan")
        .args(["-T", "5", "-p", &port.to_string(), "127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let keys: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(key_of_line)
        .collect();
    best_key(&keys)
}

/// The key an ssh client would settle on: ed25519 first, as OpenSSH does.
fn best_key(keys: &[String]) -> Option<String> {
    [
        "ssh-ed25519",
        "ecdsa-sha2-nistp256",
        "ecdsa-sha2-nistp384",
        "ecdsa-sha2-nistp521",
        "ssh-rsa",
    ]
    .iter()
    .find_map(|t| keys.iter().find(|k| k.starts_with(&format!("{t} "))))
    .cloned()
}

/// The keys sshd is configured with (`sshd -T`, needs root), the best of them.
fn sshd_config_host_key() -> Option<String> {
    let sshd = ["/usr/sbin/sshd", "/usr/bin/sshd", "/usr/local/sbin/sshd"]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())?;
    let out = std::process::Command::new(sshd)
        .arg("-T")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let keys: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("hostkey "))
        .filter_map(|path| std::fs::read_to_string(format!("{}.pub", path.trim())).ok())
        .filter_map(|pubkey| key_of_line(&pubkey))
        .collect();
    best_key(&keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_key_lines() {
        let ecdsa = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTY=";
        let ed = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC4Sg6NwhflP2G";
        // ssh-keyscan's output, a .pub file with a comment.
        assert_eq!(key_of_line(&format!("127.0.0.1 {ecdsa}")).as_deref(), Some(ecdsa));
        assert_eq!(key_of_line(&format!("{ed} root@box")).as_deref(), Some(ed));
        assert_eq!(key_of_line("# 127.0.0.1:22 SSH-2.0-OpenSSH_9.6"), None);
        assert_eq!(best_key(&[ecdsa.to_string(), ed.to_string()]).as_deref(), Some(ed));
        assert_eq!(best_key(&[ecdsa.to_string()]).as_deref(), Some(ecdsa));
    }
}
