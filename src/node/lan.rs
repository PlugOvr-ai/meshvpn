//! Devices without meshvpn (a NAS, a printer, the router, a camera) reached through a node in
//! their LAN: `meshvpn lan add nas 192.168.1.20` on that node gives the device an address of its
//! own in the mesh and a name (`nas.mesh`). Every node sends packets for that address to the
//! node (the gateway), which translates it to the LAN address and back (DNAT and masquerade,
//! kernel mode). Only the devices named are reachable, not the rest of the LAN; the addresses
//! are the mesh's own, so LANs with the same range (192.168.1.0/24 everywhere) don't clash.

use super::exit::{clamp_mss, enable_forwarding, iptables_marked, need_iptables, run};
use super::*;
use crate::proto::{LanDevice, MAX_LAN_DEVICES};

const COMMENT: &str = "meshvpn-lan";
const MESH: &str = "100.64.0.0/10";
/// How often the gateway looks whether one of its devices' addresses is wanted elsewhere.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Candidate `attempt` of the mesh address of device `name` behind `gateway`.
pub(super) fn device_ip(gateway: &NodeId, name: &str, attempt: u32) -> Ipv4Addr {
    let mut h = blake3::Hasher::new_derive_key("meshvpn lan device v1");
    h.update(&gateway.0)
        .update(name.as_bytes())
        .update(&attempt.to_be_bytes());
    let b = *h.finalize().as_bytes();
    let n = (u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0x003f_ffff).clamp(1, 0x003f_fffe);
    Ipv4Addr::from(0x6440_0000 | n)
}

/// The gateway's rules for one device: packets from the mesh to `d.ip` go to `d.lan` (the
/// device answers this node's LAN address), and so do this node's own.
fn rules(iface: &str, d: &LanDevice, on: bool) -> Result<()> {
    let (ip, lan) = (format!("{}/32", d.ip), d.lan.to_string());
    let lan32 = format!("{lan}/32");
    let r = |table: &str, chain: &str, spec: &[&str], insert: bool| {
        iptables_marked(table, chain, spec, on, insert, COMMENT)
    };
    r(
        "nat",
        "PREROUTING",
        &["-i", iface, "-d", &ip, "-j", "DNAT", "--to-destination", &lan],
        false,
    )?;
    r(
        "nat",
        "OUTPUT",
        &["-d", &ip, "-j", "DNAT", "--to-destination", &lan],
        false,
    )?;
    r(
        "nat",
        "POSTROUTING",
        &["-s", MESH, "-d", &lan32, "-j", "MASQUERADE"],
        false,
    )?;
    // Hosts with Docker drop forwarded packets by default.
    r("filter", "FORWARD", &["-i", iface, "-d", &lan32, "-j", "ACCEPT"], true)?;
    r(
        "filter",
        "FORWARD",
        &[
            "-o",
            iface,
            "-s",
            &lan32,
            "-m",
            "conntrack",
            "--ctstate",
            "RELATED,ESTABLISHED",
            "-j",
            "ACCEPT",
        ],
        true,
    )?;
    for (dir, side, addr) in [("-i", "-d", &lan32), ("-o", "-s", &lan32)] {
        clamp_mss(&[dir, iface, side, addr], on, COMMENT)?;
    }
    Ok(())
}

/// Takes away every rule of ours, also ones left from before (a crash, another address).
fn clear_rules() {
    for table in ["nat", "filter", "mangle"] {
        let Ok(out) = std::process::Command::new("iptables")
            .args(["-w", "-t", table, "-S"])
            .output()
        else {
            return;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.first() == Some(&"-A") && words.windows(2).any(|w| w == ["--comment", COMMENT]) {
                let _ = run(&[&["iptables", "-w", "-t", table, "-D"], &words[1..]].concat());
            }
        }
    }
}

/// A name for a device: what `sanitize_name` keeps, and not a reserved one.
fn check_device_name(name: &str) -> Result<String> {
    let n = crate::config::sanitize_name(name);
    if n != name.to_lowercase() {
        bail!("invalid name {name:?}: letters, digits and dashes only (e.g. {n})");
    }
    if crate::hosts::reserved(&n) {
        bail!("{n} is a name programs look up on their own - pick another");
    }
    Ok(n)
}

fn name_key(name: &str) -> String {
    format!("n:{name}")
}

fn ip_key(ip: Ipv4Addr) -> String {
    format!("a:{ip}")
}

impl Node {
    fn lan_iface(&self) -> &str {
        &self.cfg.interface
    }

