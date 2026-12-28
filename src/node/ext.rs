//! The node's side of extensions (see `crate::ext`): admin-signed documents, gossiped and kept
//! by every node, and authenticated messages from node to node.

use super::*;
use crate::ext::{Ctx, Doc, Extension, Inbound, Peer, SshAccess, View};

/// sshd option text an extension may pass on (no line breaks, quotes balanced).
fn safe_option(o: &str) -> bool {
    !o.is_empty() && o.len() < 512 && !o.contains(['\n', '\r']) && o.matches('"').count().is_multiple_of(2)
}

/// The largest document a node accepts (a policy for thousands of devices fits easily).
const MAX_DOC: usize = 512 * 1024;
/// Documents of all kinds: every node keeps them all, and tells each new neighbor.
const MAX_KINDS: usize = 256;
const MAX_DOCS: usize = 8 << 20;
/// Messages older than this are dropped (they are only signed, not otherwise replay-proof).
const MESSAGE_AGE_MS: u64 = 120_000;

#[derive(Serialize, Deserialize, Clone)]
struct DocBody {
    net: String,
    #[serde(flatten)]
    doc: Doc,
}

#[derive(Serialize, Deserialize)]
struct MsgBody {
    net: String,
    from: NodeId,
    to: NodeId,
    at_ms: u64,
    body: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    to: NodeId,
    ttl: u8,
    msg: SignedDoc,
}

