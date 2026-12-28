//! Exit nodes: a node can offer its internet connection to the mesh (`meshvpn exit offer`),
//! others send their internet traffic through it (`meshvpn exit use <node>`).
//!
//! The exit forwards and masquerades packets from mesh addresses, but only to public internet
//! addresses - never into its own LAN or the mesh. A kernel-mode client gets a default route
//! into the mesh in its own routing table, as wg-quick does: meshvpn's own sockets carry a
//! firewall mark and keep using the normal table, so do replies on connections that came in from
//! outside (SSH from the internet keeps working), and so do the machine's LANs. In userspace mode
//! the SOCKS proxy sends internet connections through the exit.

use super::*;
use std::process::Command;

/// Routing table and firewall mark of an exit client.
const TABLE: &str = "7870";
pub(crate) const FWMARK: u32 = 0x7870;
const COMMENT: &str = "meshvpn-exit";

/// Puts meshvpn's own traffic on the normal routing table, around an exit node's default route.
/// Needs CAP_NET_ADMIN; without it there is no exit routing either.
#[cfg(unix)]
pub(crate) fn mark<S: std::os::fd::AsRawFd>(socket: &S) {
    mark_socket(socket.as_raw_fd());
}

#[cfg(windows)]
pub(crate) fn mark<S>(_socket: &S) {}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn mark_socket(fd: std::os::fd::RawFd) {
    #[cfg(target_os = "linux")]
    unsafe {
        let mark = FWMARK;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_MARK,
            &mark as *const u32 as *const libc::c_void,
            std::mem::size_of::<u32>() as libc::socklen_t,
        );
    }
}

/// Addresses an exit forwards to: the public internet, not private networks, the mesh,
/// loopback, link-local, multicast or other special ranges.
pub(crate) fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && b & 0xc0 == 64) // shared / CGNAT, the mesh
        || (a == 192 && b == 0)
        || (a == 198 && (b & 0xfe) == 18) // benchmarking
        // Cloud providers' own services for their machines, in public ranges: Azure's
        // WireServer, IBM Cloud's service network.
        || ip == Ipv4Addr::new(168, 63, 129, 16)
        || (a == 161 && b == 26)
        || (a == 166 && (b & 0xfc) == 8)
        || a >= 240)
}

