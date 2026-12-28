//! Managed networks: admins, and admission of new nodes by single-use invites.
//!
//! An open network (no roster) works as before: the network key is membership. Once a network
//! is managed, a node must also be admitted - listed in the roster, or holding a claim on an
//! invite ticket an admin signed. Only admins issue tickets, ban, and change the roster.
//!
//! Claims are only accepted while fresh (shortly after they were made, before the ticket
//! expires). The first member that accepts one countersigns it as a witness, so nodes that were
//! offline at the time accept it later too. A ticket admits at most `uses` nodes: the earliest
//! claims win on every node, so a ticket used twice still only lets one node in.
//!
//! Tickets travel inside every claim, so every member sees them. A ticket is therefore bound to
//! a one-time key whose secret is only in the invite: a claim counts only if that key signed it
//! too (for this node and time), so seeing a ticket is not enough to use it.
//!
//! A roster carries one signature, of an admin of the version before. A node that doesn't have
//! that version - a new one, whose invite names the admins of its time, or one that was away -
//! can't check it when the signer isn't among the admins it knows. So every other admin gives
//! its word for the roster in force (`Endorsement`), and the word of an admin a node knows is as
//! good as that admin's signature.

use super::*;

/// A claim must reach its first member within this time of being made.
const FRESH_MS: u64 = 3600 * 1000;
/// An own admission older than this is made anew when a member finds it too old.
const RENEW_AFTER_MS: u64 = 5 * 60 * 1000;
/// Open network: unconfirmed rosters kept, one per signer.
const MAX_PENDING_ROSTERS: usize = 16;

/// What became of a roster that arrived.
#[derive(PartialEq)]
enum Took {
    Applied,
    /// The one we have.
    Same,
    /// Not ours and not taken: of our version with other content, or a later one that no
    /// admin known here stands for.
    Other,
    No,
}

pub(super) struct Admitted {
    pub msg: ClaimMsg,
    pub claim: Claim,
    pub ticket: Ticket,
}

pub(super) fn witness_bytes(claim: &SignedDoc) -> Vec<u8> {
    let mut v = b"meshvpn witness v1\n".to_vec();
    v.extend_from_slice(claim.data.as_bytes());
    v
}

impl Node {
    /// A node's name if we have its record, else its short id.
    pub(super) fn name_of(&self, st: &State, id: &NodeId) -> String {
        if *id == self.ident.id {
            return st.my_name.clone();
        }
        st.records
            .get(id)
            .map(|r| r.info.name.clone())
            .unwrap_or_else(|| id.short())
    }

    fn used_by(name: &str) -> String {
        format!("this invite has already been used by {name} - ask an admin for a new one")
    }