impl Node {
    fn ext() -> Option<&'static Arc<dyn Extension>> {
        crate::ext::get()
    }

    pub(super) fn ext_ctx(self: &Arc<Self>) -> Ctx {
        Ctx { node: self.clone() }
    }

    fn peer_view(&self, st: &State, info: &NodeInfo) -> Peer {
        let mut ssh_users: Vec<String> = info.ssh_keys.iter().map(|k| k.user.clone()).collect();
        ssh_users.dedup();
        Peer {
            id: info.id,
            name: info.name.clone(),
            tags: info.tags.clone(),
            ip: info.ip(),
            online: self.is_online(st, &info.id),
            admin: Self::is_admin(st, &info.id),
            ssh_users,
            version: info.version.clone(),
            inventory: serde_json::to_value(&info.inventory).unwrap_or_default(),
            last_seen_secs: st
                .records
                .get(&info.id)
                .and_then(|r| r.last_heard)
                .map(|t| t.elapsed().as_secs()),
            client: Self::client_of(st, &info.id).map(|c| c.user.clone()),
            lan_paths: info
                .perf
                .iter()
                .filter_map(|p| Some((p.peer, p.lan_ip.clone()?)))
                .collect(),
            endpoints: info.endpoints.clone(),
        }
    }

    pub(crate) fn ext_view(&self) -> View {
        let st = self.state.lock().unwrap();
        let me = Peer {
            id: self.ident.id,
            name: st.my_name.clone(),
            tags: st.my_tags.clone(),
            ip: self.my_ip,
            online: true,
            admin: Self::is_admin(&st, &self.ident.id),
            ssh_users: vec![],
            version: crate::update::current(),
            inventory: serde_json::to_value(&st.inventory).unwrap_or_default(),
            last_seen_secs: None,
            client: Self::client_of(&st, &self.ident.id).map(|c| c.user.clone()),
            lan_paths: st
                .perf
                .values()
                .filter_map(|p| Some((p.peer, p.lan_ip.clone()?)))
                .collect(),
            endpoints: st.my_endpoints.clone(),
        };
        let peers = st
            .records
            .values()
            .filter(|r| !st.banned.contains_key(&r.info.id))
            .map(|r| self.peer_view(&st, &r.info))
            .collect();
        View {
            me,
            managed: Self::managed(&st),
            network: self.net.clone(),
            peers,
            now_ms: now_ms(),
        }
    }

    pub(crate) fn ext_doc(&self, kind: &str) -> Option<Doc> {
        self.state.lock().unwrap().docs.get(kind).map(|(d, _)| d.clone())
    }

    pub(crate) fn ext_dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Room for a document of this kind and size? A newer version of one we have always fits (it
    /// may take rights away).
    fn doc_fits(st: &State, kind: &str, len: usize) -> bool {
        st.docs.contains_key(kind)
            || (st.docs.len() < MAX_KINDS
                && st.docs.values().map(|(_, s)| s.data.len()).sum::<usize>() + len <= MAX_DOCS)
    }

    pub(crate) fn ext_publish(&self, kind: &str, data: String) -> Result<Doc> {
        if data.len() > MAX_DOC {
            bail!("document too large ({} bytes, at most {MAX_DOC})", data.len());
        }
        let mut st = self.state.lock().unwrap();
        if !Self::is_admin(&st, &self.ident.id) {
            bail!("only admins publish this (see meshvpn admin status)");
        }
        let version = st.docs.get(kind).map_or(0, |(d, _)| d.version) + 1;
        let doc = Doc {
            kind: kind.into(),
            version,
            author: self.ident.id,
            at_ms: now_ms(),
            data,
        };
        let signed = SignedDoc::sign(
            &DocBody {
                net: self.net.clone(),
                doc: doc.clone(),
            },
            &self.ident,
        );
        if !Self::doc_fits(&st, kind, signed.data.len()) {
            bail!(
                "too many documents in this network (at most {MAX_KINDS}, {} MB in all)",
                MAX_DOCS >> 20
            );
        }
        st.docs.insert(kind.into(), (doc.clone(), signed.clone()));
        self.broadcast(&st, &frame(T_DOC, &serde_json::to_vec(&signed).unwrap()), None);
        drop(st);
        self.save_state();
        self.ext_notify.notify_one();
        Ok(doc)
    }

    /// Keeps a document if an admin signed it and it is newer than ours. True if it changed.
    pub(super) fn accept_doc(&self, st: &mut State, signed: SignedDoc) -> bool {
        if signed.data.len() > MAX_DOC + 4096 {
            return false;
        }
        let Ok(body) = signed.open::<DocBody>(|b| b.doc.author) else {
            return false;
        };
        if body.net != self.net || !Self::is_admin(st, &body.doc.author) || body.doc.kind.len() > 64 {
            return false;
        }
        if st
            .docs
            .get(&body.doc.kind)
            .is_some_and(|(d, _)| d.version >= body.doc.version)
        {
            return false;
        }
        if !Self::doc_fits(st, &body.doc.kind, signed.data.len()) {
            debug!("no room for the document {:?}", body.doc.kind);
            return false;
        }
        st.docs.insert(body.doc.kind.clone(), (body.doc, signed));
        true
    }

    pub(super) fn handle_doc(&self, from: NodeId, payload: &[u8]) {
        let Ok(signed) = serde_json::from_slice::<SignedDoc>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        if self.accept_doc(&mut st, signed.clone()) {
            self.broadcast(&st, &frame(T_DOC, payload), Some(from));
            drop(st);
            self.save_state();
            self.ext_notify.notify_one();
        }
    }

    /// Every document, for a new link.
    pub(super) fn doc_frames(&self, st: &State) -> Vec<Vec<u8>> {
        st.docs
            .values()
            .map(|(_, s)| frame(T_DOC, &serde_json::to_vec(s).unwrap()))
            .collect()
    }

    pub(crate) fn ext_send(&self, to: &NodeId, body: &serde_json::Value) -> bool {
        let msg = SignedDoc::sign(
            &MsgBody {
                net: self.net.clone(),
                from: self.ident.id,
                to: *to,
                at_ms: now_ms(),
                body: body.clone(),
            },
            &self.ident,
        );
        let env = Envelope {
            to: *to,
            ttl: DEFAULT_TTL,
            msg,
        };
        let st = self.state.lock().unwrap();
        self.forward_ext(&st, &env)
    }

    fn forward_ext(&self, st: &State, env: &Envelope) -> bool {
        let hop = if st.links.contains_key(&env.to) {
            Some(env.to)
        } else {
            self.next_hop(st, &env.to)
        };
        hop.is_some_and(|h| self.to_hop(st, &h, frame(T_EXT, &serde_json::to_vec(env).unwrap())))
    }

    pub(super) fn handle_ext(self: &Arc<Self>, payload: &[u8]) {
        let Ok(mut env) = serde_json::from_slice::<Envelope>(payload) else {
            return;
        };
        if env.to != self.ident.id {
            let st = self.state.lock().unwrap();
            // Clients relay nothing, and no one more hops than a message starts with.
            if env.ttl > 1 && Self::client_of(&st, &self.ident.id).is_none() {
                env.ttl = env.ttl.min(DEFAULT_TTL) - 1;
                self.forward_ext(&st, &env);
            }
            return;
        }
        let Ok(m) = env.msg.open::<MsgBody>(|m| m.from) else {
            return;
        };
        let fresh = now_ms().abs_diff(m.at_ms) < MESSAGE_AGE_MS;
        let known = {
            let st = self.state.lock().unwrap();
            st.records.contains_key(&m.from) && !st.banned.contains_key(&m.from)
        };
        if m.net != self.net || m.to != self.ident.id || !fresh || !known {
            return;
        }
        if let Some(ext) = Self::ext() {
            let node = self.clone();
            // Off the link's task: an extension may take its time.
            tokio::task::spawn_blocking(move || ext.message(&node.ext_ctx(), m.from, m.body));
        }
    }

    /// The extension's view on SSH logins (computed before taking the state lock).
    pub(super) fn ext_ssh_access(&self) -> SshAccess {
        match Self::ext() {
            Some(e) => e.ssh_access(&self.ext_view()),
            None => SshAccess::default(),
        }
    }

    /// The extension's keys for local `user`, as authorized_keys lines (sshd). A key without
    /// source addresses must come with `restrict` (no shell: e.g. a gateway's jump account).
    /// `v6_of`: the IPv6 address of the node with a mesh IPv4 address.
    pub(super) fn ext_key_lines(
        access: &SshAccess,
        user: &str,
        v6_of: impl Fn(Ipv4Addr) -> Option<std::net::Ipv6Addr>,
    ) -> Vec<String> {
        access
            .keys
            .iter()
            .filter(|k| k.user == user && crate::proto::valid_ssh_key(&k.key))
            .filter(|k| !k.from.is_empty() || k.options.iter().any(|o| o == "restrict"))
            .filter(|k| k.options.iter().all(|o| safe_option(o)) && !k.comment.contains(['\n', '\r']))
            .map(|k| {
                let mut opts = vec![];
                if !k.from.is_empty() {
                    let from: Vec<String> = k
                        .from
                        .iter()
                        .flat_map(|ip| std::iter::once(ip.to_string()).chain(v6_of(*ip).map(|v6| v6.to_string())))
                        .collect();
                    opts.push(format!("from=\"{}\"", from.join(",")));
                }
                opts.extend(k.options.iter().cloned());
                format!("{} {} {}\n", opts.join(","), k.key, k.comment.replace(' ', "_"))
            })
            .collect()
    }

    /// The extension's extra host names (valid ones only).
    pub(super) fn ext_host_names(&self) -> Vec<(String, Ipv4Addr)> {
        let Some(ext) = Self::ext() else { return vec![] };
        let valid = |n: &str| {
            !n.is_empty()
                && n.len() <= 63
                && n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && !n.starts_with('-')
        };
        ext.host_names(&self.ext_view())
            .into_iter()
            .filter(|(n, _)| valid(n))
            .collect()
    }

    /// Lets the extension filter a packet from the mesh to this node.
    pub(super) fn ext_allows(&self, pkt: &[u8]) -> bool {
        let Some(ext) = Self::ext() else { return true };
        if pkt.len() >= 40 && pkt[0] >> 4 == 6 {
            let src: [u8; 16] = pkt[8..24].try_into().unwrap();
            // IPv6 comes only from nodes (source_ok): one without an address of its own is refused.
            let Some(from) = self
                .state
                .lock()
                .unwrap()
                .ip6_map
                .get(&std::net::Ipv6Addr::from(src))
                .copied()
            else {
                return false;
            };
            let (protocol, port) = ipv6_transport(pkt);
            return ext.allow_inbound(&Inbound {
                from: &from,
                protocol,
                port,
            });
        }
        if pkt.len() < 20 {
            return false;
        }
        let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let from = {
            let st = self.state.lock().unwrap();
            match st.ip_map.get(&src) {
                Some(id) => *id,
                // Internet replies through our exit node: not a node's traffic to us.
                None => return true,
            }
        };
        let ihl = (pkt[0] & 0x0f) as usize * 4;
        let protocol = pkt[9];
        let port = matches!(protocol, 6 | 17)
            .then(|| pkt.get(ihl + 2..ihl + 4).map(|p| u16::from_be_bytes([p[0], p[1]])))
            .flatten();
        ext.allow_inbound(&Inbound {
            from: &from,
            protocol,
            port,
        })
    }

    /// The daemon's side: start, react to new documents, tick.
    pub(super) fn ext_run(self: &Arc<Self>) {
        let Some(ext) = Self::ext() else { return };
        let node = self.clone();
        tokio::task::spawn_blocking(move || ext.start(&node.ext_ctx()));
        let node = self.clone();
        tokio::spawn(async move {
            loop {
                node.ext_notify.notified().await;
                let n = node.clone();
                let _ = tokio::task::spawn_blocking(move || ext.docs_changed(&n.ext_ctx())).await;
            }
        });
        let node = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let n = node.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    ext.tick(&n.ext_ctx());
                    // Its host names may have changed.
                    n.update_hosts();
                })
                .await;
            }
        });
    }
}

