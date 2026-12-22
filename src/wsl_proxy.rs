//! In WSL: a SOCKS5 proxy on 127.0.0.1 through which Windows programs (a browser) reach the
//! mesh. WSL forwards Windows' localhost to its own (mirrored networking and the default NAT
//! mode alike), so the browser on Windows sets `socks5h://127.0.0.1:1055` and opens
//! `http://thor:9000`. The mesh routes and names live inside WSL only; Windows has neither.
//!
//! Only mesh addresses are reached through it: anything else is refused, so the proxy is no way
//! around a proxy or firewall the Windows side has to use for the internet.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::node::{Node, is_overlay};
use crate::userspace::{SOCKS_OK, socks_reply, socks_request};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn serve(node: Arc<Node>, listen: String) {
    let listener = match TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            warn!("WSL: cannot open the SOCKS proxy for Windows on {listen}: {e}");
            return;
        }
    };
    info!("WSL: Windows programs reach the mesh through socks5h://{listen} (e.g. a browser: http://NODE:PORT)");
    loop {
        let Ok((client, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let node = node.clone();
        tokio::spawn(async move {
            if let Err(e) = client_conn(client, &node).await {
                debug!("WSL proxy: {e:#}");
            }
        });
    }
}

async fn client_conn(mut c: TcpStream, node: &Node) -> Result<()> {
    let (host, port) = socks_request(&mut c).await?;
    let ips = targets(node, &host, port).await;
    if ips.is_empty() {
        debug!("WSL proxy: {host} is not in the mesh");
    }
    let mut out = None;
    for ip in ips {
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(SocketAddr::new(ip, port))).await;
        if let Ok(Ok(s)) = conn {
            out = Some(s);
            break;
        }
    }
    let Some(mut out) = out else {
        socks_reply(c, false).await;
        return Ok(());
    };
    c.write_all(&SOCKS_OK).await?;
    tokio::io::copy_bidirectional(&mut c, &mut out).await?;
    Ok(())
}

/// The mesh addresses `host` may mean, to try in this order: this network's names first, then
/// what the system resolves (the hosts file holds every network's names: `thor.home`), then a
/// plain name in the other networks (`thor` for `thor.home` and `thor.dgx`, mostly the same
/// machine in two networks). Never an address outside the mesh.
async fn targets(node: &Node, host: &str, port: u16) -> Vec<IpAddr> {
    if let Some(ip) = node.resolve(host) {
        return vec![IpAddr::V4(ip)];
    }
    let host = host.trim_end_matches('.').to_lowercase();
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return if is_overlay(ip) { vec![ip] } else { vec![] };
    }
    if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await {
        let mut addrs: Vec<IpAddr> = addrs.map(|a| a.ip()).filter(|ip| is_overlay(*ip)).collect();
        addrs.sort_by_key(|ip| ip.is_ipv6()); // IPv4 first
        if !addrs.is_empty() {
            return addrs;
        }
    }
    if host.contains('.') {
        return vec![];
    }
    let hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    in_networks(&hosts, &host)
}

/// The IPv4 mesh addresses of `<name>.<network>` in a hosts file, in its order.
fn in_networks(hosts: &str, name: &str) -> Vec<IpAddr> {
    let prefix = format!("{name}.");
    let mut found: Vec<IpAddr> = vec![];
    for line in hosts.lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut f = line.split_whitespace();
        let Some(ip) = f.next().and_then(|a| a.parse::<IpAddr>().ok()) else {
            continue;
        };
        if ip.is_ipv4() && is_overlay(ip) && f.any(|n| n.to_lowercase().starts_with(&prefix)) && !found.contains(&ip) {
            found.push(ip);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_name_from_the_hosts_file() {
        let hosts = "127.0.0.1 localhost\n\
                     100.73.3.47\teutestbenchthor.christian.mesh eutestbenchthor.christian\n\
                     100.65.208.109\tthor.dgx.mesh thor.dgx\n\
                     fd1f:8304:36e3:0:185d:6641:c4a:a33e\tthor.dgx.mesh thor.dgx\n\
                     100.80.1.2\tgpu1.home.mesh gpu1.home\n\
                     100.80.1.3\tgpu1.dgx.mesh gpu1.dgx\n\
                     10.233.52.157   thor.aptiv.com\n";
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(
            in_networks(hosts, "thor"),
            vec![ip("100.65.208.109")],
            "not the company's thor"
        );
        assert_eq!(in_networks(hosts, "eutestbenchthor"), vec![ip("100.73.3.47")]);
        assert_eq!(
            in_networks(hosts, "gpu1"),
            vec![ip("100.80.1.2"), ip("100.80.1.3")],
            "both networks, in order"
        );
        assert!(in_networks(hosts, "nas").is_empty());
    }
}