    /// Tells the nodes whose invite another node used first why their links go, once that
    /// node's record is here (its name), or after a few seconds without it; then closes them.
    pub(super) fn flush_invite_rejects(&self, st: &mut State) {
        let pending = std::mem::take(&mut st.invite_rejects);
        for (l, winner, since) in pending {
            if !st.records.contains_key(&winner) && since.elapsed() < Duration::from_secs(8) {
                st.invite_rejects.push((l, winner, since));
                continue;
            }
            let why = Self::used_by(&self.name_of(st, &winner));
            let _ = l.tx.try_send(frame(T_REJECT, why.as_bytes()));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                l.kill.notify_one();
            });
        }
        // This node's own lost invite: the name once the other node's record is here.
        let named = match &st.rejected {
            Some((by, why)) if by == "the network" => st
                .claims
                .values()
                .map(|a| a.claim.node)
                .find(|n| why.contains(&n.short()) && st.records.contains_key(n)),
            _ => None,
        };
        if let Some(id) = named {
            st.rejected = Some(("the network".into(), Self::used_by(&self.name_of(st, &id))));
        }
    }

    pub(super) fn managed(st: &State) -> bool {
        st.roster.is_some()
    }

    /// May `id` act as admin? In an open network everybody may (as before). A node that joined
    /// with an admin's invite is in a managed network also before the roster is here: until
    /// then only the admins its invite named.
    pub(super) fn is_admin(st: &State, id: &NodeId) -> bool {
        match &st.roster {
            None => !st.invited || (st.trusted_admins.contains(id) && !st.banned.contains_key(id)),
            Some((_, r)) => r.admins.contains(id) && !st.banned.contains_key(id),
        }
    }

    /// Whose signature under a new roster counts here: the admins of the roster we have; before
    /// the first one, those our invite named (or the owner confirmed with `admin trust`).
    fn roster_signer(st: &State, id: &NodeId) -> bool {
        !st.banned.contains_key(id)
            && match &st.roster {
                None => st.trusted_admins.contains(id),
                Some((_, r)) => r.admins.contains(id),
            }
    }

    fn roster_hash(signed: &SignedDoc) -> String {
        blake3::hash(signed.data.as_bytes()).to_hex().to_string()
    }

    /// May `id` be part of the network?
    pub(super) fn admitted(st: &State, id: &NodeId) -> bool {
        if st.banned.contains_key(id) {
            return false;
        }
        match &st.roster {
            None => true,
            Some((_, r)) => {
                r.admins.contains(id)
                    || r.members.contains(id)
                    || st
                        .claims
                        .get(id)
                        .is_some_and(|a| a.ticket.client.as_ref().is_none_or(|c| c.until > now_ms()))
            }
        }
    }

    /// Which of the nodes publishing the same name gets it (the smallest key): a node before a
    /// client (a user's computer never gets a name a node has, online or not); then the one that
    /// has the name (`settle_names`: a node that is online keeps its name, whatever another
    /// publishes); then as `new_holder_rank`.
    pub(super) fn name_rank(
        &self,
        st: &State,
        r: &super::Record,
    ) -> (bool, bool, (bool, u64, std::cmp::Reverse<u64>, NodeId)) {
        let id = r.info.id;
        let holds = st.name_holders.get(&r.info.name) == Some(&id);
        (Self::client_of(st, &id).is_some(), !holds, self.new_holder_rank(st, r))
    }

    /// Who gets a name that nobody has (or whose holder went offline): one online first; in a
    /// managed network then the one admitted first (its admission's time is fixed, unlike its
    /// record's version); then the newest record (a machine set up again gets its name back
    /// from its old identity).
    pub(super) fn new_holder_rank(&self, st: &State, r: &super::Record) -> (bool, u64, std::cmp::Reverse<u64>, NodeId) {
        let id = r.info.id;
        (
            !self.is_online(st, &id),
            Self::admitted_at(st, &id),
            std::cmp::Reverse(r.info.seq),
            id,
        )
    }

    /// When a node was admitted to a managed network (0: from the start; without one: all 0).
    pub(super) fn admitted_at(st: &State, id: &NodeId) -> u64 {
        match &st.roster {
            None => 0,
            Some((_, roster)) if roster.admins.contains(id) || roster.members.contains(id) => 0,
            Some(_) => st.claims.get(id).map_or(u64::MAX, |a| a.claim.at),
        }
    }

    /// `id` is a client (a user's computer, admitted for a time), and whose.
    pub(super) fn client_of<'a>(st: &'a State, id: &NodeId) -> Option<&'a crate::proto::ClientGrant> {
        if let Some((_, r)) = &st.roster
            && (r.admins.contains(id) || r.members.contains(id))
        {
            return None;
        }
        st.claims.get(id).and_then(|a| a.ticket.client.as_ref())
    }

    /// Clients whose time is up: disconnect them; forget their admissions a day later.
    pub(super) fn expire_clients(&self, st: &mut State) {
        let now = now_ms();
        let expired = st
            .claims
            .values()
            .any(|a| a.ticket.client.as_ref().is_some_and(|c| c.until <= now));
        if expired {
            st.claims
                .retain(|_, a| a.ticket.client.as_ref().is_none_or(|c| c.until + 86_400_000 > now));
            self.drop_unadmitted(st);
        }
    }

    /// Accepts a (newer) roster that an admin we already trust signed, or gave its word for
    /// (`Endorsement`). In an open network nobody is trusted yet: a first roster from another
    /// node waits until the owner of this machine confirms its signer (`meshvpn admin trust`),
    /// so no member can make itself the admin of everyone on its own.
    pub(super) fn apply_roster(&self, st: &mut State, signed: SignedDoc) -> bool {
        self.take_roster(st, signed) == Took::Applied
    }

    fn take_roster(&self, st: &mut State, signed: SignedDoc) -> Took {
        let Ok(r) = signed.open::<Roster>(|r| r.issuer) else {
            return Took::No;
        };
        if r.net != self.net || r.admins.is_empty() {
            return Took::No;
        }
        let hash = Self::roster_hash(&signed);
        if let Some((_, cur)) = &st.roster
            && r.version <= cur.version
        {
            return match (r.version == cur.version, hash == st.roster_hash) {
                (true, true) => Took::Same,
                (true, false) => Took::Other,
                _ => Took::No,
            };
        }
        // The first roster may also be our own (admin enable here).
        let own_first = st.roster.is_none() && r.issuer == self.ident.id && r.admins.contains(&r.issuer);
        let trusted = own_first
            || Self::roster_signer(st, &r.issuer)
            || st
                .endorsements
                .values()
                .any(|(_, e)| e.version == r.version && e.roster == hash && Self::roster_signer(st, &e.by));
        if !trusted {
            let managed = st.roster.is_some();
            if !managed && !st.invited {
                self.keep_pending_roster(st, &r, signed);
            } else {
                self.hold_roster(st, r, signed);
            }
            return if managed { Took::Other } else { Took::No };
        }
        info!(
            "network is managed (roster v{}, {} admin(s), {} member(s) from before)",
            r.version,
            r.admins.len(),
            r.members.len()
        );
        let version = r.version;
        st.roster = Some((signed, r));
        st.pending_rosters.clear();
        st.held_rosters.retain(|_, (_, h)| h.version > version);
        st.endorsements
            .retain(|_, (_, e)| e.version > version || (e.version == version && e.roster == hash));
        st.roster_hash = hash;
        st.other_admins.clear();
        Took::Applied
    }

    /// `peer` goes by another list of admins than this node: it sent a roster that isn't ours
    /// and that no admin known here stands for, or it turned this node away as no member.
    /// With one signature under a roster, and admins that can remove each other, a node can't
    /// tell which list is the right one when both changed while it was away: it says so
    /// (`meshvpn status`), and the owner joins the node that is wrong again.
    pub(super) fn note_other_admins(&self, st: &mut State, peer: NodeId) {
        const MAX: usize = 64;
        if !st.other_admins.contains_key(&peer) {
            if st.other_admins.len() >= MAX {
                return;
            }
            warn!(
                "{} has another list of admins than this node",
                self.names(st, &[peer]).join("")
            );
        }
        st.other_admins.insert(peer, Instant::now());
    }

    /// A roster whose signer isn't an admin known here: kept (the newest per signer) until an
    /// admin that is gives its word for it.
    fn hold_roster(&self, st: &mut State, r: Roster, signed: SignedDoc) {
        if st
            .held_rosters
            .get(&r.issuer)
            .is_some_and(|(_, have)| have.version >= r.version)
            || (!st.held_rosters.contains_key(&r.issuer) && st.held_rosters.len() >= MAX_PENDING_ROSTERS)
        {
            return;
        }
        debug!(
            "roster v{} from {} waits: not signed by an admin known here",
            r.version, r.issuer
        );
        st.held_rosters.insert(r.issuer, (signed, r));
    }

    /// An admin's word for a roster: kept when that admin's signature would count here, and it
    /// is for the roster we have or a later one. Returns whether it is new.
    pub(super) fn keep_endorsement(&self, st: &mut State, doc: SignedDoc) -> bool {
        // The signature last: the rest costs nothing.
        let Ok(e) = serde_json::from_str::<Endorsement>(&doc.data) else {
            return false;
        };
        if e.net != self.net || e.roster.len() != 64 || !Self::roster_signer(st, &e.by) {
            return false;
        }
        if let Some((_, cur)) = &st.roster
            && (e.version < cur.version || (e.version == cur.version && e.roster != st.roster_hash))
        {
            return false;
        }
        if st
            .endorsements
            .get(&e.by)
            .is_some_and(|(_, have)| have.version >= e.version)
            || doc.open::<Endorsement>(|e| e.by).is_err()
        {
            return false;
        }
        st.endorsements.insert(e.by, (doc, e));
        true
    }

    /// This node's word for the roster in force, when it is an admin and another one signed it.
    /// Returns the frame for the others when it is new.
    pub(super) fn endorse_roster(&self, st: &mut State) -> Option<Vec<u8>> {
        let me = self.ident.id;
        let (_, r) = st.roster.as_ref()?;
        if r.issuer == me || !r.admins.contains(&me) || st.banned.contains_key(&me) {
            return None;
        }
        if st
            .endorsements
            .get(&me)
            .is_some_and(|(_, e)| e.version == r.version && e.roster == st.roster_hash)
        {
            return None;
        }
        let e = Endorsement {
            net: self.net.clone(),
            version: r.version,
            roster: st.roster_hash.clone(),
            by: me,
        };
        let doc = SignedDoc::sign(&e, &self.ident);
        let f = frame(T_ENDORSE, &serde_json::to_vec(&doc).unwrap());
        st.endorsements.insert(me, (doc, e));
        Some(f)
    }

    /// After the roster changed here: our word for it goes out, and who isn't admitted any
    /// more is disconnected.
    fn roster_changed(&self, st: &mut State) {
        if let Some(f) = self.endorse_roster(st) {
            self.broadcast(st, &f, None);
        }
        self.drop_unadmitted(st);
    }

    fn handle_endorse(&self, from: NodeId, payload: &[u8]) {
        let Ok(doc) = serde_json::from_slice::<SignedDoc>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        if !self.keep_endorsement(&mut st, doc) {
            return;
        }
        self.broadcast(&st, &frame(T_ENDORSE, payload), Some(from));
        // A roster that waited for this word (the lowest version first).
        let mut waiting: Vec<(u32, SignedDoc)> = st
            .held_rosters
            .values()
            .map(|(s, r)| (r.version, s.clone()))
            .chain(st.pending_rosters.values().map(|(s, r, _)| (r.version, s.clone())))
            .collect();
        waiting.sort_by_key(|(v, _)| *v);
        let mut applied = false;
        for (_, s) in waiting {
            if self.apply_roster(&mut st, s.clone()) {
                applied = true;
                self.broadcast(&st, &frame(T_ROSTER, &serde_json::to_vec(&s).unwrap()), None);
            }
        }
        if applied {
            // The word again, after the roster: whoever takes the roster on it needs both.
            self.broadcast(&st, &frame(T_ENDORSE, payload), None);
            self.roster_changed(&mut st);
        }
        drop(st);
        self.save_state();
    }

    /// A roster read back from our own saved state: we accepted it before (its signers may
    /// have changed since, so the chain isn't checked again), only the signature is.
    pub(super) fn restore_roster(&self, st: &mut State, signed: SignedDoc) {
        if let Ok(r) = signed.open::<Roster>(|r| r.issuer)
            && r.net == self.net
            && !r.admins.is_empty()
        {
            st.roster_hash = Self::roster_hash(&signed);
            st.roster = Some((signed, r));
        }
    }

    /// An open network: a roster nobody here confirmed yet. Kept (newest per signer, signers
    /// we know only) for `admin status` and `admin trust`, and passed on once per version.
    fn keep_pending_roster(&self, st: &mut State, r: &Roster, signed: SignedDoc) {
        if !st.records.contains_key(&r.issuer) {
            return;
        }
        if let Some((_, have, _)) = st.pending_rosters.get(&r.issuer)
            && have.version >= r.version
        {
            return;
        }
        if !st.pending_rosters.contains_key(&r.issuer) && st.pending_rosters.len() >= MAX_PENDING_ROSTERS {
            return;
        }
        let forward = st
            .pending_rosters
            .get(&r.issuer)
            .is_none_or(|(_, _, at)| at.elapsed() >= Duration::from_secs(10));
        if !st.pending_rosters.contains_key(&r.issuer) {
            let name = st
                .records
                .get(&r.issuer)
                .map(|x| x.info.name.clone())
                .unwrap_or_default();
            warn!(
                "{name} wants to make this network managed (admins: {}); this node stays open until \
                 you confirm it: sudo meshvpn admin trust {name}",
                self.names(st, &r.admins).join(", ")
            );
        }
        let frame_bytes = frame(T_ROSTER, &serde_json::to_vec(&signed).unwrap());
        st.pending_rosters.insert(r.issuer, (signed, r.clone(), Instant::now()));
        if forward {
            self.broadcast(st, &frame_bytes, None);
        }
    }

    pub(super) fn names(&self, st: &State, ids: &[NodeId]) -> Vec<String> {
        ids.iter()
            .map(|id| {
                if *id == self.ident.id {
                    st.my_name.clone()
                } else {
                    st.records.get(id).map_or_else(|| id.short(), |r| r.info.name.clone())
                }
            })
            .collect()
    }

    /// `meshvpn admin trust <node>`: open network, the owner of this machine accepts that node
    /// as admin. Its roster (if here already) applies now, a later one when it arrives.
    pub fn admin_trust(&self, who: &str) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        if Self::managed(&st) {
            bail!("this network is managed already (see meshvpn admin status)");
        }
        let (id, name) = self.resolve_node(&st, who)?;
        if !st.trusted_admins.contains(&id) {
            st.trusted_admins.push(id);
            let mut cfg = Config::load(&self.dir)?;
            if !cfg.trusted_admins.contains(&id) {
                cfg.trusted_admins.push(id);
            }
            cfg.save(&self.dir)?;
        }
        let mut pending: Vec<SignedDoc> = {
            let mut v: Vec<(u32, SignedDoc)> = st
                .pending_rosters
                .values()
                .map(|(s, r, _)| (r.version, s.clone()))
                .chain(st.held_rosters.values().map(|(s, r)| (r.version, s.clone())))
                .collect();
            v.sort_by_key(|(v, _)| *v);
            v.into_iter().map(|(_, s)| s).collect()
        };
        let mut applied = false;
        for s in pending.drain(..) {
            if self.apply_roster(&mut st, s.clone()) {
                applied = true;
                self.broadcast(&st, &frame(T_ROSTER, &serde_json::to_vec(&s).unwrap()), None);
            }
        }
        if !applied {
            return Ok(format!(
                "{name} is trusted as admin here; this node becomes managed when its roster arrives \
                 (sudo meshvpn admin enable on {name})"
            ));
        }
        self.roster_changed(&mut st);
        let admins = st
            .roster
            .as_ref()
            .map(|(_, r)| self.names(&st, &r.admins))
            .unwrap_or_default();
        drop(st);
        self.save_state();
        Ok(format!(
            "the network is managed here now, admins: {}",
            admins.join(", ")
        ))
    }

    fn handle_roster(&self, from: NodeId, payload: &[u8]) {
        let Ok(signed) = serde_json::from_slice::<SignedDoc>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        match self.take_roster(&mut st, signed.clone()) {
            Took::Applied => {
                self.broadcast(&st, &frame(T_ROSTER, &serde_json::to_vec(&signed).unwrap()), Some(from));
                self.roster_changed(&mut st);
                drop(st);
                self.save_state();
            }
            Took::Other => self.note_other_admins(&mut st, from),
            Took::Same => {
                st.other_admins.remove(&from);
            }
            Took::No => {}
        }
    }

    /// Checks a claim; on success it is recorded (with our witness if it is fresh) and
    /// returned for flooding. Errors say why a node can't join.
    pub(super) fn accept_claim(&self, st: &mut State, msg: ClaimMsg) -> Result<Option<ClaimMsg>> {
        // A claim we took already costs no signature checks (anyone could resend one). Only
        // taken ones: a claim refused now (its admin's roster not here yet) may be fine later.
        let digest = *blake3::hash(&serde_json::to_vec(&msg.claim).unwrap_or_default()).as_bytes();
        if st.claims_seen.contains(&digest) {
            return Ok(None);
        }
        let res = self.check_claim(st, msg);
        if res.is_ok() {
            if st.claims_seen.len() >= 4096 {
                st.claims_seen.clear();
            }
            st.claims_seen.insert(digest);
        }
        res
    }

    fn check_claim(&self, st: &mut State, msg: ClaimMsg) -> Result<Option<ClaimMsg>> {
        let claim = msg.claim.open::<Claim>(|c| c.node)?;
        let ticket = claim.ticket.open::<Ticket>(|t| t.issuer)?;
        if claim.net != self.net || ticket.net != self.net {
            bail!("invite of another network");
        }
        if !Self::is_admin(st, &ticket.issuer) {
            bail!("the invite was not issued by an admin");
        }
        if st.banned.contains_key(&claim.node) {
            bail!("banned");
        }
        // A bound ticket: only who has the invite can claim it (members see the ticket itself).
        if let Some(key) = &ticket.key {
            let msg = Claim::proof_bytes(&ticket.net, &ticket.id, &claim.node, claim.at);
            let ok = claim
                .proof
                .as_deref()
                .and_then(|p| crate::keys::unb64(p).ok())
                .is_some_and(|s| crate::keys::verify(key, &msg, &s).is_ok());
            if !ok {
                bail!("the admission doesn't prove it holds the invite (update meshvpn on the new node)");
            }
        }
        if let Some(a) = st.claims.get(&claim.node)
            && a.claim.ticket.data == claim.ticket.data
        {
            return Ok(None); // known
        }
        // A client renews with a new ticket; an older admission arriving late changes nothing.
        if let Some(a) = st.claims.get(&claim.node) {
            let until = |t: &Ticket| t.client.as_ref().map_or(u64::MAX, |c| c.until);
            if until(&a.ticket) >= until(&ticket) {
                return Ok(None);
            }
        }
        if ticket.client.as_ref().is_some_and(|c| c.until <= now_ms()) {
            bail!("this client's time is up - ask an admin for a new invite");
        }
        // Fresh (made recently, before the ticket expired) - or vouched for by a member that
        // saw it fresh.
        let now = now_ms();
        // Never after the ticket expired, never in the future - also when vouched for (the
        // node making the claim chooses its time).
        if claim.at > ticket.expires {
            bail!("the invite has expired - ask an admin for a new one");
        }
        if claim.at > now + FRESH_MS {
            bail!("the admission is dated in the future");
        }
        let fresh = now.saturating_sub(claim.at) < FRESH_MS;
        let mut msg = msg;
        // Members see the tickets in the claims they pass on, so a member's word counts only
        // while the ticket is still valid, and a client's never; an admin's always.
        let witnessed = msg.witness.as_ref().is_some_and(|(w, sig)| {
            let trusted = Self::admitted(st, w)
                && (Self::is_admin(st, w) || (Self::client_of(st, w).is_none() && ticket.expires > now));
            trusted
                && *w != claim.node
                && crate::keys::unb64(sig)
                    .ok()
                    .is_some_and(|s| crate::keys::verify(w, &witness_bytes(&msg.claim), &s).is_ok())
        });
        if !witnessed && !fresh {
            bail!("the admission is too old and nobody vouched for it - ask an admin for a new invite");
        }
        // Single use: the earliest `uses` claims on a ticket win, everywhere alike.
        let mut rivals: Vec<(u64, NodeId)> = st
            .claims
            .values()
            .filter(|a| a.ticket.id == ticket.id)
            .map(|a| (a.claim.at, a.claim.node))
            .collect();
        // Our own admission with the same invite, which isn't among the others' (so this node
        // notices itself when another node used the invite first).
        if !st.claims.contains_key(&self.ident.id)
            && claim.node != self.ident.id
            && let Some(mine) = st
                .my_claim
                .as_ref()
                .and_then(|m| m.claim.open::<Claim>(|c| c.node).ok())
            && mine.node == self.ident.id
            && mine
                .ticket
                .open::<Ticket>(|t| t.issuer)
                .is_ok_and(|t| t.id == ticket.id)
        {
            rivals.push((mine.at, mine.node));
        }
        rivals.push((claim.at, claim.node));
        rivals.sort();
        let winners: Vec<NodeId> = rivals
            .iter()
            .take(ticket.uses.max(1) as usize)
            .map(|(_, n)| *n)
            .collect();
        let used = |st: &State, by: &[NodeId]| {
            let names: Vec<String> = by
                .iter()
                .filter(|n| **n != claim.node)
                .map(|n| self.name_of(st, n))
                .collect();
            if names.is_empty() {
                "this invite has already been used - ask an admin for a new one".to_string()
            } else {
                format!(
                    "this invite has already been used by {} - ask an admin for a new one",
                    names.join(", ")
                )
            }
        };
        if !winners.contains(&claim.node) {
            bail!("{}", used(st, &winners));
        }
        // A late claim (only vouched for) never pushes out a node already admitted with the
        // same invite: its time is the claimer's word. Nor does one that no member has taken
        // yet: whoever has a copy of a used invite could date it back. One a member took (while
        // the two were apart, or both joined at once) counts by its time, everywhere alike.
        if (!fresh || !witnessed) && rivals.len() > ticket.uses.max(1) as usize {
            let others: Vec<NodeId> = rivals.iter().map(|(_, n)| *n).collect();
            bail!("{}", used(st, &others));
        }
        if fresh && !witnessed {
            let sig = crate::keys::b64(&self.ident.sign(&witness_bytes(&msg.claim)));
            msg.witness = Some((self.ident.id, sig));
        }
        for (_, loser) in rivals.iter().skip(ticket.uses.max(1) as usize) {
            let name = self.name_of(st, loser);
            warn!(
                "{name} ({loser}) used an invite that {} used first - dropping it",
                self.name_of(st, &claim.node)
            );
            // Gone for good: sent again, its admission must be checked again (and refused).
            if let Some(a) = st.claims.remove(loser) {
                st.claims_seen
                    .remove(blake3::hash(&serde_json::to_vec(&a.msg.claim).unwrap_or_default()).as_bytes());
            }
            if *loser == self.ident.id {
                st.my_invite_lost = true;
                // This node lost: say so in status, while links to members that haven't heard
                // of the other node yet are still up.
                st.rejected = Some(("the network".into(), Self::used_by(&self.name_of(st, &claim.node))));
            } else {
                st.invite_lost.insert(*loser, claim.node);
            }
        }
        info!("admitted {} with an invite from {}", claim.node, ticket.issuer);
        st.claims.insert(
            claim.node,
            Admitted {
                msg: msg.clone(),
                claim,
                ticket,
            },
        );
        Ok(Some(msg))
    }

    fn handle_claim(&self, from: NodeId, payload: &[u8]) {
        let Ok(msg) = serde_json::from_slice::<ClaimMsg>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        match self.accept_claim(&mut st, msg) {
            Ok(Some(m)) => {
                self.broadcast(&st, &frame(T_CLAIM, &serde_json::to_vec(&m).unwrap()), Some(from));
                self.drop_unadmitted(&mut st);
            }
            Ok(None) => {}
            Err(e) => debug!("ignoring admission: {e:#}"),
        }
    }

    /// Links and records of nodes that are not (or no longer) admitted.
    fn drop_unadmitted(&self, st: &mut State) {
        if !Self::managed(st) {
            return;
        }
        let out: Vec<NodeId> = st
            .links
            .keys()
            .chain(st.records.keys())
            .filter(|id| !Self::admitted(st, id))
            .copied()
            .collect();
        for id in out {
            if let Some(l) = st.links.remove(&id) {
                // A node whose invite another one used first is told so, by name, before it goes.
                match st.invite_lost.remove(&id) {
                    Some(winner) => st.invite_rejects.push((l, winner, Instant::now())),
                    None => l.kill.notify_one(),
                }
            }
            if let Some(r) = st.records.remove(&id) {
                warn!(
                    "{} ({id}) is not admitted to this managed network - disconnected",
                    r.info.name
                );
            }
        }
        self.rebuild(st);
    }

    pub(super) fn admin_frames(&self, st: &State) -> Vec<Vec<u8>> {
        let mut f = vec![];
        if let Some((r, cur)) = &st.roster {
            // The admins' words before and after the roster: a node that knows one of them takes
            // the roster on it, and the words of the others count once it has the roster.
            let words: Vec<Vec<u8>> = st
                .endorsements
                .values()
                .filter(|(_, e)| e.version == cur.version && e.roster == st.roster_hash)
                .map(|(d, _)| frame(T_ENDORSE, &serde_json::to_vec(d).unwrap()))
                .collect();
            f.extend(words.iter().cloned());
            f.push(frame(T_ROSTER, &serde_json::to_vec(r).unwrap()));
            f.extend(words);
        }
        for a in st.claims.values() {
            f.push(frame(T_CLAIM, &serde_json::to_vec(&a.msg).unwrap()));
        }
        f
    }

    /// Our own admission, made from the invite's ticket the first time we start.
    pub(super) fn own_claim(&self) -> Option<ClaimMsg> {
        if let Some(c) = &self.cfg.claim {
            return Some(c.clone());
        }
        let ticket = self.cfg.ticket.clone()?;
        let mut at = now_ms();
        // Tests: an admission that no member saw in its first hour.
        if std::env::var_os("MESHVPN_TEST_STALE_CLAIM").is_some() {
            at = at.saturating_sub(2 * FRESH_MS);
        }
        let claim = self.make_claim_at(ticket, self.cfg.ticket_key.as_deref(), at);
        let msg = ClaimMsg {
            claim: SignedDoc::sign(&claim, &self.ident),
            witness: None,
        };
        let res = (|| -> Result<()> {
            let mut cfg = Config::load(&self.dir)?;
            cfg.claim = Some(msg.clone());
            cfg.save(&self.dir)
        })();
        if let Err(e) = res {
            warn!("saving the admission: {e:#}");
        }
        Some(msg)
    }

    /// A member turned us away because our admission is too old and nobody vouched for it (no
    /// member saw it within `FRESH_MS`, e.g. the node reached none in its first hour): a new one
    /// from the same invite while that is valid - as joining with it again would make.
    pub(super) fn renew_stale_claim(&self, st: &mut State) {
        let now = now_ms();
        let recent = st
            .my_claim
            .as_ref()
            .and_then(|m| m.claim.open::<Claim>(|c| c.node).ok())
            .is_some_and(|c| now.saturating_sub(c.at) < RENEW_AFTER_MS);
        if recent {
            return;
        }
        let res = (|| -> Result<Option<ClaimMsg>> {
            let mut cfg = Config::load(&self.dir)?;
            let Some(ticket) = cfg.ticket.clone() else {
                return Ok(None);
            };
            let t = ticket.open::<Ticket>(|t| t.issuer)?;
            if t.net != self.net || t.expires <= now {
                return Ok(None);
            }
            let claim = self.make_claim(ticket, cfg.ticket_key.as_deref());
            let msg = ClaimMsg {
                claim: SignedDoc::sign(&claim, &self.ident),
                witness: None,
            };
            cfg.claim = Some(msg.clone());
            cfg.save(&self.dir)?;
            Ok(Some(msg))
        })();
        match res {
            Ok(Some(msg)) => {
                info!("the admission was too old for the members: made a new one from the invite");
                st.my_claim = Some(msg);
            }
            Ok(None) => warn!("the admission is too old and the invite has expired - ask an admin for a new invite"),
            Err(e) => warn!("renewing the admission: {e:#}"),
        }
    }

    /// Our claim on `ticket`, with the proof from the invite's one-time key if it is bound.
    fn make_claim(&self, ticket: SignedDoc, ticket_key: Option<&str>) -> Claim {
        self.make_claim_at(ticket, ticket_key, now_ms())
    }

    pub(super) fn make_claim_at(&self, ticket: SignedDoc, ticket_key: Option<&str>, at: u64) -> Claim {
        let proof = ticket
            .open::<Ticket>(|t| t.issuer)
            .ok()
            .filter(|t| t.key.is_some())
            .zip(ticket_key)
            .and_then(|(t, secret)| {
                let msg = Claim::proof_bytes(&t.net, &t.id, &self.ident.id, at);
                crate::keys::sign_one_time(secret, &msg).ok()
            })
            .map(|s| crate::keys::b64(&s));
        Claim {
            net: self.net.clone(),
            ticket,
            node: self.ident.id,
            at,
            proof,
        }
    }

    // ----------------------------------------------------------------------------- commands

    pub(super) fn publish_roster(&self, st: &mut State, admins: Vec<NodeId>, members: Vec<NodeId>) -> Result<()> {
        let version = st.roster.as_ref().map_or(1, |(_, r)| r.version + 1);
        let roster = Roster {
            net: self.net.clone(),
            version,
            admins,
            members,
            issuer: self.ident.id,
            at: now_ms(),
        };
        let signed = SignedDoc::sign(&roster, &self.ident);
        if !self.apply_roster(st, signed.clone()) {
            bail!("could not apply the new roster");
        }
        self.broadcast(st, &frame(T_ROSTER, &serde_json::to_vec(&signed).unwrap()), None);
        Ok(())
    }

    /// Every node admitted now (to keep them when the roster changes). Not the clients: they
    /// are members by their tickets, until those say - in the roster they would stay for good.
    pub(super) fn current_members(&self, st: &State) -> Vec<NodeId> {
        let node = |id: &NodeId| Self::client_of(st, id).is_none();
        let mut m: Vec<NodeId> = st
            .records
            .keys()
            .copied()
            .filter(|id| Self::admitted(st, id) && node(id))
            .collect();
        if let Some((_, r)) = &st.roster {
            m.extend(r.members.iter().copied());
        }
        m.extend(st.claims.keys().copied().filter(|id| node(id)));
        m.push(self.ident.id);
        m.retain(|id| !st.banned.contains_key(id));
        m.sort();
        m.dedup();
        m
    }

    /// `meshvpn admin enable`: this node becomes the first admin; everybody known stays in.
    pub fn admin_enable(&self) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        if Self::managed(&st) {
            bail!("this network is already managed (see meshvpn admin status)");
        }
        if st.invited {
            bail!(
                "this node joined with an admin's invite: the network is managed, its list of admins has \
                 not arrived here yet (see meshvpn admin status)"
            );
        }
        let members = self.current_members(&st);
        let n = members.len();
        self.publish_roster(&mut st, vec![self.ident.id], members)?;
        drop(st);
        self.save_state();
        Ok(format!(
            "the network is now managed: {} is its admin, the {n} node(s) known now stay members. \
             New nodes need an invite from an admin (meshvpn invite), and only admins can ban.\n\
             Each other node applies this once its owner confirms it there: sudo meshvpn admin trust {}\n\
             (nodes older than 0.32.1 apply it right away)",
            self.cfg.name, self.cfg.name
        ))
    }

    pub(super) fn resolve_node(&self, st: &State, who: &str) -> Result<(NodeId, String)> {
        let w = who.trim().to_lowercase();
        if w == st.my_name || (w.len() >= 4 && self.ident.id.hex().starts_with(&w)) {
            return Ok((self.ident.id, st.my_name.clone()));
        }
        let mut m: Vec<&Record> = st
            .records
            .values()
            .filter(|r| r.info.name == w || (w.len() >= 4 && r.info.id.hex().starts_with(&w)))
            .collect();
        Self::one_node(&m, &w)?;
        m.sort_by_key(|r| self.name_rank(st, r));
        m.first()
            .map(|r| (r.info.id, r.info.name.clone()))
            .ok_or_else(|| anyhow!("no node named {w:?} (see meshvpn status)"))
    }

    /// Several nodes go by this name: a decision about one (admin, exit) needs its id - not
    /// whichever took the name last.
    pub(super) fn one_node(found: &[&Record], name: &str) -> Result<()> {
        if found.len() > 1 {
            let ids: Vec<String> = found.iter().map(|r| r.info.id.short()).collect();
            bail!(
                "{} nodes are called {name}: give the id instead (one of {})",
                found.len(),
                ids.join(", ")
            );
        }
        Ok(())
    }

    /// `meshvpn admin add/rm <node>`.
    pub fn admin_change(&self, who: &str, add: bool) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        let Some((_, roster)) = st.roster.clone() else {
            bail!("this network is not managed yet - start with: sudo meshvpn admin enable");
        };
        if !Self::is_admin(&st, &self.ident.id) {
            bail!("only admins can change the admins");
        }
        let (id, name) = self.resolve_node(&st, who)?;
        let mut admins = roster.admins.clone();
        if add {
            if admins.contains(&id) {
                bail!("{name} is already an admin");
            }
            admins.push(id);
        } else {
            if !admins.contains(&id) {
                bail!("{name} is not an admin");
            }
            admins.retain(|a| *a != id);
            if admins.is_empty() {
                bail!("{name} is the last admin - add another one first");
            }
        }
        let members = self.current_members(&st);
        self.publish_roster(&mut st, admins, members)?;
        drop(st);
        self.save_state();
        Ok(format!(
            "{name} {} admin",
            if add { "is now an" } else { "is no longer an" }
        ))
    }

    pub fn admin_status(&self) -> serde_json::Value {
        let st = self.state.lock().unwrap();
        let name = |id: &NodeId| {
            if *id == self.ident.id {
                st.my_name.clone()
            } else {
                st.records
                    .get(id)
                    .map(|r| r.info.name.clone())
                    .unwrap_or_else(|| id.short())
            }
        };
        match &st.roster {
            None if st.invited => serde_json::json!({
                "managed": true,
                "version": 0,
                "waiting_for_roster": true,
                "admins": st.trusted_admins.iter().map(name).collect::<Vec<_>>(),
                "this_node_is_admin": false,
                "members_from_before": 0,
                "admitted_by_invite": [],
            }),
            None => serde_json::json!({
                "managed": false,
                "note": "open network: everybody with the network key is a member and may invite and ban",
                "waiting": st.pending_rosters.values().map(|(_, r, _)| serde_json::json!({
                    "from": name(&r.issuer), "admins": r.admins.iter().map(name).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }),
            Some((_, r)) => serde_json::json!({
                "managed": true,
                "version": r.version,
                "admins": r.admins.iter().map(name).collect::<Vec<_>>(),
                "this_node_is_admin": Self::is_admin(&st, &self.ident.id),
                "members_from_before": r.members.len(),
                "admitted_by_invite": st.claims.values().map(|a| serde_json::json!({
                    "node": name(&a.claim.node), "invited_by": name(&a.ticket.issuer),
                })).collect::<Vec<_>>(),
            }),
        }
    }

    /// `meshvpn invite` in a managed network: a ticket signed by this (admin) node; with
    /// `client`, for a user's computer that is a member for a time only.
    pub fn issue_ticket(
        &self,
        uses: u32,
        valid_ms: u64,
        client: Option<crate::proto::ClientGrant>,
        bind: Option<NodeId>,
    ) -> Result<(Option<SignedDoc>, Vec<NodeId>)> {
        let st = self.state.lock().unwrap();
        let Some((_, roster)) = &st.roster else {
            return Ok((None, vec![]));
        };
        if !Self::is_admin(&st, &self.ident.id) {
            let admins: Vec<String> = roster
                .admins
                .iter()
                .map(|a| st.records.get(a).map(|r| r.info.name.clone()).unwrap_or(a.short()))
                .collect();
            bail!("only admins can invite in this network - ask {}", admins.join(" or "));
        }
        let mut id = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut id);
        let ticket = Ticket {
            net: self.net.clone(),
            id: id.iter().map(|b| format!("{b:02x}")).collect(),
            expires: now_ms() + valid_ms,
            uses: uses.max(1),
            issuer: self.ident.id,
            client,
            key: bind,
        };
        Ok((Some(SignedDoc::sign(&ticket, &self.ident)), roster.admins.clone()))
    }

    /// A new admission for this node from `ticket` (a client renewing its time): saved,
    /// accepted here and sent to everyone.
    pub fn readmit(&self, ticket: SignedDoc, ticket_key: Option<String>) -> Result<String> {
        let t = ticket.open::<Ticket>(|t| t.issuer)?;
        if t.net != self.net {
            bail!("this invite is for another network");
        }
        let claim = self.make_claim(ticket, ticket_key.as_deref());
        let msg = ClaimMsg {
            claim: SignedDoc::sign(&claim, &self.ident),
            witness: None,
        };
        let mut cfg = Config::load(&self.dir)?;
        cfg.ticket = Some(claim.ticket.clone());
        cfg.ticket_key = ticket_key;
        cfg.claim = Some(msg.clone());
        cfg.save(&self.dir)?;
        let mut st = self.state.lock().unwrap();
        // Every connection from now on shows the new admission (not only the links up now: a
        // node that was turned away has none).
        st.my_claim = Some(msg.clone());
        if let Some(m) = self.accept_claim(&mut st, msg)? {
            self.broadcast(&st, &frame(T_CLAIM, &serde_json::to_vec(&m).unwrap()), None);
            // The others dropped our record while we weren't admitted, and a copy that came
            // before the admission was refused: send it again, after the admission on each link.
            self.announce(&mut st);
        }
        Ok(match &t.client {
            Some(c) => format!(
                "admitted as {}'s client until {}",
                c.user,
                crate::node::fmt_time(c.until)
            ),
            None => "admitted".into(),
        })
    }

    pub(super) fn dispatch_admin(&self, kind: u8, peer: NodeId, payload: &[u8]) -> bool {
        match kind {
            T_ROSTER => self.handle_roster(peer, payload),
            T_ENDORSE => self.handle_endorse(peer, payload),
            T_CLAIM => self.handle_claim(peer, payload),
            _ => return false,
        }
        true
    }
}