pub(super) fn run(args: &[&str]) -> Result<()> {
    let out = Command::new(args[0])
        .args(&args[1..])
        .output()
        .map_err(|e| anyhow!("{}: {e}", args[0]))?;
    if !out.status.success() {
        bail!("{}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// `iptables` rule `spec` in `table`/`chain`, added once (`add`) or removed (`!add`).
fn iptables(table: &str, chain: &str, spec: &[&str], add: bool, insert: bool) -> Result<()> {
    xtables("iptables", table, chain, spec, add, insert)
}

/// An `iptables` rule as `iptables`, marked with `comment` instead of the exit's.
pub(super) fn iptables_marked(
    table: &str,
    chain: &str,
    spec: &[&str],
    add: bool,
    insert: bool,
    comment: &str,
) -> Result<()> {
    xtables_marked("iptables", table, chain, spec, add, insert, comment)
}

/// The same with `bin` (`iptables` or `ip6tables`).
fn xtables(bin: &str, table: &str, chain: &str, spec: &[&str], add: bool, insert: bool) -> Result<()> {
    xtables_marked(bin, table, chain, spec, add, insert, COMMENT)
}

fn xtables_marked(
    bin: &str,
    table: &str,
    chain: &str,
    spec: &[&str],
    add: bool,
    insert: bool,
    comment: &str,
) -> Result<()> {
    let exists = |args: &[&str]| run(&[&[bin, "-w", "-t", table, "-C", chain], args].concat()).is_ok();
    let spec = [spec, &["-m", "comment", "--comment", comment]].concat();
    if add {
        if !exists(&spec) {
            run(&[
                &[bin, "-w", "-t", table, if insert { "-I" } else { "-A" }, chain],
                &spec[..],
            ]
            .concat())?;
        }
    } else {
        while exists(&spec) {
            run(&[&[bin, "-w", "-t", table, "-D", chain], &spec[..]].concat())?;
        }
    }
    Ok(())
}

fn have_ip6tables() -> bool {
    Command::new("ip6tables")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

pub(super) fn need_iptables() -> Result<()> {
    if Command::new("iptables").arg("--version").output().is_err() {
        bail!("exit nodes need iptables (e.g. apt install iptables)");
    }
    Ok(())
}

/// The exit's side: forwarding and NAT for the mesh.
fn serve_exit(iface: &str, on: bool) -> Result<()> {
    need_iptables()?;
    let mesh = "100.64.0.0/10";
    iptables(
        "nat",
        "POSTROUTING",
        &["-s", mesh, "!", "-o", iface, "-j", "MASQUERADE"],
        on,
        false,
    )?;
    // Into this host only by its mesh address (where the extension's filter looks): a packet
    // to one of its other addresses - its public one, say - would be delivered here past it.
    iptables(
        "filter",
        "INPUT",
        &[
            "-i",
            iface,
            "!",
            "-d",
            mesh,
            "-m",
            "addrtype",
            "--dst-type",
            "LOCAL",
            "-j",
            "DROP",
        ],
        on,
        true,
    )?;
    // Hosts with Docker drop forwarded packets by default.
    iptables(
        "filter",
        "FORWARD",
        &["-i", iface, "!", "-o", iface, "-j", "ACCEPT"],
        on,
        true,
    )?;
    iptables(
        "filter",
        "FORWARD",
        &[
            "-o",
            iface,
            "-m",
            "conntrack",
            "--ctstate",
            "RELATED,ESTABLISHED",
            "-j",
            "ACCEPT",
        ],
        on,
        true,
    )?;
    for dir in ["-i", "-o"] {
        clamp_mss(&[dir, iface], on, COMMENT)?;
    }
    if on {
        enable_forwarding()?;
    }
    Ok(())
}

/// Forwarded TCP connections matching `spec` use segments that fit the mesh. Only a help where
/// packets that are too big are lost: a node's own connections announce the mesh's size anyway,
/// so a kernel without TCPMSS (NVIDIA's for Jetson, say) does without.
pub(super) fn clamp_mss(spec: &[&str], on: bool, comment: &str) -> Result<()> {
    let clamp = [
        "-p",
        "tcp",
        "--tcp-flags",
        "SYN,RST",
        "SYN",
        "-j",
        "TCPMSS",
        "--clamp-mss-to-pmtu",
    ];
    let r = iptables_marked("mangle", "FORWARD", &[spec, &clamp].concat(), on, false, comment);
    match r {
        Err(e) if on => {
            info!("this kernel can't adjust TCP segment sizes (TCPMSS), going on without: {e:#}");
            Ok(())
        }
        r => r,
    }
}

/// IP forwarding on (an exit, a gateway to LAN devices).
pub(super) fn enable_forwarding() -> Result<()> {
    let fwd = "/proc/sys/net/ipv4/ip_forward";
    if std::fs::read_to_string(fwd).unwrap_or_default().trim() != "1" {
        std::fs::write(fwd, "1").map_err(|e| {
            anyhow!(
                "enabling IP forwarding: {e}{}",
                if crate::userspace::in_container() {
                    " - start the container with --sysctl net.ipv4.ip_forward=1"
                } else {
                    ""
                }
            )
        })?;
    }
    Ok(())
}

/// The client's side: default route into the mesh, except for meshvpn itself, LANs and
/// connections that came in from outside. Internet IPv6 isn't carried: it is blocked meanwhile
/// (with ip6tables, which keeps replies to connections from outside working). When meshvpn
/// ends without taking this away (it crashed), nothing goes out directly until it is back.
fn use_exit(iface: &str, on: bool) -> Result<()> {
    need_iptables()?;
    let mark = format!("{FWMARK:#x}");
    // Replies on connections that came in from outside keep using the normal routes.
    let incoming = [
        "!",
        "-i",
        iface,
        "-m",
        "addrtype",
        "--dst-type",
        "LOCAL",
        "-m",
        "conntrack",
        "--ctstate",
        "NEW",
        "-j",
        "CONNMARK",
        "--set-mark",
        &mark,
    ];
    let replies = ["-m", "connmark", "--mark", &mark, "-j", "MARK", "--set-mark", &mark];
    iptables("mangle", "PREROUTING", &incoming, on, false)?;
    iptables("mangle", "OUTPUT", &replies, on, false)?;
    let v6 = have_ip6tables();
    if v6 {
        let _ = xtables("ip6tables", "mangle", "PREROUTING", &incoming, on, false);
        let _ = xtables("ip6tables", "mangle", "OUTPUT", &replies, on, false);
    }
    for ip in [&["ip"][..], &["ip", "-6"][..]] {
        let _ = run(&[ip, &["rule", "del", "priority", "7868"]].concat());
        let _ = run(&[ip, &["rule", "del", "priority", "7869"]].concat());
        let _ = run(&[ip, &["route", "flush", "table", TABLE]].concat());
    }
    if on && v6 {
        let six = || -> Result<()> {
            run(&["ip", "-6", "route", "replace", "unreachable", "default", "table", TABLE])?;
            run(&[
                "ip",
                "-6",
                "rule",
                "add",
                "priority",
                "7868",
                "table",
                "main",
                "suppress_prefixlength",
                "0",
            ])?;
            run(&[
                "ip", "-6", "rule", "add", "priority", "7869", "not", "fwmark", &mark, "table", TABLE,
            ])
        };
        if let Err(e) = six() {
            debug!("blocking internet IPv6 while the exit is used: {e:#}");
        }
    } else if on {
        warn!("without ip6tables, internet IPv6 goes direct while the exit is used");
    }
    if on {
        run(&["ip", "route", "replace", "default", "dev", iface, "table", TABLE])?;
        // Left when the interface goes away with meshvpn: no internet rather than direct.
        run(&[
            "ip",
            "route",
            "add",
            "unreachable",
            "default",
            "metric",
            "4096",
            "table",
            TABLE,
        ])?;
        // More specific routes (LANs, Docker, the mesh) still win over the exit's default.
        run(&[
            "ip",
            "rule",
            "add",
            "priority",
            "7868",
            "table",
            "main",
            "suppress_prefixlength",
            "0",
        ])?;
        run(&[
            "ip", "rule", "add", "priority", "7869", "not", "fwmark", &mark, "table", TABLE,
        ])?;
    }
    Ok(())
}

/// Takes the exit's routes away (`meshvpn uninstall`, in case meshvpn could not).
pub(crate) fn clear_exit_routes(iface: &str) {
    if Command::new("ip").arg("-V").output().is_ok() && need_iptables().is_ok() {
        let _ = use_exit(iface, false);
    }
}

impl Node {
    pub(super) fn kernel_mode(&self) -> bool {
        matches!(self.io, PacketIo::Tun(_))
    }

    /// Our internet traffic goes through an exit node.
    pub(crate) fn exit_active(&self) -> bool {
        self.state.lock().unwrap().exit_via.is_some()
    }

    /// The node that carries packets for `dst_ip` outside the mesh: our exit, if any.
    pub(super) fn exit_for(&self, st: &State, dst_ip: Ipv4Addr) -> Option<NodeId> {
        (!is_overlay(IpAddr::V4(dst_ip))).then_some(st.exit_via).flatten()
    }

    /// Is this packet from `src` (already decrypted) allowed in? Its source address must be the
    /// sender's own, except for internet replies relayed by our exit.
    pub(super) fn source_ok(&self, src: &NodeId, pkt: &[u8]) -> bool {
        if pkt.len() >= 40 && pkt[0] >> 4 == 6 {
            // IPv6: only between nodes, from the sender's own address.
            let from: [u8; 16] = pkt[8..24].try_into().unwrap();
            return self.my_ip6.is_some()
                && std::net::Ipv6Addr::from(from) == crate::keys::overlay_ip6(&self.net, src)
                && self.owns_ip6(src);
        }
        if pkt.len() < 20 || pkt[0] >> 4 != 4 {
            return false;
        }
        let from = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let st = self.state.lock().unwrap();
        // An address this machine's first network has (`sync_routes`): never from here, or a
        // node of this network could pass as that one.
        if st.v4_withheld.contains(&from) {
            return false;
        }
        if st.ip_of.get(src) == Some(&from) {
            return true;
        }
        // A device behind the sender (`meshvpn lan add` there) answering.
        if Self::lan_gateway(&st, from) == Some(*src) {
            return true;
        }
        st.exit_via == Some(*src) && is_public(from)
    }

    /// May a packet from the mesh go on to its destination here? Ours, or the internet if we
    /// are an exit.
    pub(super) fn may_deliver(&self, pkt: &[u8]) -> bool {
        if pkt.first().is_some_and(|b| b >> 4 == 6) {
            let Some(dst) = pkt.get(24..40) else { return false };
            let dst: [u8; 16] = dst.try_into().unwrap();
            return self.my_ip6 == Some(std::net::Ipv6Addr::from(dst)) && self.ext_allows(pkt);
        }
        let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
        if dst == self.my_ip {
            return self.ext_allows(pkt);
        }
        let (exit, device) = {
            let st = self.state.lock().unwrap();
            (st.exit_offer, Self::lan_is_mine(&st, dst))
        };
        // One of our LAN devices: the kernel translates it to its LAN address.
        if device {
            return self.kernel_mode() && self.ext_allows(pkt);
        }
        is_public(dst) && exit
    }

    /// Applies the saved exit settings when meshvpn starts.
    pub(super) fn exit_start(&self) {
        let (offer, via) = {
            let st = self.state.lock().unwrap();
            (st.exit_offer, st.exit_via.is_some())
        };
        if offer && let Err(e) = self.exit_offer_system(true) {
            warn!("offering this node as exit: {e:#}");
        }
        if via
            && self.kernel_mode()
            && let Err(e) = use_exit(&self.cfg.interface, true)
        {
            warn!("routing internet traffic through the exit node: {e:#}");
        }
    }

    /// Takes the routes and firewall rules away again when meshvpn stops.
    pub(super) fn exit_stop(&self) {
        let (offer, via) = {
            let st = self.state.lock().unwrap();
            (st.exit_offer, st.exit_via.is_some())
        };
        if offer {
            let _ = serve_exit(&self.cfg.interface, false);
        }
        if via && self.kernel_mode() {
            let _ = use_exit(&self.cfg.interface, false);
        }
    }

    fn exit_offer_system(&self, on: bool) -> Result<()> {
        if on && !self.kernel_mode() {
            bail!("an exit node needs kernel mode (root and /dev/net/tun); this node runs in userspace mode");
        }
        serve_exit(&self.cfg.interface, on)
    }

    /// `meshvpn exit offer` / `meshvpn exit offer --stop`.
    pub fn set_exit_offer(&self, on: bool) -> Result<String> {
        self.exit_only_in_first()?;
        if on && self.state.lock().unwrap().exit_via.is_some() {
            bail!("this node uses an exit node itself - `meshvpn exit off` first");
        }
        self.exit_offer_system(on)?;
        let mut cfg = Config::load(&self.dir)?;
        cfg.exit_offer = on;
        cfg.save(&self.dir)?;
        let mut st = self.state.lock().unwrap();
        st.exit_offer = on;
        self.announce(&mut st);
        Ok(if on {
            format!(
                "{} is now an exit node: other nodes can send their internet traffic through it \
                 (meshvpn exit use {}). Only to public addresses - not into this node's LAN.",
                st.my_name, st.my_name
            )
        } else {
            "This node no longer offers its internet connection.".into()
        })
    }

    /// `meshvpn exit use <node>` / `meshvpn exit off`.
    /// Exit nodes change how this machine reaches the internet and the whole mesh range: that's
    /// for one network to do, the machine's first.
    fn exit_only_in_first(&self) -> Result<()> {
        if crate::networks::is_extra(&self.dir) {
            bail!("exit nodes work in this machine's first network only, not in a further one like this");
        }
        Ok(())
    }

    pub fn set_exit_via(&self, node: Option<String>) -> Result<String> {
        if node.is_some() {
            self.exit_only_in_first()?;
        }
        let target = match &node {
            None => None,
            Some(n) => {
                let st = self.state.lock().unwrap();
                if st.exit_offer {
                    bail!("this node is an exit node itself - `meshvpn exit offer --stop` first");
                }
                let found: Vec<&Record> = st
                    .records
                    .values()
                    .filter(|r| r.info.name == *n || (n.len() >= 4 && r.info.id.hex().starts_with(n.as_str())))
                    .collect();
                Self::one_node(&found, n)?;
                let r = found
                    .first()
                    .ok_or_else(|| anyhow!("no node {n} (see meshvpn status)"))?;
                if !r.info.exit {
                    bail!(
                        "{} does not offer its internet connection - run `meshvpn exit offer` there",
                        r.info.name
                    );
                }
                Some((r.info.id, r.info.name.clone()))
            }
        };
        let was = self.state.lock().unwrap().exit_via.is_some();
        if self.kernel_mode() {
            if target.is_some() {
                use_exit(&self.cfg.interface, true)?;
            } else if was {
                use_exit(&self.cfg.interface, false)?;
            }
        }
        let mut cfg = Config::load(&self.dir)?;
        cfg.exit_node = target.as_ref().map(|(id, _)| id.hex());
        cfg.save(&self.dir)?;
        self.state.lock().unwrap().exit_via = target.as_ref().map(|(id, _)| *id);
        Ok(match target {
            Some((_, name)) if self.kernel_mode() => format!(
                "Internet traffic of this machine now goes through {name}. LANs and the mesh stay direct. \
                 Undo with: meshvpn exit off"
            ),
            Some((_, name)) => format!(
                "Connections through the SOCKS proxy ({}) now reach the internet through {name}. \
                 Undo with: meshvpn exit off",
                self.cfg.socks_listen
            ),
            None => "Internet traffic goes out directly again.".into(),
        })
    }

    /// Our exit, and its problems for the status.
    pub(super) fn exit_status(&self, st: &State) -> (Option<String>, Option<String>) {
        let Some(id) = st.exit_via else {
            return (None, None);
        };
        let Some(r) = st.records.get(&id) else {
            return (
                Some(id.short()),
                Some("the exit node is gone - no internet through the mesh (meshvpn exit off)".into()),
            );
        };
        let name = r.info.name.clone();
        let problem = if !self.is_online(st, &id) {
            Some(format!(
                "exit node {name} is offline - no internet until it is back (or meshvpn exit off)"
            ))
        } else if !r.info.exit {
            Some(format!(
                "{name} no longer offers its internet connection - no internet (meshvpn exit off)"
            ))
        } else {
            None
        };
        (Some(name), problem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exits_only_reach_the_internet() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "140.82.112.3",
            "100.63.0.1",
            "100.128.0.1",
            "168.63.129.17",
            "161.27.0.1",
            "166.7.255.255",
            "166.12.0.1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "0.0.0.0",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            // What clouds answer their machines on: Azure, IBM.
            "168.63.129.16",
            "161.26.0.10",
            "166.8.0.1",
            "166.11.255.255",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