/// The transport protocol of an IPv6 packet, past its extension headers, and the destination port
/// for TCP and UDP (None in a later fragment, which has no port).
pub(crate) fn ipv6_transport(pkt: &[u8]) -> (u8, Option<u16>) {
    let mut next = pkt[6];
    let mut at = 40;
    let mut first = true;
    // Hop-by-hop, routing, fragment, destination options; at most a few.
    for _ in 0..8 {
        match next {
            0 | 43 | 60 => {
                let Some(h) = pkt.get(at..at + 2) else { break };
                next = h[0];
                at += (h[1] as usize + 1) * 8;
            }
            44 => {
                let Some(h) = pkt.get(at..at + 4) else { break };
                next = h[0];
                first = u16::from_be_bytes([h[2], h[3]]) >> 3 == 0;
                at += 8;
            }
            _ => break,
        }
    }
    let port = (first && matches!(next, 6 | 17))
        .then(|| pkt.get(at + 2..at + 4).map(|p| u16::from_be_bytes([p[0], p[1]])))
        .flatten();
    (next, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::AuthorizedKey;

    #[test]
    fn ipv6_ports_past_extension_headers() {
        let mut p = vec![0u8; 40];
        p[0] = 0x60;
        p[6] = 6; // TCP
        p.extend_from_slice(&[0x9c, 0x40, 0, 22]);
        assert_eq!(ipv6_transport(&p), (6, Some(22)));
        // Hop-by-hop options (8 bytes), then UDP.
        let mut q = p[..40].to_vec();
        q[6] = 0;
        q.extend_from_slice(&[17, 0, 0, 0, 0, 0, 0, 0, 0x9c, 0x40, 0x1e, 0xbf]);
        assert_eq!(ipv6_transport(&q), (17, Some(7871)));
        // A later fragment has no port.
        let mut f = p[..40].to_vec();
        f[6] = 44;
        f.extend_from_slice(&[6, 0, 0x01, 0x00, 0, 0, 0, 1, 0x9c, 0x40, 0, 22]);
        assert_eq!(ipv6_transport(&f), (6, None));
        assert_eq!(ipv6_transport(&p[..40]), (6, None));
    }

    #[test]
    fn extension_keys_become_safe_authorized_keys_lines() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        let k = |user: &str, options: Vec<&str>, from: Vec<Ipv4Addr>| AuthorizedKey {
            user: user.into(),
            key: key.into(),
            from,
            options: options.into_iter().map(String::from).collect(),
            comment: "booking r1".into(),
        };
        let gw = Ipv4Addr::new(100, 64, 0, 9);
        let access = SshAccess {
            keys: vec![
                k(
                    "jump",
                    vec!["restrict", "port-forwarding", "permitopen=\"dev1.mesh:22\""],
                    vec![gw],
                ),
                k("alice", vec![], vec![gw]),
                k("alice", vec![], vec![]),                                // no source: never
                k("guest", vec!["restrict", "port-forwarding"], vec![]),   // no source but restricted: fine
                k("alice", vec!["command=\"x\"\nssh-rsa AAAA"], vec![gw]), // smuggled line: never
            ],
            only: None,
        };
        assert_eq!(
            Node::ext_key_lines(&access, "jump", |_| None),
            vec![format!(
                "from=\"100.64.0.9\",restrict,port-forwarding,permitopen=\"dev1.mesh:22\" {key} booking_r1\n"
            )]
        );
        assert_eq!(
            Node::ext_key_lines(&access, "alice", |_| None),
            vec![format!("from=\"100.64.0.9\" {key} booking_r1\n")]
        );
        assert!(Node::ext_key_lines(&access, "bob", |_| None).is_empty());
        assert_eq!(
            Node::ext_key_lines(&access, "guest", |_| None),
            vec![format!("restrict,port-forwarding {key} booking_r1\n")]
        );
    }
}