    /// Sets the rules up for the saved devices when meshvpn starts.
    pub(super) fn lan_start(self: &Arc<Self>) {
        let devices = self.state.lock().unwrap().lan_mine.clone();
        if !devices.is_empty()
            && let Err(e) = self.lan_system(&devices)
        {
            warn!("LAN devices: {e:#}");
        }
        let node = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK_EVERY).await;
                node.lan_device_check();
            }
        });
    }

    pub(super) fn lan_stop(&self) {
        if !self.state.lock().unwrap().lan_mine.is_empty() && self.kernel_mode() {
            clear_rules();
        }
    }

    /// The rules for exactly `devices`.
    fn lan_system(&self, devices: &[LanDevice]) -> Result<()> {
        if !self.kernel_mode() {
            bail!(
                "reaching LAN devices through this node needs kernel mode (root and /dev/net/tun); it runs in userspace mode"
            );
        }
        need_iptables()?;
        clear_rules();
        if devices.is_empty() {
            return Ok(());
        }
        enable_forwarding()?;
        for d in devices {
            if let Err(e) = rules(self.lan_iface(), d, true) {
                clear_rules();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Mesh addresses taken here: nodes', and devices' other than `except` (behind us).
    fn lan_taken(&self, st: &State, except: Option<&str>) -> HashSet<Ipv4Addr> {
        let mut taken: HashSet<Ipv4Addr> = st.ip_map.keys().copied().collect();
        taken.extend(st.records.values().map(|r| r.info.ip()));
        taken.extend(st.burned_ips.iter().copied());
        taken.insert(self.my_ip);
        taken.extend(st.lan_map.keys().copied());
        taken.extend(
            st.records
                .values()
                .flat_map(|r| r.info.lan_devices.iter().map(|d| d.ip)),
        );
        taken.extend(
            st.lan_mine
                .iter()
                .filter(|d| Some(d.name.as_str()) != except)
                .map(|d| d.ip),
        );
        taken
    }

    fn lan_pick(&self, st: &State, name: &str) -> Option<Ipv4Addr> {
        let taken = self.lan_taken(st, Some(name));
        (0..64)
            .map(|i| device_ip(&self.ident.id, name, i))
            .find(|ip| !taken.contains(ip))
    }

    /// Saves `devices`, sets the rules and tells the network.
    fn lan_apply(&self, devices: Vec<LanDevice>) -> Result<()> {
        if let Err(e) = self.lan_system(&devices) {
            // The devices from before keep working.
            let before = self.state.lock().unwrap().lan_mine.clone();
            let _ = self.lan_system(&before);
            return Err(e);
        }
        let mut cfg = Config::load(&self.dir)?;
        cfg.lan_devices = devices.clone();
        cfg.save(&self.dir)?;
        let mut st = self.state.lock().unwrap();
        st.lan_mine = devices;
        self.rebuild(&mut st);
        self.announce(&mut st);
        drop(st);
        self.update_hosts();
        Ok(())
    }

    /// `meshvpn lan add NAME ADDRESS`.
    pub fn lan_add(&self, name: &str, lan: Ipv4Addr) -> Result<String> {
        if crate::networks::is_extra(&self.dir) {
            bail!("LAN devices work in this machine's first network only, not in a further one like this");
        }
        let name = check_device_name(name)?;
        if !lan.is_private() {
            bail!(
                "{lan} is not a LAN address (10.x, 172.16-31.x, 192.168.x){}",
                if is_overlay(IpAddr::V4(lan)) {
                    " - it is in the mesh's range"
                } else {
                    ""
                }
            );
        }
        if crate::net::local_lans().iter().any(|(_, ip, _)| *ip == lan) {
            bail!("{lan} is this node itself - it is reached as {} already", self.my_ip);
        }
        let (devices, ip) = {
            let st = self.state.lock().unwrap();
            if Self::client_of(&st, &self.ident.id).is_some() {
                bail!("this machine is a client of the network: it relays nothing, so no LAN devices either");
            }
            if name == st.my_name || st.records.values().any(|r| r.info.name == name) {
                bail!("{name} is the name of a node - pick another");
            }
            if let Some((gw, _)) = st.lan_map.values().find(|(_, n)| *n == name) {
                let gw = st.records.get(gw).map_or_else(|| gw.short(), |r| r.info.name.clone());
                bail!("{name} is a device behind {gw} already - pick another");
            }
            let mut devices = st.lan_mine.clone();
            if let Some(d) = devices.iter_mut().find(|d| d.name == name) {
                d.lan = lan;
            } else {
                if devices.len() >= MAX_LAN_DEVICES {
                    bail!("at most {MAX_LAN_DEVICES} devices per node");
                }
                let ip = self
                    .lan_pick(&st, &name)
                    .ok_or_else(|| anyhow!("no free mesh address"))?;
                devices.push(LanDevice {
                    name: name.clone(),
                    ip,
                    lan,
                });
            }
            let ip = devices.iter().find(|d| d.name == name).unwrap().ip;
            (devices, ip)
        };
        self.lan_apply(devices)?;
        let suffix = crate::networks::suffix(&self.dir);
        let reachable = crate::net::local_lans().iter().any(|(_, mine, p)| {
            let mask = u32::MAX.checked_shl(32 - u32::from(*p)).unwrap_or(0);
            u32::from(*mine) & mask == u32::from(lan) & mask
        });
        Ok(format!(
            "{name} ({lan}) is now reached from the whole network as {name}.{suffix} ({ip}), through this node.{}\n\
             Undo with: sudo meshvpn lan rm {name}",
            if reachable {
                String::new()
            } else {
                format!("\nNote: {lan} is in none of this node's LANs - it works only if this node has a route to it.")
            }
        ))
    }

    /// `meshvpn lan rm NAME`.
    pub fn lan_remove(&self, name: &str) -> Result<String> {
        let name = name.to_lowercase();
        let mut devices = self.state.lock().unwrap().lan_mine.clone();
        let before = devices.len();
        devices.retain(|d| d.name != name);
        if devices.len() == before {
            bail!("no device {name} behind this node (see meshvpn lan)");
        }
        self.lan_apply(devices)?;
        Ok(format!("{name} is no longer reached through this node."))
    }

    /// One of our devices' addresses is a node's now, or another gateway's device's: it moves.
    fn lan_device_check(&self) {
        let devices = {
            let st = self.state.lock().unwrap();
            if !st.lan_moving {
                return;
            }
            let mut nodes: HashSet<Ipv4Addr> = st.records.values().map(|r| r.info.ip()).collect();
            nodes.insert(self.my_ip);
            let lost = |ip: Ipv4Addr| {
                nodes.contains(&ip) || st.lan_holders.get(&ip_key(ip)).is_some_and(|h| *h != self.ident.id)
            };
            let mut devices = st.lan_mine.clone();
            for d in devices.iter_mut().filter(|d| lost(d.ip)) {
                if let Some(ip) = self.lan_pick(&st, &d.name) {
                    warn!("LAN device {}: its address {} is taken - now {ip}", d.name, d.ip);
                    d.ip = ip;
                }
            }
            devices
        };
        if let Err(e) = self.lan_apply(devices) {
            warn!("LAN devices: {e:#}");
        }
    }

    /// Who has which device name and address (`rebuild`), as `settle_names` does for nodes: the
    /// gateway that has one keeps it while it is online, whatever another publishes. A node's
    /// address belongs to no device; clients relay nothing, so theirs don't count.
    pub(super) fn lan_rebuild(&self, st: &mut State) {
        let me = self.ident.id;
        let mut claims: HashMap<String, Vec<NodeId>> = HashMap::new();
        let gateways = st
            .records
            .values()
            .filter(|r| r.info.id != me && !r.info.lan_devices.is_empty() && Self::client_of(st, &r.info.id).is_none())
            .map(|r| (r.info.id, &r.info.lan_devices));
        for (id, devices) in gateways.chain([(me, &st.lan_mine)]) {
            for d in devices {
                for key in [name_key(&d.name), ip_key(d.ip)] {
                    let who = claims.entry(key).or_default();
                    if !who.contains(&id) {
                        who.push(id);
                    }
                }
            }
        }
        let mut holders = HashMap::with_capacity(claims.len());
        for (key, ids) in claims {
            let wanting: Vec<NameWanted<_>> = ids
                .iter()
                .map(|id| {
                    let online = *id == me || self.is_online(st, id);
                    NameWanted {
                        id: *id,
                        client: false,
                        present: online || self.offline_for(st, id).is_none_or(|d| d.is_zero()),
                        online,
                        rank: (!online, Self::admitted_at(st, id), *id),
                    }
                })
                .collect();
            let held = st.lan_holders.get(&key).copied();
            let holder = name_holder(held, &wanting).or_else(|| wanting.iter().min_by_key(|w| w.rank).map(|w| w.id));
            if let Some(h) = holder {
                if h != me && ids.contains(&me) && held != Some(h) && key.starts_with("n:") {
                    warn!(
                        "LAN device {}: {} has a device of this name too, and had it first - remove ours or name it differently (meshvpn lan)",
                        &key[2..],
                        self.name_of(st, &h)
                    );
                }
                holders.insert(key, h);
            }
        }
        let nodes: HashSet<Ipv4Addr> = st.records.values().map(|r| r.info.ip()).chain([self.my_ip]).collect();
        let has = |ip: Ipv4Addr, id: &NodeId| !nodes.contains(&ip) && holders.get(&ip_key(ip)) == Some(id);
        let mut map = HashMap::new();
        for r in st.records.values().filter(|r| r.info.id != me) {
            for d in r.info.lan_devices.iter().filter(|d| has(d.ip, &r.info.id)) {
                map.insert(d.ip, (r.info.id, d.name.clone()));
            }
        }
        st.lan_moving = st.lan_mine.iter().any(|d| !has(d.ip, &me));
        st.lan_map = map;
        st.lan_holders = holders;
    }

    /// The gateway for packets to `ip`: the node a device with that address is behind.
    pub(super) fn lan_gateway(st: &State, ip: Ipv4Addr) -> Option<NodeId> {
        st.lan_map.get(&ip).map(|(gw, _)| *gw)
    }

    /// One of our devices' mesh addresses (packets for it go to the kernel, which translates).
    pub(super) fn lan_is_mine(st: &State, ip: Ipv4Addr) -> bool {
        st.lan_mine.iter().any(|d| d.ip == ip)
    }

    /// Names of devices for /etc/hosts and `resolve` (nodes' names win).
    pub(super) fn lan_names(&self, st: &State) -> Vec<(String, Ipv4Addr)> {
        let has = |name: &str, id: &NodeId| st.lan_holders.get(&name_key(name)) == Some(id);
        let mut v: Vec<(String, Ipv4Addr)> = st
            .lan_map
            .iter()
            .filter(|(_, (gw, n))| has(n, gw))
            .map(|(ip, (_, n))| (n.clone(), *ip))
            .collect();
        v.extend(
            st.lan_mine
                .iter()
                .filter(|d| has(&d.name, &self.ident.id))
                .filter(|d| !st.lan_moving || !st.records.values().any(|r| r.info.ip() == d.ip))
                .map(|d| (d.name.clone(), d.ip)),
        );
        v.sort();
        v.dedup_by(|a, b| a.0 == b.0);
        v
    }

    /// For `status`: every device, with the node it is behind.
    pub(super) fn lan_status(&self, st: &State) -> Vec<LanStatus> {
        let mut v: Vec<LanStatus> = st
            .lan_mine
            .iter()
            .map(|d| LanStatus {
                name: d.name.clone(),
                ip: d.ip,
                lan: d.lan,
                via: st.my_name.clone(),
                online: true,
                mine: true,
            })
            .collect();
        for r in st.records.values() {
            for d in &r.info.lan_devices {
                if st.lan_map.get(&d.ip).is_some_and(|(gw, _)| *gw == r.info.id) {
                    v.push(LanStatus {
                        name: d.name.clone(),
                        ip: d.ip,
                        lan: d.lan,
                        via: r.info.name.clone(),
                        online: self.is_online(st, &r.info.id),
                        mine: false,
                    });
                }
            }
        }
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

/// A LAN device in `status`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LanStatus {
    pub name: String,
    pub ip: Ipv4Addr,
    pub lan: Ipv4Addr,
    /// The node it is reached through.
    pub via: String,
    /// That node is online.
    pub online: bool,
    /// Behind this node.
    pub mine: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_addresses_are_in_the_mesh_and_differ() {
        let gw = crate::keys::Key32([7; 32]);
        let a = device_ip(&gw, "nas", 0);
        assert!(is_overlay(IpAddr::V4(a)));
        assert_ne!(a, device_ip(&gw, "nas", 1));
        assert_ne!(a, device_ip(&gw, "printer", 0));
        assert_ne!(a, device_ip(&crate::keys::Key32([8; 32]), "nas", 0));
        assert_eq!(a, device_ip(&gw, "nas", 0));
    }

    #[test]
    fn device_names() {
        assert_eq!(check_device_name("NAS").unwrap(), "nas");
        assert!(check_device_name("my nas").is_err());
        assert!(check_device_name("localhost").is_err());
        assert_eq!(check_device_name("fritz-box").unwrap(), "fritz-box");
    }
}
