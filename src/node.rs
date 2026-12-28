//! The mesh daemon: links, gossip, routing and the packet path between TUN and peers.

use anyhow::{Context, Result, anyhow, bail};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::config::{Config, SavedState, Userspace};
use crate::keys::{IP_CANDIDATES, Identity, NodeId, OVERLAY_NETMASK, overlay_ip_at, overlay_ip6};
use crate::link::{self, Cipher, LinkReader, LinkWriter};
use crate::proto::*;

mod admin;
mod exit;
pub(crate) use exit::clear_exit_routes;
mod ext;
mod gpu;
mod join;
mod lan;
pub use lan::LanStatus;
mod nostr;
mod punch;
mod rendezvous;
mod replay;
mod udp;
#[cfg(target_os = "linux")]
mod volumes;
pub mod why;

/// Where IP packets for this node go: the kernel, or the TCP/IP stack in this process.
enum PacketIo {
    Tun(Arc<tun::AsyncDevice>),
    Userspace(crate::userspace::StackTx),
    /// An app (iOS's Packet Tunnel extension): it hands us the system's IP packets
    /// (`packet_from_app`), we hand it the mesh's through this callback.
    App(AppSink),
}

/// Where an app takes the IP packets for its system.
pub type AppSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// meshvpn inside an app instead of as its own process (`crate::mobile`).
pub struct Embedded {
    pub sink: AppSink,
    /// Ends `run_with`.
    pub stop: Arc<Notify>,
    /// Gets the node once it runs.
    pub started: tokio::sync::oneshot::Sender<Arc<Node>>,
}

/// The address an app's system sends its DNS queries for mesh names to (answered by
/// `answer_dns`, never sent on).
pub const APP_DNS: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 100);

const OVERLAY_PREFIX: u8 = 10;

const TICK: Duration = Duration::from_secs(10);

/// How often the local users' SSH keys are looked at.
const SSH_KEYS_EVERY: Duration = Duration::from_secs(3);
const REANNOUNCE: Duration = Duration::from_secs(30);
/// Our record again this often when every node takes details apart: it changes rarely by
/// then, and their digests (`T_DIGEST2`) say who is alive.
const HEARTBEAT: Duration = Duration::from_secs(300);
/// A node we have not heard a fresh record from within this window is offline.
const ONLINE_WINDOW: Duration = Duration::from_secs(95);
/// Details (load, memory, round trips) are signed anew at least this often, and more often
/// only when something others act on changed (see `update_details`).
const DETAILS_EVERY: Duration = Duration::from_secs(300);
/// Links that are silent this long are dead (we ping every TICK).
const LINK_TIMEOUT: Duration = Duration::from_secs(45);
/// Links to and from a phone (`NodeInfo::quiet`): it pings this often, the other side not at
/// all, and the link ends after this long without anything. Carriers keep a TCP connection
/// through their NAT for minutes.
const QUIET_PING_TICKS: u64 = 12;
const QUIET_LINK_TIMEOUT: Duration = Duration::from_secs(300);
/// Nodes a phone keeps a link to.
const PHONE_ANCHORS: usize = 2;
/// The most test data one measurement sends to each node, and for how long at most.
pub const MAX_MEASURE_BYTES: u64 = 64 << 20;
const MAX_MEASURE_TIME: Duration = Duration::from_secs(3);
/// The most nodes one measurement sends test data to.
pub const MAX_MEASURE_NODES: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Addresses of one node's record dialed at most (records may name up to 32): a member can't
/// make every node connect to a long list of somebody else's addresses.
const DIAL_PER_NODE: usize = 8;
/// An address from a record that answered but isn't one of our nodes (no handshake with the
/// network key): not dialed again for this long, whichever records name it.
const NOT_A_NODE_BACKOFF: Duration = Duration::from_secs(1800);
const NOT_A_NODE: &str = "not a node of this network";
/// Addresses with a backoff remembered at most.
const MAX_ADDR_BACKOFF: usize = 4096;
/// Forget nodes we have not heard of for a week.
const FORGET_AFTER_MS: u64 = 7 * 24 * 3600 * 1000;
/// Gossip messages stay well below the 64 KB link frame limit.
const GOSSIP_BYTES: usize = 48 * 1024;
/// Forgotten nodes we keep a tombstone of, at most (each goes to every new link).
const MAX_FORGOTTEN: usize = 4096;
/// New versions of one node's record (or its details) that are taken at once, and per second
/// after that.
const RECORD_BURST: f32 = 5.0;
const RECORD_RATE: f32 = 1.0;
/// Links a new record is passed on to, besides older nodes (which get every record from
/// everyone). Digests (`DIGEST_EVERY`) catch what this misses.
const FANOUT: usize = 4;
/// A link's digests are answered at most this often: an answer can be all records (to an empty
/// digest), so a peer sending digests in a loop would keep us sending them.
const DIGEST_REPLY_GAP: Duration = Duration::from_secs(4);
/// A digest to one random neighbor this often.
const DIGEST_EVERY: Duration = Duration::from_secs(10);
/// Gossip waits for nothing: when this many frames are queued for a link (a slow or stuck
/// peer), records for it are dropped, and the next digest sends what it still needs.
const GOSSIP_QUEUE: usize = 64;
/// Digests leave out records signed in the last seconds: forwarding is still delivering them,
/// and sending them again would only double the traffic. (A record's seq is its signing time.)
const DIGEST_GRACE_MS: u64 = 5_000;
/// A record names at most this many of the links to nodes others can dial (links to nodes
/// nobody can dial are always named: the others reach those only through us). Enough for relay
/// routes; a record listing all links of a big mesh would grow with every node.
const NEIGHBORS_MAX: usize = 32;
/// How often GitHub is asked for a new release (plus up to a sixth more, at random).
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// After an automatic update failed (GitHub out of reach): the next try.
const AUTO_UPDATE_RETRY: Duration = Duration::from_secs(30 * 60);
/// Automatic updates are tried at most this often, also when other nodes run newer versions.
const AUTO_UPDATE_MIN_GAP: Duration = Duration::from_secs(10 * 60);
/// The path of a node others hear from but this one can't reach: no direct path, and no
/// node with a path to it that this node reaches.
pub const NO_ROUTE: &str = "no route from here (others see it)";
/// In a big network, a changed list of UDP neighbors is announced at most this often (paths
/// open and close with traffic there).
const UDP_NEIGHBORS_GAP: Duration = Duration::from_secs(60);
/// A link coming up or going down re-announces the record at most this often (while a big
/// mesh forms, every node gets hundreds of links within seconds).
const LINK_ANNOUNCE_GAP: Duration = Duration::from_secs(2);
/// GPU reservations are announced at once, this many in a row (one more every
/// `LINK_ANNOUNCE_GAP`).
const LEASE_BURST: u32 = 10;
/// An offline node whose name is now used by a newer, online node (typically the same machine
/// set up again) is forgotten automatically after this long.
const AUTO_FORGET_AFTER: Duration = Duration::from_secs(600);
/// Networks of up to this many nodes keep a link to every node. In bigger ones each node keeps
/// links to `RING_LINKS` + `RANDOM_LINKS` nodes (`structural`) and to the ones it talks to;
/// everything else goes through those as relays until a direct path is up.
const FULL_MESH_MAX: usize = 32;
/// Links to the nearest nodes by id on each side: keeps the network connected.
const RING_LINKS: usize = 2;
/// Links to nodes others can dial, picked by a hash of the pair: short paths across.
const RANDOM_LINKS: usize = 4;
/// A link or UDP path nobody sent a packet over for this long is closed (big networks only).
const IDLE_CLOSE: Duration = Duration::from_secs(300);
/// A link no rule wants any more is closed after this long (a ring changes as nodes come and go).
const UNWANTED_GRACE: Duration = Duration::from_secs(60);

/// The limits of links on demand: `FULL_MESH_MAX`, `RING_LINKS`, `RANDOM_LINKS`, `IDLE_CLOSE`
/// and `UNWANTED_GRACE`, or for tests `MESHVPN_TEST_ON_DEMAND=<max>,<ring>,<random>,<idle s>`
/// (then the grace is the idle time too).
struct OnDemand {
    max: usize,
    ring: usize,
    random: usize,
    idle: Duration,
    grace: Duration,
}

fn on_demand_limits() -> &'static OnDemand {
    static V: std::sync::OnceLock<OnDemand> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        let test: Option<Vec<u64>> = std::env::var("MESHVPN_TEST_ON_DEMAND")
            .ok()
            .and_then(|v| v.split(',').map(|x| x.trim().parse().ok()).collect());
        match test.as_deref() {
            Some(&[max, ring, random, idle]) => OnDemand {
                max: max as usize,
                ring: ring as usize,
                random: random as usize,
                idle: Duration::from_secs(idle),
                grace: Duration::from_secs(idle),
            },
            _ => OnDemand {
                max: FULL_MESH_MAX,
                ring: RING_LINKS,
                random: RANDOM_LINKS,
                idle: IDLE_CLOSE,
                grace: UNWANTED_GRACE,
            },
        }
    })
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// "2026-11-03 14:05 UTC".
pub(crate) fn fmt_time(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
}

/// Other interfaces holding addresses in our overlay range. Their routes and firewall rules
/// win over ours: e.g. Tailscale drops every packet from 100.64.0.0/10 not arriving on
/// tailscale0, which silently breaks all incoming mesh traffic.
pub fn range_conflicts(dir: &std::path::Path, own_iface: &str) -> Vec<String> {
    let mut out = vec![];
    // This machine's other networks: set up to share the range (see networks.rs).
    // By name, and by address too: macOS names the interfaces itself (utunN).
    let cfgs: Vec<Config> = crate::networks::all(&crate::networks::base(dir))
        .iter()
        .filter_map(|(_, d)| Config::load(d).ok())
        .collect();
    let ours: Vec<&str> = cfgs.iter().map(|c| c.interface.as_str()).collect();
    let our_ips: Vec<Ipv4Addr> = cfgs
        .iter()
        .filter_map(|c| Identity::from_config(c).ok())
        .flat_map(|i| (0..IP_CANDIDATES).map(move |k| overlay_ip_at(&i.id, k)))
        .collect();
    for (name, ip, _) in crate::sys::ipv4_interfaces() {
        if name == own_iface || ours.contains(&name.as_str()) || our_ips.contains(&ip) || !is_overlay(IpAddr::V4(ip)) {
            continue;
        }
        let hint = if name.starts_with("tailscale") {
            " - Tailscale's firewall drops all mesh traffic arriving on other interfaces; \
             uninstall Tailscale (or run `sudo tailscale down`) on this machine"
        } else {
            " - traffic to or from mesh IPs may be dropped or misrouted"
        };
        out.push(format!(
            "interface {name} ({ip}) uses the same address range as meshvpn (100.64.0.0/10){hint}"
        ));
    }
    out
}

/// Tokens left in a bucket of `RECORD_BURST`, refilled at `RECORD_RATE` per second.
fn tokens(map: &HashMap<NodeId, (f32, Instant)>, id: &NodeId) -> f32 {
    map.get(id).map_or(RECORD_BURST, |(t, at)| {
        (t + at.elapsed().as_secs_f32() * RECORD_RATE).min(RECORD_BURST)
    })
}

/// A hash both ends of a pair compute the same.
fn pair_hash(x: &NodeId, y: &NodeId) -> [u8; 32] {
    let (a, b) = if x < y { (x, y) } else { (y, x) };
    let mut h = blake3::Hasher::new();
    h.update(&a.0);
    h.update(&b.0);
    *h.finalize().as_bytes()
}

pub(crate) fn is_overlay(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => u32::from(v4) & u32::from(OVERLAY_NETMASK) == 0x6440_0000,
        _ => false,
    }
}

struct Record {
    /// The record, with its details put in (from `details`, or in it for older nodes).
    info: NodeInfo,
    signed: SignedInfo,
    /// Details apart from the record (`info.split`), the newest we have.
    details: Option<(NodeDetails, SignedDetails)>,
    /// When we last received a *newer* version of the record (None = loaded from disk), or a
    /// neighbor said it heard from the node (`T_DIGEST2`).
    last_heard: Option<Instant>,
    /// When this node first had a record of it (since this start): an older node keeps its
    /// address against one that turned up later (`assign_ips`).
    first_seen: Instant,
    /// When we last received a newer version of the record itself: a neighbor's word that
    /// the node is alive counts only while this is recent (a dead node signs nothing new).
    renewed: Option<Instant>,
}

/// How long after the node's last new record a neighbor's word keeps it online: two
/// heartbeats and a margin (honest nodes publish at least every `HEARTBEAT`).
const VOUCHED_FOR: Duration = Duration::from_secs(2 * HEARTBEAT.as_secs() + 60);

struct LinkEntry {
    link_id: u64,
    tx: mpsc::Sender<Vec<u8>>,
    /// Lower is better; both ends compute the same value for the same connection.
    rank: (bool, u64),
    kill: Arc<Notify>,
    addr: String,
    rtt: Option<Duration>,
    /// When we last answered a digest from this link (`DIGEST_REPLY_GAP`).
    digest_at: Option<Instant>,
    /// We dialed it: in a big network (`on_demand`), the dialer closes a link it no longer needs.
    outbound: bool,
    /// Since when no rule of `wanted` keeps the link.
    unwanted_since: Option<Instant>,
    /// Records and details it asked for in the current window (`T_WANT`, `T_WANT_DETAILS`).
    asked: (Instant, usize),
}

/// The window for `LinkEntry::asked`: a neighbor gets about two copies of everything per
/// window (a new node pulls all records once), not more.
const ASK_WINDOW: Duration = Duration::from_secs(10);

struct Backoff {
    next: Instant,
    delay: Duration,
}

/// A node that publishes a name, for `name_holder`.
struct NameWanted<K> {
    id: NodeId,
    /// A user's computer, admitted for a time.
    client: bool,
    /// Online, or not offline for long enough to lose its name.
    present: bool,
    online: bool,
    /// Who gets a free name: the smallest.
    rank: K,
}

/// Who has a name that `wanting` publish; `held`: who had it so far. See `Node::settle_names`.
fn name_holder<K: Ord>(held: Option<NodeId>, wanting: &[NameWanted<K>]) -> Option<NodeId> {
    // A client only where no node publishes the name.
    let nodes = wanting.iter().any(|w| !w.client);
    let wanting = || wanting.iter().filter(move |w| w.client != nodes);
    let keeps = held.filter(|h| {
        wanting().any(|w| w.id == *h && w.present) || (wanting().any(|w| w.id == *h) && !wanting().any(|w| w.online))
    });
    // Only one that is online gets a name: one we merely know of may be long gone.
    keeps.or_else(|| wanting().filter(|w| w.online).min_by_key(|w| &w.rank).map(|w| w.id))
}

#[derive(Default)]
struct State {
    records: HashMap<NodeId, Record>,
    links: HashMap<NodeId, LinkEntry>,
    ip_map: HashMap<Ipv4Addr, NodeId>,
    ip6_map: HashMap<Ipv6Addr, NodeId>,
    /// destination -> first hop
    routes: HashMap<NodeId, NodeId>,
    ciphers: HashMap<NodeId, XChaCha20Poly1305>,
    observed_ips: Vec<IpAddr>,
    backoff: HashMap<String, Backoff>,
    dialing: HashSet<String>,
    /// Record addresses: their own backoff (shared by all records naming them), and those
    /// being dialed now.
    addr_backoff: HashMap<String, Backoff>,
    dialing_addrs: HashSet<String>,
    bootstrap_ids: HashMap<String, NodeId>,
    extra_bootstrap: Vec<String>,
    my_seq: u64,
    /// Our record without its details (version `my_seq`), for nodes that take details apart.
    my_signed: Option<SignedInfo>,
    /// Our full record (version `my_seq - 1`), for older nodes.
    my_full: Option<SignedInfo>,
    /// Our details, as last signed, and when.
    my_details: Option<(NodeDetails, SignedDetails)>,
    my_details_at: Option<Instant>,
    /// The SSH keys in our record.
    my_ssh_keys: Vec<SshKey>,
    /// The keys of this machine's accounts as last read: files of its users, so never read
    /// while the state is locked.
    local_ssh_keys: Vec<SshKey>,
    /// The `neighbors` of `my_signed`.
    my_neighbors: Vec<NodeId>,
    /// The `udp_neighbors` of `my_signed`.
    my_udp_neighbors: Vec<NodeId>,
    last_announce: Option<Instant>,
    /// A link change is waiting for `LINK_ANNOUNCE_GAP` to pass.
    announce_pending: bool,
    /// Until when the announcements of reservations count against `LEASE_BURST`.
    lease_announced: Option<Instant>,
    my_endpoints: Vec<String>,
    hosts_written: String,
    known_hosts_written: String,
    /// A further network of this machine: the addresses routed through its interface.
    kernel_routes: HashSet<Ipv4Addr>,
    /// Addresses of this network that are another node's in the machine's first network.
    address_clashes: Vec<String>,
    /// Of those, the ones left to the first network: this network reaches the node over IPv6.
    v4_withheld: HashSet<Ipv4Addr>,
    /// The addresses routes were last worked out for.
    route_ips: Vec<Ipv4Addr>,
    /// When the first network's saved state last changed, as `route_ips` were set.
    route_first_changed: Option<std::time::SystemTime>,
    /// Host key of whatever answers SSH here (published in our record).
    my_ssh_host_key: Option<String>,
    /// The host key the SSH server on port 22 here presented when last asked, and when.
    sshd_probe: Option<(Instant, Option<String>)>,
    sshd_probing: bool,
    update_available: Option<String>,
    /// Why the last automatic update didn't happen (GitHub out of reach, a proxy that wants a
    /// login), for status.
    update_problem: Option<String>,
    /// The newest version seen on another node that woke the update loop.
    newer_seen: Option<String>,
    forgotten: HashMap<NodeId, Forget>,
    /// Network keys by version; `key_version` is the current one.
    keys: HashMap<u32, [u8; 32]>,
    key_version: u32,
    rotation: Option<RotationParts>,
    /// Parts of a newer one that this node has no new key from (yet): the part with its own may
    /// still come. Passed on once each.
    rotation_pending: Option<RotationParts>,
    banned: HashMap<NodeId, String>,
    ssh_allow: Vec<crate::config::SshAllow>,
    ssh_allow_all: Vec<String>,
    ssh_allow_keys: Vec<crate::config::SshAllowKey>,
    /// This node's name (can change at runtime: `meshvpn rename`).
    my_name: String,
    my_tags: Vec<String>,
    inventory: Option<Inventory>,
    /// Measurements towards other nodes (our row of the network matrix).
    perf: HashMap<NodeId, Perf>,
    /// Shared objects we serve completely.
    objects_ad: Vec<ObjectAd>,
    /// Throughput tests: being received (per peer), and waiting for their result.
    bench_rx: HashMap<NodeId, (u64, Instant, u64)>,
    bench_wait: HashMap<u64, tokio::sync::oneshot::Sender<f32>>,
    /// `meshvpn ssh default-user` (overrides the derived default).
    login_user: Option<String>,
    /// We offer our internet connection to the mesh.
    exit_offer: bool,
    /// Our internet traffic goes through this node.
    exit_via: Option<NodeId>,
    /// Devices in our LAN the mesh reaches through us (`meshvpn lan add`).
    lan_mine: Vec<crate::proto::LanDevice>,
    /// Other nodes' devices: mesh address -> (the node they are behind, name).
    lan_map: HashMap<Ipv4Addr, (NodeId, String)>,
    /// Which gateway has each device name (`n:<name>`) and address (`a:<ip>`), see `lan_rebuild`.
    lan_holders: HashMap<String, NodeId>,
    /// One of our devices' addresses is wanted elsewhere: it moves (`lan_device_check`).
    lan_moving: bool,
    /// Mesh addresses claimed by more than one node (see rebuild).
    ip_conflicts: Vec<(Ipv4Addr, Vec<NodeId>)>,
    /// The address each node has here (the reverse of `ip_map`).
    ip_of: HashMap<NodeId, Ipv4Addr>,
    /// Addresses two nodes claimed at once: nobody's from then on (see `assign_ips`).
    burned_ips: HashSet<Ipv4Addr>,
    /// The candidate address this node runs with, and the one it takes at its next start.
    ip_index: u8,
    next_ip_index: u8,
    /// Throughput tests over the data path being received: id -> (first, bytes, last, from).
    bench_ip_rx: HashMap<u64, (Instant, u64, Instant, Ipv4Addr)>,
    /// Finished tests (id -> result, when), to answer a repeated end marker the same way.
    bench_ip_done: HashMap<u64, (f32, Instant)>,
    why_seen: HashSet<u64>,
    /// Tests this node runs itself: only their answers count.
    why_mine: HashSet<u64>,
    why_counts: HashMap<NodeId, why::WhyCount>,
    why_replies: HashMap<u64, WhySide>,
    why_running: u32,
    /// A measurement of ours is running (one at a time, whoever asks).
    measuring: bool,
    measured: u64,
    /// New versions of each node's record we take (see `record_tokens`): tokens left, when.
    record_rate: HashMap<NodeId, (f32, Instant)>,
    details_rate: HashMap<NodeId, (f32, Instant)>,
    /// Open networks: nodes not known before that we take (`NEW_NODES_*`): tokens left, when.
    new_nodes: Option<(f32, Instant)>,
    /// When we last sent a packet to each node (or a command asked for a link to it): in a big
    /// network, links and UDP paths are kept only to these and to the `structural` ones.
    talking: HashMap<NodeId, Instant>,
    /// The links a big network keeps in any case (`structural`), worked out every tick.
    structural: HashSet<NodeId>,
    udp_paths: HashMap<NodeId, udp::UdpPath>,
    udp_probing: HashMap<NodeId, udp::Probing>,
    /// Datagrams split because a path can't carry full-size ones, being put back together.
    udp_frags: HashMap<([u8; 8], u32), udp::Reassembly>,
    /// Our public UDP address(es) as other nodes see them.
    udp_reflexive: Vec<SocketAddr>,
    udp_keys: HashMap<NodeId, [u8; 32]>,
    /// First 8 bytes of node ids, for the compact UDP data format.
    id_prefix: HashMap<[u8; 8], NodeId>,
    /// The packet counters seen from each node (replay protection, `replay`). Kept when a node
    /// is forgotten: starting afresh would let its old packets in again.
    replay: HashMap<NodeId, replay::Window>,
    /// Nonces of the probes we sent lately, per node: only an answer to one of them counts.
    udp_probes_sent: HashMap<NodeId, VecDeque<(u64, Instant)>>,
    /// Probes heard per sender: its newest timestamp and recent nonces (replays aren't answered).
    udp_probes_seen: HashMap<NodeId, (u64, VecDeque<u64>)>,
    /// Addresses nodes answered our probes from lately (authenticated): proof that an address
    /// is theirs (`lan_device_check`).
    udp_answered_from: HashMap<NodeId, Vec<(IpAddr, Instant)>>,
    my_udp: Vec<String>,
    my_udp6: Vec<String>,
    /// Admin-signed documents for extensions, newest per kind.
    docs: HashMap<String, (crate::ext::Doc, SignedDoc)>,
    /// Our public IPv4 address as other nodes outside our networks see it (for the NAT check).
    udp_seen: HashMap<NodeId, (SocketAddr, Instant)>,
    /// Managed networks (see node/admin.rs).
    roster: Option<(SignedDoc, Roster)>,
    claims: HashMap<NodeId, admin::Admitted>,
    /// Hashes of the claims checked already (`accept_claim`).
    claims_seen: HashSet<[u8; 32]>,
    trusted_admins: Vec<NodeId>,
    /// Open network: rosters of other nodes not confirmed here yet (signer -> roster).
    pending_rosters: HashMap<NodeId, (SignedDoc, Roster, Instant)>,
    /// Rosters signed by nobody whose word counts here (signer -> roster): one applies when an
    /// admin known here gives its word for it (`Endorsement`).
    held_rosters: HashMap<NodeId, (SignedDoc, Roster)>,
    /// Admins' words for a roster another admin signed, the newest per admin: for the roster
    /// we have, or a later one.
    endorsements: HashMap<NodeId, (SignedDoc, Endorsement)>,
    /// blake3 of the roster's signed text (what endorsements name).
    roster_hash: String,
    /// This node joined with an admin's invite: the network is managed, also while its roster
    /// isn't here yet.
    invited: bool,
    /// Members that turned this node away as not admitted (name, when): they have other admins.
    other_admins: HashMap<NodeId, Instant>,
    my_claim: Option<ClaimMsg>,
    /// Why another node turned us away (name of that node, reason), until we are admitted.
    rejected: Option<(String, String)>,
    /// Nodes whose invite turned out to be used by another node first, and that node.
    invite_lost: HashMap<NodeId, NodeId>,
    /// Another node used this node's invite first.
    my_invite_lost: bool,
    /// Their links, kept a few seconds until the other node's record is here, so they are told
    /// its name (`flush_invite_rejects`).
    invite_rejects: Vec<(LinkEntry, NodeId, Instant)>,
    /// Like `LinkEntry::digest_at` and `asked`, for nodes we exchange records with over UDP.
    udp_gossip: HashMap<NodeId, (Option<Instant>, (Instant, usize))>,
    /// Refused logins to the built-in SSH server, for doctor/status.
    ssh_refused: VecDeque<(u64, String)>,
    leases: Vec<Lease>,
    /// The other networks' reservations of this machine's GPUs (see `gpu`).
    foreign_leases: Vec<Lease>,
    /// STUN requests in flight (transaction id, server, sent) and the answers: our public UDP
    /// address as each server saw it.
    stun_pending: Vec<([u8; 12], SocketAddr, Instant)>,
    stun_mapped: Vec<(SocketAddr, SocketAddr, Instant)>,
    /// Ports opened on the router (see portmap), or why not.
    port_mapping: Option<crate::portmap::Mapping>,
    port_mapping_note: Option<String>,
    /// Addresses of nodes found through the rendezvous (newer than their records).
    dht_hints: HashMap<NodeId, (Vec<String>, Instant)>,
    /// Addresses of nodes new to the network (rendezvous `newcomers`): dialed like bootstrap
    /// addresses, for as long as hints last.
    newcomer_hints: HashMap<String, Instant>,
    /// IPv6 addresses of nodes for hole punching, found through the rendezvous.
    /// (addresses, when found, when the node made the entry in ms)
    punch_hints: HashMap<NodeId, (Vec<SocketAddr>, Instant, u64)>,
    /// Since when we try to punch towards a node (no link yet).
    punch_since: HashMap<NodeId, Instant>,
    /// Open invites that may be joined through hole punching (see `join`).
    join_slots: Vec<crate::config::JoinSlot>,
    /// Which node has each name (see `settle_names`).
    name_holders: HashMap<String, NodeId>,
    rendezvous: rendezvous::RendezvousState,
}

pub struct Node {
    cfg: Config,
    dir: PathBuf,
    ident: Identity,
    net: String,
    my_ip: Ipv4Addr,
    /// The IPv6 address on the interface: None in userspace mode, or where IPv6 is off.
    my_ip6: Option<Ipv6Addr>,
    io: PacketIo,
    state: Mutex<State>,
    next_link_id: AtomicU64,
    /// A node we had no path to is being talked to: dial it now, not at the next tick.
    want_now: Notify,
    /// Wakes the update loop: another node runs a newer version (with `auto_update`).
    update_wake: Notify,
    started: Instant,
    /// Nonces of the packets we send (session + counter, `replay`).
    nonces: replay::Sender,
    socks: Option<String>,
    /// Datasets/checkpoints this node shares (`meshvpn share`).
    pub shares: crate::share::Store,
    /// Storage made of the disks of a group of nodes (`meshvpn volume`).
    #[cfg(target_os = "linux")]
    pub volumes: crate::volume::Volumes,
    /// Direct UDP paths (None: disabled, or no way out over UDP).
    udp: Option<Arc<tokio::net::UdpSocket>>,
    /// The IPv6 socket (same port; no NAT on the way, so direct paths through most firewalls).
    udp6: Option<Arc<tokio::net::UdpSocket>>,
    /// Documents changed: tell the extension.
    ext_notify: tokio::sync::Notify,
    /// The built-in SSH server (see sshserver.rs).
    ssh_cfg: Arc<russh::server::Config>,
    /// Kernel mode: the built-in SSH server listens on the mesh address.
    ssh_listening: std::sync::atomic::AtomicBool,
    /// The DHT client for the rendezvous (started when first needed).
    dht: Mutex<Option<mainline::async_dht::AsyncDht>>,
    /// `meshvpn leave`: the network was told; no new links or records until meshvpn stops.
    leaving: std::sync::atomic::AtomicBool,
    /// Hash of the saved state last written (see `save_state`).
    saved_hash: Mutex<Option<[u8; 32]>>,
}

/// Throughput tests over the data path: IP protocol 253 ("for experimentation", RFC 3692).
const BENCH_PROTO: u8 = 253;
const BENCH_MAGIC: &[u8; 4] = b"MVB1";
const BENCH_START: u8 = 1;
const BENCH_DATA: u8 = 2;
const BENCH_END: u8 = 3;
const BENCH_RESULT: u8 = 4;
const BENCH_PING: u8 = 5;
const BENCH_PONG: u8 = 6;
/// Nodes from this version on take part in throughput tests over the data path.
const IP_BENCH_VERSION: &str = "0.13.2";

/// How an IP packet leaves this node.
enum Outgoing {
    Udp(SocketAddr, Vec<Vec<u8>>),
    Link(mpsc::Sender<Vec<u8>>, Vec<u8>),
}

/// A link that finished the handshake and hello exchange and is registered.
struct Established {
    peer: NodeId,
    link_id: u64,
    kill: Arc<Notify>,
    reader: LinkReader,
    writer: LinkWriter,
    rx: mpsc::Receiver<Vec<u8>>,
}

// ---------------------------------------------------------------------------------------------
// Status (shared with the CLI through the control socket)

#[derive(Serialize, Deserialize, Debug)]
pub struct Status {
    /// Links on demand (a big network): most nodes are reached through relays.
    #[serde(default)]
    pub on_demand: bool,
    pub name: String,
    pub network: String,
    pub id: String,
    pub ip: Ipv4Addr,
    /// The node's IPv6 address in the mesh (None: userspace mode, or IPv6 is off here).
    #[serde(default)]
    pub mesh_ip6: Option<Ipv6Addr>,
    pub interface: String,
    pub endpoints: Vec<String>,
    pub ssh_tunnel: Option<String>,
    pub outbound_via: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub update_available: Option<String>,
    /// New releases are installed by themselves (`meshvpn autoupdate`).
    #[serde(default)]
    pub auto_update: bool,
    /// Why the last automatic update failed.
    #[serde(default)]
    pub update_problem: Option<String>,
    #[serde(default)]
    pub banned: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub inventory: Option<Inventory>,
    #[serde(default)]
    pub lan: Vec<String>,
    #[serde(default)]
    pub perf: Vec<Perf>,
    #[serde(default)]
    pub measured: u64,
    /// Objects this node shares.
    #[serde(default)]
    pub objects: Vec<ObjectAd>,
    #[serde(default)]
    pub leases: Vec<Lease>,
    /// Userspace mode: the SOCKS proxy programs use to reach the mesh.
    #[serde(default)]
    pub socks: Option<String>,
    /// Who answers `ssh user@<this node>.mesh`: "built-in", "sshd" or none.
    #[serde(default)]
    pub ssh_server: Option<String>,
    /// Not connected because another node turned this one away: "<node>: <reason>".
    #[serde(default)]
    pub turned_away: Option<String>,
    /// Recently refused logins to the built-in SSH server (newest last).
    #[serde(default)]
    pub ssh_refused: Vec<String>,
    /// This node offers its internet connection (exit node).
    #[serde(default)]
    pub exit_offer: bool,
    /// Internet traffic goes through this node.
    #[serde(default)]
    pub exit_via: Option<String>,
    /// Devices without meshvpn reached through a node in their LAN (`meshvpn lan add`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_devices: Vec<LanStatus>,
    /// Managed network: the admins' names ("" for none: an open network, everybody may).
    #[serde(default)]
    pub admins: Vec<String>,
    /// This node is an admin of the managed network.
    #[serde(default)]
    pub is_admin: bool,
    /// Ports opened on the home router (UPnP/PCP/NAT-PMP), or why that failed.
    #[serde(default)]
    pub port_mapping: Option<String>,
    /// The DHT rendezvous: published, found, errors.
    #[serde(default)]
    pub rendezvous: Option<String>,
    /// This node's IPv4 NAT as other nodes see it (None: no direct UDP paths).
    #[serde(default)]
    pub nat: Option<String>,
    /// The NAT changes ports per destination: direct IPv4 paths through it don't work.
    #[serde(default)]
    pub nat_hard: bool,
    /// IPv6 addresses for direct paths.
    #[serde(default)]
    pub ipv6: Vec<String>,
    /// This computer is a client: whose, and until when it is a member.
    #[serde(default)]
    pub client: Option<crate::proto::ClientGrant>,
    /// What an extension reports (e.g. its features and their state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<serde_json::Value>,
    pub peers: Vec<PeerStatus>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SshSource {
    pub id: NodeId,
    pub name: String,
    pub online: bool,
    /// Users that publish an SSH key.
    pub users: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SshOverview {
    pub hostname: String,
    pub nodes: Vec<SshSource>,
    pub rules: Vec<crate::config::SshAllow>,
    #[serde(default)]
    pub allow_all: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PeerStatus {
    pub name: String,
    /// An admin of the managed network.
    #[serde(default)]
    pub admin: bool,
    /// A client (a user's computer, a member for a time): whose.
    #[serde(default)]
    pub client: Option<String>,
    /// The account the node suggests logging in as.
    #[serde(default)]
    pub login_user: Option<String>,
    /// meshvpn version the node runs (from its record; empty for very old nodes).
    #[serde(default)]
    pub version: String,
    /// Offers its internet connection (exit node).
    #[serde(default)]
    pub exit: bool,
    pub id: String,
    pub ip: Ipv4Addr,
    #[serde(default)]
    pub ip6: Option<Ipv6Addr>,
    pub online: bool,
    pub path: String,
    pub rtt_ms: Option<u64>,
    pub endpoints: Vec<String>,
    pub last_seen_secs: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub inventory: Option<Inventory>,
    #[serde(default)]
    pub objects: Vec<ObjectAd>,
    #[serde(default)]
    pub lan: Vec<String>,
    #[serde(default)]
    pub perf: Vec<Perf>,
    #[serde(default)]
    pub measured: u64,
    #[serde(default)]
    pub leases: Vec<Lease>,
}

// ---------------------------------------------------------------------------------------------

pub async fn run(dir: PathBuf, cfg: Config) -> Result<()> {
    run_with(dir, cfg, None).await
}

/// `run`, or inside an app (`embedded`): packets through the app, no TUN device, no programs
/// started, no updates of its own.
pub async fn run_with(dir: PathBuf, mut cfg: Config, embedded: Option<Embedded>) -> Result<()> {
    let ident = Identity::from_config(&cfg)?;
    let keys = cfg.all_keys()?;
    let saved_ip = SavedState::load(&dir);
    let ip_index = saved_ip.ip_index.min(IP_CANDIDATES - 1);
    let my_ip = overlay_ip_at(&ident.id, ip_index);

    // Kernel TUN device if possible; otherwise (containers without /dev/net/tun or NET_ADMIN)
    // a TCP/IP stack in this process.
    let mut tun_dev = None;
    let mut my_ip6 = None;
    let mut userspace_reason = None;
    let (app, app_stop, app_started) = match embedded {
        Some(e) => (Some(e.sink), Some(e.stop), Some(e.started)),
        None => (None, None, None),
    };
    if app.is_some() {
        my_ip6 = Some(overlay_ip6(&cfg.network_id(), &ident.id));
    } else if cfg.userspace == Userspace::Always {
        userspace_reason = Some("userspace = \"always\" in the config".to_string());
    } else {
        match create_tun(&mut cfg, my_ip, crate::networks::is_extra(&dir)) {
            Ok(t) => {
                tun_dev = Some(t);
                my_ip6 = add_ipv6(&cfg, overlay_ip6(&cfg.network_id(), &ident.id));
            }
            Err(msg) if cfg.userspace == Userspace::Auto && tun_unavailable(&msg) => userspace_reason = Some(msg),
            Err(msg) => return Err(tun_error(&cfg, &msg)),
        }
    }
    let userspace = tun_dev.is_none() && app.is_none();
    // macOS answers on 127.0.0.1 only (Linux on all of 127.0.0.0/8): a further network's share
    // server gets its loopback address as an alias (as root; otherwise sharing stays off there).
    #[cfg(target_os = "macos")]
    if userspace && let Some(ip) = crate::networks::share_loopback(&dir) {
        let _ = std::process::Command::new("ifconfig")
            .args(["lo0", "alias", &ip.to_string(), "up"])
            .output();
    }
    let inventory = tokio::task::spawn_blocking(move || crate::inventory::collect(userspace)).await?;
    let (io, start_stack) = match (tun_dev, app) {
        (_, Some(sink)) => (PacketIo::App(sink), None),
        (Some(t), None) => (PacketIo::Tun(Arc::new(t)), None),
        (None, None) => {
            let (tx, start) = crate::userspace::start(my_ip, OVERLAY_PREFIX, cfg.mtu as usize);
            (PacketIo::Userspace(tx), Some(start))
        }
    };

    let socks = cfg.effective_socks();
    let udp = udp::bind(&cfg).await;
    let ident_for_ssh = Identity::from_config(&cfg)?;
    let nonces = replay::Sender::new(&ident.id.0, Some(&dir));
    let node = Arc::new(Node {
        dir: dir.clone(),
        ident,
        net: cfg.network_id(),
        my_ip,
        my_ip6,
        io,
        state: Mutex::new(State::default()),
        next_link_id: AtomicU64::new(1),
        want_now: Notify::new(),
        update_wake: Notify::new(),
        started: Instant::now(),
        nonces,
        socks,
        shares: crate::share::Store::load(&dir),
        #[cfg(target_os = "linux")]
        volumes: crate::volume::Volumes::new(&dir),
        udp6: udp::bind6(udp.as_ref()).await,
        ext_notify: tokio::sync::Notify::new(),
        udp,
        ssh_cfg: crate::sshserver::config(&ident_for_ssh),
        ssh_listening: std::sync::atomic::AtomicBool::new(false),
        dht: Mutex::new(None),
        leaving: std::sync::atomic::AtomicBool::new(false),
        saved_hash: Mutex::new(None),
        cfg,
    });

    {
        let saved = SavedState::load(&dir);
        let mut st = node.state.lock().unwrap();
        if let Some(me) = saved.me.and_then(|m| m.verify(&node.net).ok()) {
            st.my_seq = me.seq;
        }
        st.keys = keys;
        st.ip_index = ip_index;
        st.next_ip_index = ip_index;
        st.burned_ips = saved_ip.burned_ips.into_iter().collect();
        st.key_version = node.cfg.key_version;
        st.banned = node.cfg.banned.iter().map(|b| (b.id, b.name.clone())).collect();
        st.my_name = node.cfg.name.clone();
        st.my_tags = node.cfg.tags.clone();
        st.inventory = Some(inventory);
        st.objects_ad = node.shares.ads();
        st.ssh_allow = node.cfg.ssh_allow.clone();
        st.ssh_allow_all = node.cfg.ssh_allow_all.clone();
        st.ssh_allow_keys = node.cfg.ssh_allow_keys.clone();
        st.login_user = node.cfg.ssh_default_user.clone();
        st.exit_offer = node.cfg.exit_offer;
        st.lan_mine = node.cfg.lan_devices.clone();
        st.exit_via = node.cfg.exit_node.as_deref().and_then(|h| NodeId::from_hex(h).ok());
        st.trusted_admins = node.cfg.trusted_admins.clone();
        st.leases = saved.leases.clone();
        st.join_slots = saved.join_slots.clone();
        st.name_holders = saved.name_holders.clone().into_iter().collect();
        st.lan_holders = saved.lan_holders.clone().into_iter().collect();
        st.my_claim = node.own_claim();
        st.invited = node.cfg.ticket.is_some() || node.cfg.claim.is_some();
        if let Some(r) = saved.roster.clone() {
            node.restore_roster(&mut st, r);
        }
        for e in saved.endorsements.clone() {
            node.keep_endorsement(&mut st, e);
        }
        for c in saved.claims.clone() {
            if let Err(e) = node.accept_claim(&mut st, c) {
                debug!("dropping saved admission: {e:#}");
            }
        }
        for d in saved.docs.clone() {
            node.accept_doc(&mut st, d);
        }
        for r in saved.rotation.into_iter().chain(saved.rotation_parts) {
            if let Ok(body) = r.verify(&node.net)
                && body.version == st.key_version
            {
                match &mut st.rotation {
                    Some(p) if p.of(&body) => _ = p.add(r, body),
                    Some(_) => {}
                    None => st.rotation = Some(RotationParts::new(r, body)),
                }
            }
        }
        let cutoff = now_ms().saturating_sub(FORGET_AFTER_MS);
        for f in saved.forgotten.into_iter().filter(|f| f.at > cutoff) {
            node.apply_forget(&mut st, f, false);
        }
        for s in saved.peers {
            node.ingest(&mut st, s, false);
        }
        for d in saved.details {
            node.ingest_details(&mut st, d);
        }
        if node.cfg.publish_ssh_keys {
            st.local_ssh_keys = local_ssh_keys();
        }
        node.resign(&mut st);
        node.rebuild(&mut st);
    }

    info!(
        "meshvpn up: {} is {} on {} (network \"{}\", node id {})",
        node.cfg.name, my_ip, node.cfg.interface, node.cfg.network, node.ident.id
    );

    // An extension may grant logins too (e.g. bench reservations).
    if !node.cfg.ssh_allow.is_empty()
        || !node.cfg.ssh_allow_all.is_empty()
        || !node.cfg.ssh_allow_keys.is_empty()
        || crate::ext::get().is_some()
    {
        match crate::sshd::enable_if_installed() {
            Ok(true) => info!(
                "enabled password-less SSH logins from mesh nodes in sshd ({})",
                crate::sshd::DROPIN
            ),
            Ok(false) => {}
            Err(e) => warn!("password-less SSH logins are configured but not active: {e:#}"),
        }
    }
    if !node.is_app() {
        for w in range_conflicts(&node.dir, &node.cfg.interface) {
            warn!("{w}");
        }
    }
    if let Some(listen) = node.cfg.listen.clone() {
        let listener = TcpListener::bind(&listen)
            .await
            .with_context(|| format!("cannot listen on {listen}"))?;
        info!("accepting peers on {listen}");
        tokio::spawn(node.clone().accept_loop(listener));
    }
    if let Some(t) = node.cfg.ssh_tunnel.clone() {
        let port = node.cfg.listen_port().context("ssh_tunnel needs `listen` to be set")?;
        let label = if t.remote_port == 0 {
            format!("ssh tunnel to {}", t.server)
        } else {
            format!("ssh tunnel to {} (public endpoint {})", t.server, t.public_endpoint())
        };
        tokio::spawn(crate::ssh::supervise(label, crate::ssh::tunnel_args(&t, port)));
    }
    if let Some(s) = &node.socks {
        info!("outgoing connections go through SOCKS proxy {s}");
    }
    match (&node.io, start_stack) {
        (PacketIo::Userspace(tx), Some(start)) => {
            if crate::config::rootless() {
                info!(
                    "rootless: userspace mode - mesh connections to this node reach the services listening \
                     here; programs reach the mesh through socks5h://{}",
                    node.cfg.socks_listen
                );
            } else {
                warn!(
                    "no TUN device ({}): running in userspace mode - mesh connections to this node reach \
                     the services listening here; programs reach the mesh through socks5h://{}",
                    userspace_reason.unwrap_or_default(),
                    node.cfg.socks_listen
                );
            }
            start(node.clone());
            tokio::spawn(crate::userspace::socks_server(
                node.clone(),
                tx.clone(),
                node.cfg.socks_listen.clone(),
            ));
            if crate::config::rootless() {
                user_ssh_config(&node.dir, true);
            } else {
                ssh_client_config(&node.dir, true);
            }
        }
        (PacketIo::App(_), _) => {}
        _ => {
            tokio::spawn(node.clone().tun_loop());
            ssh_client_config(&node.dir, false);
            // Windows has neither the mesh's routes nor its names: its programs come in through
            // a SOCKS proxy on WSL's localhost, which Windows' localhost reaches.
            #[cfg(target_os = "linux")]
            // `MESHVPN_TEST_WSL=1`: also elsewhere (tests).
            if crate::sys::wsl() || std::env::var_os("MESHVPN_TEST_WSL").is_some() {
                tokio::spawn(crate::wsl_proxy::serve(node.clone(), node.cfg.socks_listen.clone()));
            }
        }
    }
    if node.cfg.ssh_server != crate::config::SshServer::Never && matches!(node.io, PacketIo::Tun(_)) {
        tokio::spawn(node.clone().ssh_listen_loop());
    }
    node.ssh_check();
    tokio::spawn(node.clone().tick_loop());
    if node.cfg.publish_ssh_keys && !node.is_app() {
        tokio::spawn(node.clone().ssh_keys_loop());
    }
    // A panic while the state is locked leaves the lock poisoned: every task that takes it
    // afterwards panics too, and the process would stay around doing nothing. It ends instead,
    // so that the service manager starts a fresh one.
    let n = node.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if n.state.is_poisoned() {
                tracing::error!("an internal error left the node's state unusable: ending (the service restarts it)");
                std::process::exit(101);
            }
        }
    });
    let n = node.clone();
    tokio::spawn(async move {
        loop {
            n.want_now.notified().await;
            let dials = n.dial_candidates(&mut n.state.lock().unwrap());
            for (key, addrs, boot) in dials {
                tokio::spawn(n.clone().dial(key, addrs, boot));
            }
        }
    });
    // An app is updated by its store.
    if !node.is_app() {
        tokio::spawn(node.clone().update_loop());
    }
    // An app shares no datasets and has no hardware worth listing.
    if !node.is_app() {
        tokio::spawn(node.clone().inventory_loop());
        tokio::spawn(crate::share::serve(node.clone()));
    }
    #[cfg(target_os = "linux")]
    tokio::spawn(crate::volume::Volumes::run(node.clone()));
    if node.udp.is_some() {
        for sock in node.udp.iter().chain(node.udp6.iter()) {
            tokio::spawn(node.clone().udp_loop(sock.clone()));
        }
        let n = node.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                n.udp_probe_round();
            }
        });
        tokio::spawn(node.clone().stun_loop());
    }
    tokio::spawn(node.clone().portmap_loop());
    tokio::spawn(node.clone().rendezvous_loop());
    tokio::spawn(node.clone().punch_loop());
    tokio::spawn(node.clone().join_loop());
    tokio::spawn(crate::control::serve(node.clone(), crate::control::socket_path(&dir)));
    node.exit_start();
    node.lan_start();
    node.ext_run();

    if let (Some(stop), Some(started)) = (app_stop, app_started) {
        let _ = started.send(node.clone());
        stop.notified().await;
    } else {
        #[cfg(unix)]
        {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            let mut close = tokio::signal::windows::ctrl_close()?;
            let mut shutdown = tokio::signal::windows::ctrl_shutdown()?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = close.recv() => {}
                _ = shutdown.recv() => {}
            }
        }
    }
    info!("shutting down");
    // Ports opened on the router are closed again (they would stay open for up to an hour).
    let mapping = node.state.lock().unwrap().port_mapping.take();
    if let Some(m) = mapping {
        let _ = tokio::time::timeout(Duration::from_secs(3), crate::portmap::unmap(&m)).await;
    }
    node.exit_stop();
    node.lan_stop();
    #[cfg(target_os = "linux")]
    node.volumes.shutdown();
    node.save_state();
    if node.cfg.manage_hosts
        && let Err(e) = crate::hosts::write(crate::networks::name(&dir).as_deref(), None)
    {
        warn!("cleaning /etc/hosts: {e}");
    }
    std::fs::remove_file(crate::control::socket_path(&dir)).ok();
    Ok(())
}

/// Most addresses remembered as burned (see `assign_ips`).
const MAX_BURNED_IPS: usize = 4096;

/// Mesh addresses of the nodes (`id`, address they claim), and the contested ones. Addresses are
/// 22 bits of a hash: two nodes may get the same one by chance (about 1 in 9 networks of 1000
/// nodes has a pair), and a member could grind an identity with someone else's address. A
/// contested address belongs to nobody (no traffic is routed to it or accepted from it), and is
/// burned: it stays nobody's when only one claimant is left, so no one takes over another node's
/// address by claiming it too. Both claimants move to their next candidate (see `rebuild`).
#[allow(clippy::type_complexity)]
/// Open networks: nodes at most (below where one digest no longer holds them all), and new
/// ones taken at once and per second after that.
const MAX_OPEN_NODES: usize = 1500;
const NEW_NODES_BURST: f32 = 512.0;
const NEW_NODES_RATE: f32 = 4.0;

/// Addresses several nodes claim, with them.
type Conflicts = Vec<(Ipv4Addr, Vec<NodeId>)>;

/// A node known here for this much longer than another that claims its address keeps it:
/// identities that turn up later (made for it, in an open network) take nothing.
const SENIOR_BY: Duration = Duration::from_secs(600);

/// Who has which address. `claims`: (node, address, since when it is known here); `my_since`:
/// since when this node has had `my_ip`. An address two nodes claim belongs to nobody (and is
/// `burned`: not taken again), unless one of them was here `SENIOR_BY` before the others: then
/// it stays that one's, and the others get nothing.
fn assign_ips(
    claims: impl Iterator<Item = (NodeId, Ipv4Addr, Instant)>,
    my_ip: Ipv4Addr,
    my_since: Instant,
    burned: &mut HashSet<Ipv4Addr>,
) -> (HashMap<Ipv4Addr, NodeId>, Conflicts) {
    let mut by_ip: HashMap<Ipv4Addr, Vec<(NodeId, Instant)>> = HashMap::new();
    for (id, ip, since) in claims {
        by_ip.entry(ip).or_default().push((id, since));
    }
    let mut conflicts = vec![];
    let mut ip_map = HashMap::new();
    for (ip, mut owners) in by_ip {
        owners.sort_by_key(|(_, since)| *since);
        let first = owners[0].1;
        // Ours, and every other claimant came much later: still ours.
        if ip == my_ip && my_since + SENIOR_BY <= first {
            continue;
        }
        if ip != my_ip && owners.len() > 1 && first + SENIOR_BY <= owners[1].1 && !burned.contains(&ip) {
            ip_map.insert(ip, owners[0].0);
            continue;
        }
        if (ip == my_ip || owners.len() > 1) && burned.len() < MAX_BURNED_IPS {
            burned.insert(ip);
        }
        if ip == my_ip || owners.len() > 1 || burned.contains(&ip) {
            let mut ids: Vec<NodeId> = owners.into_iter().map(|(id, _)| id).collect();
            ids.sort();
            conflicts.push((ip, ids));
        } else {
            ip_map.insert(ip, owners[0].0);
        }
    }
    conflicts.sort();
    (ip_map, conflicts)
}

/// IPv6 addresses of `ids`. 64 bits of hash: no two nodes share one unless someone grinds
/// identities for it (2^64 work), and then, as with IPv4, the address belongs to nobody.
fn assign_ips6<'a>(
    ids: impl Iterator<Item = &'a NodeId>,
    net: &str,
    mine: Option<Ipv6Addr>,
) -> HashMap<Ipv6Addr, NodeId> {
    let mut by_ip: HashMap<Ipv6Addr, Vec<NodeId>> = HashMap::new();
    for id in ids {
        by_ip.entry(overlay_ip6(net, id)).or_default().push(*id);
    }
    by_ip
        .into_iter()
        .filter(|(ip, owners)| owners.len() == 1 && Some(*ip) != mine)
        .map(|(ip, owners)| (ip, owners[0]))
        .collect()
}

impl Node {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn id(&self) -> NodeId {
        self.ident.id
    }

    // ----------------------------------------------------------------------------- own record

    fn endpoints(&self, st: &State) -> Vec<String> {
        let mut eps = self.cfg.static_endpoints();
        let listen_port = self.cfg.listen_port();
        let listens_publicly = self
            .cfg
            .listen
            .as_ref()
            .and_then(|l| l.parse::<SocketAddr>().ok())
            .is_some_and(|a| !a.ip().is_loopback());
        if self.cfg.auto_endpoints && listens_publicly {
            let port = listen_port.unwrap();
            // The port opened on the router first: it is the one that works from outside.
            if let Some(m) = st.port_mapping.as_ref().filter(|m| m.public())
                && let Some(p) = m.external_port(crate::portmap::TCP)
            {
                eps.push(SocketAddr::new(IpAddr::V4(m.external), p).to_string());
            }
            let mut ips: Vec<IpAddr> = st.observed_ips.clone();
            // Our public address as STUN servers see it: right also while no node is
            // connected to tell us (a new address from the provider).
            for (_, a, _) in &st.stun_mapped {
                if !ips.contains(&a.ip()) {
                    ips.push(a.ip());
                }
            }
            if let Some(ip) = primary_ip() {
                ips.push(ip);
            }
            for ip in ips {
                eps.push(SocketAddr::new(ip, port).to_string());
            }
        }
        let mut seen = HashSet::new();
        eps.retain(|e| seen.insert(e.clone()));
        eps.truncate(16);
        eps
    }

    /// The links this node's record names (see `NEIGHBORS_MAX`): all of them in a small mesh;
    /// in a big one those to nodes nobody can dial, and of the rest the ones whose pair hash is
    /// lowest. Both ends of a pair rank it the same, so a named link is mostly named by both,
    /// as relay routes require.
    fn neighbor_list(&self, st: &State) -> Vec<NodeId> {
        let mut n: Vec<NodeId> = st.links.keys().copied().collect();
        if n.len() > NEIGHBORS_MAX {
            let me = self.ident.id;
            let dialable = |p: &NodeId| st.records.get(p).is_some_and(|r| !r.info.endpoints.is_empty());
            let (mut keep, mut rest): (Vec<NodeId>, Vec<NodeId>) = n.into_iter().partition(|p| !dialable(p));
            rest.sort_by_cached_key(|p| pair_hash(&me, p));
            rest.truncate(NEIGHBORS_MAX);
            keep.extend(rest);
            n = keep;
        }
        n.sort();
        n
    }

    /// The nodes we relay for over UDP: a UDP path to them but no link (`NodeInfo::udp_neighbors`).
    /// None from clients, which relay nothing.
    fn udp_neighbor_list(&self, st: &State) -> Vec<NodeId> {
        if Self::client_of(st, &self.ident.id).is_some() {
            return vec![];
        }
        let me = self.ident.id;
        let mut n: Vec<NodeId> = st
            .udp_paths
            .keys()
            .filter(|id| !st.links.contains_key(*id) && st.records.get(*id).is_some_and(|r| r.info.udp_relay))
            .copied()
            .collect();
        if n.len() > NEIGHBORS_MAX {
            n.sort_by_cached_key(|p| pair_hash(&me, p));
            n.truncate(NEIGHBORS_MAX);
        }
        n.sort();
        n
    }

    /// After a link came up or went down: re-announce at once, as a new link is often followed
    /// by something that needs the newest record (a login with keys added since). With more
    /// links than a record lists, only if the record changes, and not more often than
    /// `LINK_ANNOUNCE_GAP`: while 200 nodes connect, each would send ~200 records to ~200 links.
    fn links_changed(self: &Arc<Self>, st: &mut State) {
        // At once in a small full mesh; with links on demand they come and go all the time.
        if st.links.len() <= NEIGHBORS_MAX && !self.on_demand(st) {
            self.announce(st);
            return;
        }
        if st.announce_pending
            || (self.neighbor_list(st) == st.my_neighbors
                && self.udp_neighbor_list(st) == st.my_udp_neighbors
                && self.endpoints(st) == st.my_endpoints)
        {
            return;
        }
        self.announce_soon(st);
    }

    /// Our GPU reservations changed: others see it at once - unless a local user changes them
    /// again and again, that costs the network one record every `LINK_ANNOUNCE_GAP`.
    fn leases_changed(self: &Arc<Self>, st: &mut State) {
        let now = Instant::now();
        let until = st.lease_announced.map_or(now, |t| t.max(now)) + LINK_ANNOUNCE_GAP;
        if until - now > LINK_ANNOUNCE_GAP * LEASE_BURST {
            return self.announce_soon(st);
        }
        st.lease_announced = Some(until);
        self.announce(st);
    }

    /// Announces now, or after `LINK_ANNOUNCE_GAP` since the last time.
    fn announce_soon(self: &Arc<Self>, st: &mut State) {
        if st.announce_pending {
            return;
        }
        let since = st.last_announce.map_or(LINK_ANNOUNCE_GAP, |t| t.elapsed());
        if since >= LINK_ANNOUNCE_GAP {
            self.announce(st);
            return;
        }
        st.announce_pending = true;
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(LINK_ANNOUNCE_GAP - since).await;
            let mut st = me.state.lock().unwrap();
            if st.announce_pending {
                me.announce(&mut st);
            }
        });
    }

    /// Signs our record anew (both versions), and our details when they changed. Returns
    /// whether the details are new.
    fn resign(&self, st: &mut State) -> bool {
        let neighbors = self.neighbor_list(st);
        st.my_neighbors = neighbors.clone();
        st.my_udp_neighbors = self.udp_neighbor_list(st);
        st.my_endpoints = self.endpoints(st);
        st.my_udp = self.udp_candidates(st);
        st.my_udp6 = self.udp6_candidates();
        // Two versions: the full record for older nodes, and the core one after it.
        st.my_seq = now_ms().max(st.my_seq + 2);
        st.my_ssh_keys = st.local_ssh_keys.clone();
        let info = NodeInfo {
            id: self.ident.id,
            noise_pub: self.ident.noise_pub,
            name: st.my_name.clone(),
            endpoints: st.my_endpoints.clone(),
            neighbors,
            udp_neighbors: st.my_udp_neighbors.clone(),
            udp_relay: true,
            udp_gossip: true,
            seq: st.my_seq - 1,
            net: self.net.clone(),
            version: crate::update::current(),
            tags: st.my_tags.clone(),
            inventory: st.inventory.clone(),
            lan: crate::net::local_lans()
                .into_iter()
                .map(|(_, ip, p)| format!("{ip}/{p}"))
                .take(16)
                .collect(),
            perf: {
                // Bounded, so a record always fits into one link message: closest peers first.
                let mut p: Vec<Perf> = st.perf.values().cloned().collect();
                p.sort_by_key(|x| (x.lan_ip.is_none(), x.rtt_us.unwrap_or(u32::MAX)));
                p.truncate(128);
                p.sort_by_key(|x| x.peer);
                p
            },
            objects: st.objects_ad.clone(),
            udp: st.my_udp.clone(),
            udp6: st.my_udp6.clone(),
            leases: Self::published_leases(st),
            ssh_host_key: st.my_ssh_host_key.clone(),
            login_user: st
                .login_user
                .clone()
                .or_else(|| (st.ssh_allow_all.len() == 1).then(|| st.ssh_allow_all[0].clone())),
            measured: st.measured,
            exit: st.exit_offer,
            ipv6: self.my_ip6.is_some(),
            digest: true,
            links: st.links.len() as u64,
            ssh_keys: st.my_ssh_keys.clone(),
            split: false,
            details: 0,
            ip_index: st.ip_index,
            lan_devices: st.lan_mine.clone(),
            quiet: self.is_app(),
            quiet_links: true,
        };
        let new_details = self.update_details(st, &info);
        let details_seq = st.my_details.as_ref().map_or(0, |(d, _)| d.seq);
        let mut core = info.core(details_seq);
        core.seq = st.my_seq;
        st.my_signed = Some(SignedInfo::sign(&core, &self.ident));
        st.my_full = Some(SignedInfo::sign(&info, &self.ident));
        new_details
    }

    /// Signs our details anew when something others act on changed (reservations, shared
    /// objects, a finished measurement, the GPUs, LAN paths), or every `DETAILS_EVERY` (load,
    /// memory, round trips). Returns whether it did.
    fn update_details(&self, st: &mut State, info: &NodeInfo) -> bool {
        let doc = info.details_doc(0);
        let gpus = |d: &NodeDetails| {
            d.inventory
                .as_ref()
                .map(|i| i.gpus.iter().map(|g| (g.index, g.name.clone())).collect::<Vec<_>>())
        };
        // Which peers we reach over a shared LAN (for NCCL), not how fast.
        let lans = |d: &NodeDetails| {
            d.perf
                .iter()
                .filter_map(|p| p.lan_ip.as_ref().map(|ip| (p.peer, ip.clone())))
                .collect::<Vec<_>>()
        };
        let due = match &st.my_details {
            None => true,
            Some((old, _)) => {
                old.leases != doc.leases
                    || old.objects != doc.objects
                    || old.measured != doc.measured
                    || gpus(old) != gpus(&doc)
                    || lans(old) != lans(&doc)
                    || st.my_details_at.is_none_or(|t| t.elapsed() >= DETAILS_EVERY)
            }
        };
        if !due {
            return false;
        }
        let seq = now_ms().max(st.my_details.as_ref().map_or(0, |(d, _)| d.seq + 1));
        let doc = info.details_doc(seq);
        let signed = SignedDetails::sign(&doc, &self.ident);
        st.my_details = Some((doc, signed));
        st.my_details_at = Some(Instant::now());
        true
    }

    /// How often our record goes out again when nothing changed: every `REANNOUNCE` while an
    /// older node is online (it decides who is online by fresh records), else `HEARTBEAT`.
    fn heartbeat(&self, st: &State) -> Duration {
        if st
            .records
            .values()
            .any(|r| !r.info.split && self.is_online(st, &r.info.id))
        {
            REANNOUNCE
        } else {
            HEARTBEAT
        }
    }

    /// Takes details apart from records (newer than 0.29.2): gets core records and details,
    /// never older nodes' full records of a node that splits them.
    fn splits(st: &State, id: &NodeId) -> bool {
        st.records.get(id).is_some_and(|r| r.info.split)
    }

    /// Our record as node `to` takes it.
    fn my_record_for(st: &State, to: &NodeId) -> Option<SignedInfo> {
        if Self::splits(st, to) {
            st.my_signed.clone()
        } else {
            st.my_full.clone()
        }
    }

    /// Another node's record for `to`: none if it is a core record and `to` doesn't take
    /// details apart (it would lose them; it gets the full record from the owner itself).
    fn record_for(st: &State, r: &Record, to: &NodeId) -> Option<SignedInfo> {
        (!r.info.split || Self::splits(st, to)).then(|| r.signed.clone())
    }

    /// Re-sign our record and push it to all neighbors.
    fn announce(&self, st: &mut State) {
        // A newer record would bring this node back where it was just forgotten.
        if self.leaving.load(Ordering::Relaxed) {
            return;
        }
        let new_details = self.resign(st);
        st.last_announce = Some(Instant::now());
        st.announce_pending = false;
        let core = frame(
            T_GOSSIP,
            &serde_json::to_vec(&vec![st.my_signed.clone().unwrap()]).unwrap(),
        );
        let full = frame(
            T_GOSSIP,
            &serde_json::to_vec(&vec![st.my_full.clone().unwrap()]).unwrap(),
        );
        let details = new_details
            .then(|| {
                st.my_details
                    .as_ref()
                    .map(|(_, s)| frame(T_DETAILS, &serde_json::to_vec(&vec![s]).unwrap()))
            })
            .flatten();
        for (id, l) in &st.links {
            if Self::splits(st, id) {
                Self::send_gossip(l, core.clone());
                if let Some(d) = details.as_ref().filter(|_| !Self::is_quiet(st, id)) {
                    Self::send_gossip(l, d.clone());
                }
            } else {
                Self::send_gossip(l, full.clone());
            }
        }
        // (UDP gossip peers all split.)
        for id in self.udp_gossip_peers(st) {
            self.send_peer(st, &id, core.clone());
            if let Some(d) = &details {
                self.send_peer(st, &id, d.clone());
            }
        }
    }

    /// The nodes we exchange records with over UDP: a working UDP path but no link (a node
    /// TCP doesn't get through to would hear nothing of the others otherwise).
    fn udp_gossip_peers(&self, st: &State) -> Vec<NodeId> {
        st.udp_paths
            .iter()
            .filter(|(id, p)| {
                p.usable()
                    && !st.links.contains_key(*id)
                    && st.records.get(*id).is_some_and(|r| r.info.udp_gossip)
                    && Self::admitted(st, id)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Sends gossip (records, details, digests, wants) to `peer`: over the link, or else its
    /// UDP path.
    fn send_peer(&self, st: &State, peer: &NodeId, f: Vec<u8>) {
        if let Some(l) = st.links.get(peer) {
            Self::send_gossip(l, f);
        } else if st.records.get(peer).is_some_and(|r| r.info.udp_gossip)
            && let Some((addr, datagrams)) = self.udp_relay_datagrams(st, peer, &f)
            && let Some(sock) = self.udp_socket(&addr)
        {
            for d in datagrams {
                let _ = sock.try_send_to(&d, addr);
            }
        }
    }

    /// Queues gossip for a link unless its queue is long already (see `GOSSIP_QUEUE`).
    fn send_gossip(l: &LinkEntry, f: Vec<u8>) {
        if l.tx.max_capacity() - l.tx.capacity() < GOSSIP_QUEUE {
            let _ = l.tx.try_send(f);
        }
    }

    /// Whether `id` exchanges digests (so it needs a record from a few nodes, not all).
    fn digests(st: &State, id: &NodeId) -> bool {
        st.records.get(id).is_some_and(|r| r.info.digest)
    }

    /// The links a record that arrived from `from` goes on to: not its owner, nor the nodes
    /// the owner has a link to (it sent the record to them itself); of the others every node
    /// of an older version, and `FANOUT` random ones of the rest.
    fn gossip_targets(&self, st: &State, info: &NodeInfo, from: NodeId) -> Vec<NodeId> {
        use rand::seq::SliceRandom;
        let mut old = vec![];
        let mut new = vec![];
        for id in st.links.keys() {
            // A phone fetches what's new itself, with its digest every few minutes.
            if *id == from || *id == info.id || info.neighbors.contains(id) || Self::is_quiet(st, id) {
                continue;
            }
            if Self::digests(st, id) {
                new.push(*id);
            } else {
                old.push(*id);
            }
        }
        // The owner sent the record to all its links itself. When its record lists all of them,
        // the nodes above are exactly the ones still missing it. When the list is cut short
        // (NEIGHBORS_MAX), only the share of the other nodes it has no link to is: about none
        // in a full mesh (the digests find the rest), all in a sparse one.
        if (info.links as usize) > info.neighbors.len() {
            // The other nodes we know, and the owner's links to them (not to us).
            let others = st.records.len().saturating_sub(1).max(1) as f64;
            let to_us = usize::from(st.links.contains_key(&info.id));
            let linked = (info.links as usize).saturating_sub(to_us) as f64;
            let missing = ((others - linked) / others).clamp(0.0, 1.0);
            // Nodes of an older version have no digests to catch up with: they always get it.
            if !rand::Rng::gen_bool(&mut rand::thread_rng(), missing) {
                return old;
            }
        }
        new.shuffle(&mut rand::thread_rng());
        new.truncate(FANOUT);
        old.extend(new);
        old
    }

    fn broadcast(&self, st: &State, f: &[u8], except: Option<NodeId>) {
        for (id, l) in &st.links {
            if Some(*id) != except {
                let _ = l.tx.try_send(f.to_vec());
            }
        }
        // Admissions, rosters, bans and key rotations also to the nodes only UDP reaches
        // (pings are for links).
        if f.first() != Some(&T_PING) {
            for id in self.udp_gossip_peers(st) {
                if Some(id) != except {
                    self.send_peer(st, &id, f.to_vec());
                }
            }
        }
    }

    // ----------------------------------------------------------------------------- gossip

    /// Accepts a record if it is valid and newer than what we have. Returns true if it changed.
    fn ingest(&self, st: &mut State, signed: SignedInfo, live: bool) -> bool {
        self.ingest_id(st, signed, live).is_some()
    }

    /// `ingest`, returning the node whose record changed.
    fn ingest_id(&self, st: &mut State, signed: SignedInfo, live: bool) -> Option<NodeId> {
        // Copies of a record we have already (gossip brings some) cost no signature check.
        if let Some((id, seq)) = signed.peek()
            && st.records.get(&id).is_some_and(|r| r.info.seq >= seq)
        {
            return None;
        }
        // A node announcing new versions faster than `RECORD_RATE` (any member could, each
        // version checked and passed on by every node): the excess is dropped; the digests
        // bring the newest version a little later.
        if live
            && let Some((id, _)) = signed.peek()
            && Self::record_tokens(st, &id) < 1.0
        {
            debug!("dropping a record of {id}: too many new versions");
            return None;
        }
        let info = match signed.verify(&self.net) {
            Ok(i) => i,
            Err(e) => {
                debug!("dropping invalid record: {e}");
                return None;
            }
        };
        if info.id == self.ident.id {
            // An old incarnation of ourselves is still floating around; outrun it.
            if info.seq >= st.my_seq {
                st.my_seq = info.seq + 1;
            }
            return None;
        }
        if let Some(old) = st.records.get(&info.id)
            && old.info.seq >= info.seq
        {
            return None;
        }
        if st.forgotten.get(&info.id).is_some_and(|f| f.seq >= info.seq) {
            return None;
        }
        if st.banned.contains_key(&info.id) {
            return None;
        }
        if !Self::admitted(st, &info.id) {
            return None; // managed network, and this node has no admission (yet)
        }
        // In an open network anyone with the key can make identities: new ones only at a
        // rate, and not without end (the others come with later digests).
        if live && !Self::managed(st) && !st.records.contains_key(&info.id) {
            if st.records.len() >= MAX_OPEN_NODES {
                debug!("dropping a record of {}: {MAX_OPEN_NODES} nodes already", info.id);
                return None;
            }
            let t = st.new_nodes.map_or(NEW_NODES_BURST, |(t, at)| {
                (t + at.elapsed().as_secs_f32() * NEW_NODES_RATE).min(NEW_NODES_BURST)
            });
            if t < 1.0 {
                debug!("dropping a record of {}: too many new nodes at once", info.id);
                return None;
            }
            st.new_nodes = Some((t - 1.0, Instant::now()));
        }
        if live && info.seq > now_ms() + 3_600_000 {
            debug!("dropping record from the future for {}", info.id);
            return None;
        }
        if !st.records.contains_key(&info.id) {
            info!("discovered node {} ({}) at {}", info.name, info.id, info.ip());
        }
        st.ciphers.remove(&info.id);
        st.udp_keys.remove(&info.id);
        let id = info.id;
        // A record we see for the first time may be stale (relayed from someone's memory), so
        // it only proves the node is alive once a newer version follows (every REANNOUNCE).
        // Directly linked nodes count as online anyway. This does not depend on clocks.
        let seen_before = st.records.contains_key(&id);
        // The details we have (perhaps of an older version) stay until newer ones come.
        let details = if info.split {
            st.records.get(&id).and_then(|r| r.details.clone())
        } else {
            None
        };
        let mut info = info;
        if let Some((d, _)) = &details {
            info.apply(d);
        }
        let first_seen = st.records.get(&id).map_or_else(Instant::now, |r| r.first_seen);
        st.records.insert(
            id,
            Record {
                first_seen,
                info,
                signed,
                details,
                last_heard: (live && seen_before).then(Instant::now),
                renewed: (live && seen_before).then(Instant::now),
            },
        );
        if live {
            let t = Self::record_tokens(st, &id);
            st.record_rate.insert(id, (t - 1.0, Instant::now()));
        }
        Some(id)
    }

    /// New versions of `id`'s record we would still take now (`RECORD_BURST`, `RECORD_RATE`).
    fn record_tokens(st: &State, id: &NodeId) -> f32 {
        tokens(&st.record_rate, id)
    }

    fn handle_gossip(&self, from: NodeId, payload: &[u8]) {
        let Ok(list) = serde_json::from_slice::<Vec<SignedInfo>>(payload) else {
            return;
        };
        // Which node and version each one is, read before taking the lock.
        let list: Vec<(Option<(NodeId, u64)>, SignedInfo)> = list.into_iter().map(|s| (s.peek(), s)).collect();
        let mut st = self.state.lock().unwrap();
        let mut changed = vec![];
        // Most records only bring a newer seq, load or measurements: routes, addresses and
        // names need recomputing (O(N^2)) only when what they're made of changed. The tick
        // recomputes them anyway every 10 s.
        let mut structural = false;
        for (peek, s) in list {
            // Copies of what we have, and nodes over their rate, cost nothing more.
            if let Some((id, seq)) = peek
                && (st.records.get(&id).is_some_and(|r| r.info.seq >= seq) || Self::record_tokens(&st, &id) < 1.0)
            {
                continue;
            }
            let before = self.shape(&st, &s);
            if let Some(id) = self.ingest_id(&mut st, s.clone(), true) {
                structural |= before != self.shape_of(&st, &id);
                changed.push((id, s));
            }
        }
        if !changed.is_empty() {
            if structural {
                self.rebuild(&mut st);
            }
            // Onwards to a few nodes (all older ones); the seq check above stops loops.
            let mut out: HashMap<NodeId, Vec<SignedInfo>> = HashMap::new();
            let mut want = vec![];
            for (id, s) in changed {
                let Some(r) = st.records.get(&id) else {
                    continue;
                };
                for to in self.gossip_targets(&st, &r.info, from) {
                    if !r.info.split || Self::splits(&st, &to) {
                        out.entry(to).or_default().push(s.clone());
                    }
                }
                if Self::details_missing(r) {
                    want.extend(id.0);
                }
            }
            // Its details come apart: from where the record came, which has them (or soon). A
            // phone does without.
            if !want.is_empty() && Self::splits(&st, &from) && !self.is_app() {
                self.send_peer(&st, &from, frame(T_WANT_DETAILS, &want));
            }
            for (to, recs) in out {
                for f in gossip_frames(&recs) {
                    self.send_peer(&st, &to, f);
                }
            }
            drop(st);
            if structural {
                self.update_hosts();
            }
        }
    }

    /// What routes, addresses, names, logins and known_hosts are made of, of a record we have
    /// for the node of `s` (None for a node new to us): the record without what changes with
    /// every heartbeat (seq, load, measurements, links count), and whether the node is online.
    fn shape(&self, st: &State, s: &SignedInfo) -> Option<String> {
        // The record's id without verifying: only to find the old record to compare with.
        let (id, _) = s.peek()?;
        self.shape_of(st, &id)
    }

    fn shape_of(&self, st: &State, id: &NodeId) -> Option<String> {
        let r = st.records.get(id)?;
        let mut i = r.info.clone();
        i.seq = 0;
        i.details = 0;
        i.measured = 0;
        i.links = 0;
        i.perf.clear();
        i.inventory = None;
        let online = self.is_online(st, id);
        Some(format!("{online}|{}", serde_json::to_string(&i).unwrap_or_default()))
    }

    /// Our digest: (id, seq) of every record we have, our own included.
    /// With `liveness` (`T_DIGEST2`), also how long ago we last heard from each node.
    fn digest_frame(&self, st: &State, liveness: bool) -> Vec<u8> {
        let mut d = Vec::with_capacity((st.records.len() + 1) * 42);
        for (id, seq, age) in st
            .records
            .values()
            .map(|r| (r.info.id, r.info.seq, self.heard_ago(st, r)))
            .chain(std::iter::once((self.ident.id, st.my_seq, 0)))
        {
            d.extend_from_slice(&id.0);
            d.extend_from_slice(&seq.to_be_bytes());
            if liveness {
                d.extend_from_slice(&age.to_be_bytes());
            }
        }
        frame(if liveness { T_DIGEST2 } else { T_DIGEST }, &d)
    }

    /// Seconds since we last heard from the node of `r` (0 while linked, `u16::MAX` for never).
    /// Rounded up: passed from node to node, it never makes a node seem alive for longer.
    fn heard_ago(&self, st: &State, r: &Record) -> u16 {
        let id = &r.info.id;
        if st.links.contains_key(id)
            || st
                .udp_paths
                .get(id)
                .is_some_and(|p| p.last_rx.elapsed() < udp::PATH_TIMEOUT)
        {
            return 0;
        }
        r.last_heard.map_or(u16::MAX, |t| {
            (t.elapsed().as_millis().div_ceil(1000)).min(u16::MAX as u128 - 1) as u16
        })
    }

    /// Sends the digest to one random neighbor that understands it.
    fn send_digest(&self) {
        use rand::seq::IteratorRandom;
        let st = self.state.lock().unwrap();
        let udp = self.udp_gossip_peers(&st);
        let Some(to) = st
            .links
            .keys()
            .filter(|id| Self::digests(&st, id) && (self.is_app() || !Self::is_quiet(&st, id)))
            .chain(udp.iter())
            .choose(&mut rand::thread_rng())
            .copied()
        else {
            return;
        };
        let f = self.digest_frame(&st, Self::splits(&st, &to));
        // One link message holds the digest of ~1500 nodes; a larger one would end the link.
        if f.len() > crate::link::MAX_PLAINTEXT {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| warn!("{} nodes: too many for one digest, digests are off", st.records.len()));
            return;
        }
        self.send_peer(&st, &to, f);
    }

    /// A neighbor's digest: send it what is newer here, ask for what is newer there.
    /// Whether a digest from `from` is answered now (`DIGEST_REPLY_GAP`).
    fn digest_due(&self, from: &NodeId) -> bool {
        let mut st = self.state.lock().unwrap();
        let st = &mut *st;
        let at = match st.links.get_mut(from) {
            Some(l) => &mut l.digest_at,
            None if st.udp_paths.contains_key(from) => {
                &mut st.udp_gossip.entry(*from).or_insert((None, (Instant::now(), 0))).0
            }
            None => return false,
        };
        if at.is_some_and(|t| t.elapsed() < DIGEST_REPLY_GAP) {
            return false;
        }
        *at = Some(Instant::now());
        true
    }

    fn handle_digest(&self, from: NodeId, payload: &[u8]) {
        if !self.digest_due(&from) {
            return;
        }
        let theirs: HashMap<NodeId, u64> = payload
            .as_chunks::<40>()
            .0
            .iter()
            .map(|c| {
                (
                    crate::keys::Key32(c[..32].try_into().unwrap()),
                    u64::from_be_bytes(c[32..].try_into().unwrap()),
                )
            })
            .collect();
        self.digest_reply(from, theirs);
    }

    /// `T_DIGEST2`: the digest, and when the neighbor last heard from each node. That keeps
    /// nodes without a link to us online here between their (rare) records.
    fn handle_digest2(&self, from: NodeId, payload: &[u8]) {
        if !self.digest_due(&from) {
            return;
        }
        let entries: Vec<(NodeId, u64, u16)> = payload
            .as_chunks::<42>()
            .0
            .iter()
            .map(|c| {
                (
                    crate::keys::Key32(c[..32].try_into().unwrap()),
                    u64::from_be_bytes(c[32..40].try_into().unwrap()),
                    u16::from_be_bytes(c[40..].try_into().unwrap()),
                )
            })
            .collect();
        {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            for (id, _, age) in &entries {
                if *age == u16::MAX {
                    continue;
                }
                let Some(at) = now.checked_sub(Duration::from_secs(u64::from(*age))) else {
                    continue;
                };
                if let Some(r) = st.records.get_mut(id)
                    // (or one signed recently, by its time: a record seen first after a restart)
                    && (r.renewed.is_some_and(|t| t.elapsed() < VOUCHED_FOR)
                        || r.info.seq > now_ms().saturating_sub(VOUCHED_FOR.as_millis() as u64))
                    && r.last_heard.is_none_or(|t| t < at)
                {
                    r.last_heard = Some(at);
                }
            }
        }
        self.digest_reply(from, entries.into_iter().map(|(id, seq, _)| (id, seq)).collect());
        // A phone gets no digests otherwise: who is alive, in return for its own.
        let st = self.state.lock().unwrap();
        if !self.is_app() && Self::is_quiet(&st, &from) {
            let f = self.digest_frame(&st, Self::splits(&st, &from));
            if f.len() <= crate::link::MAX_PLAINTEXT {
                self.send_peer(&st, &from, f);
            }
        }
    }

    fn digest_reply(&self, from: NodeId, theirs: HashMap<NodeId, u64>) {
        let st = self.state.lock().unwrap();
        let settled = now_ms().saturating_sub(DIGEST_GRACE_MS);
        let mut give: Vec<SignedInfo> = st
            .records
            .values()
            .filter(|r| r.info.seq < settled && theirs.get(&r.info.id).is_none_or(|s| *s < r.info.seq))
            .filter_map(|r| Self::record_for(&st, r, &from))
            .collect();
        if st.my_seq < settled && theirs.get(&self.ident.id).is_none_or(|s| *s < st.my_seq) {
            give.extend(Self::my_record_for(&st, &from));
        }
        let want: Vec<u8> = theirs
            .iter()
            .filter(|(id, seq)| {
                **id != self.ident.id
                    && **seq < settled
                    && st.records.get(id).is_none_or(|r| r.info.seq < **seq)
                    && !st.banned.contains_key(id)
                    && st.forgotten.get(id).is_none_or(|f| f.seq < **seq)
            })
            .flat_map(|(id, _)| id.0)
            .collect();
        for f in gossip_frames(&give) {
            self.send_peer(&st, &from, f);
        }
        if !want.is_empty() {
            self.send_peer(&st, &from, frame(T_WANT, &want));
        }
        // Details that went missing on the way: the neighbor may have them.
        if Self::splits(&st, &from) && !self.is_app() {
            let want: Vec<u8> = st
                .records
                .values()
                .filter(|r| Self::details_missing(r))
                .flat_map(|r| r.info.id.0)
                .collect();
            if !want.is_empty() {
                self.send_peer(&st, &from, frame(T_WANT_DETAILS, &want));
            }
        }
    }

    /// A neighbor asks for records after comparing digests.
    /// How many more records (or details) `from` may ask for now (`ASK_WINDOW`); counts them.
    fn ask_room(st: &mut State, from: &NodeId, asked: usize) -> usize {
        let budget = 2 * st.records.len() + 64;
        let window = match st.links.get_mut(from) {
            Some(l) => &mut l.asked,
            None if st.udp_paths.contains_key(from) => {
                &mut st.udp_gossip.entry(*from).or_insert((None, (Instant::now(), 0))).1
            }
            None => return 0,
        };
        if window.0.elapsed() >= ASK_WINDOW {
            *window = (Instant::now(), 0);
        }
        let room = budget.saturating_sub(window.1).min(asked);
        window.1 += room;
        room
    }

    fn handle_want(&self, from: NodeId, payload: &[u8]) {
        let mut st = self.state.lock().unwrap();
        let mut asked = HashSet::new();
        let ids: Vec<[u8; 32]> = payload
            .as_chunks::<32>()
            .0
            .iter()
            .filter(|c| asked.insert(**c))
            .copied()
            .collect();
        // The rest comes with the next digest.
        let room = Self::ask_room(&mut st, &from, ids.len());
        let give: Vec<SignedInfo> = ids
            .iter()
            .take(room)
            .filter_map(|c| {
                let id = crate::keys::Key32(*c);
                if id == self.ident.id {
                    Self::my_record_for(&st, &from)
                } else {
                    st.records.get(&id).and_then(|r| Self::record_for(&st, r, &from))
                }
            })
            .collect();
        for f in gossip_frames(&give) {
            self.send_peer(&st, &from, f);
        }
    }

    /// The record names details newer than the ones we have.
    fn details_missing(r: &Record) -> bool {
        r.info.split && r.details.as_ref().map_or(0, |(d, _)| d.seq) < r.info.details
    }

    /// Details of nodes: kept with their records, and on to a few nodes, like records.
    fn handle_details(&self, from: NodeId, payload: &[u8]) {
        let Ok(list) = serde_json::from_slice::<Vec<SignedDetails>>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let mut out: HashMap<NodeId, Vec<SignedDetails>> = HashMap::new();
        for s in list {
            if let Some(id) = self.ingest_details(&mut st, s.clone()) {
                let info = &st.records[&id].info;
                // Not to phones: load, measurements and shared objects are no use there.
                for to in self.gossip_targets(&st, info, from) {
                    if Self::splits(&st, &to) && !Self::is_quiet(&st, &to) {
                        out.entry(to).or_default().push(s.clone());
                    }
                }
            }
        }
        for (to, list) in out {
            if let Some(l) = st.links.get(&to) {
                for f in details_frames(&list) {
                    Self::send_gossip(l, f);
                }
            }
        }
    }

    /// Takes details that are newer than the ones we have, of a node whose record splits
    /// them off. Returns the node.
    fn ingest_details(&self, st: &mut State, s: SignedDetails) -> Option<NodeId> {
        let (id, seq) = s.peek()?;
        let r = st.records.get(&id)?;
        if !r.info.split || r.details.as_ref().is_some_and(|(d, _)| d.seq >= seq) {
            return None;
        }
        if tokens(&st.details_rate, &id) < 1.0 {
            debug!("dropping details of {id}: too many new versions");
            return None;
        }
        let d = match s.verify(&self.net) {
            Ok(d) => d,
            Err(e) => {
                debug!("dropping invalid details: {e}");
                return None;
            }
        };
        let t = tokens(&st.details_rate, &id);
        st.details_rate.insert(id, (t - 1.0, Instant::now()));
        let r = st.records.get_mut(&id)?;
        r.info.apply(&d);
        r.details = Some((d, s));
        Some(id)
    }

    fn handle_want_details(&self, from: NodeId, payload: &[u8]) {
        let mut st = self.state.lock().unwrap();
        let mut asked = HashSet::new();
        let ids: Vec<[u8; 32]> = payload
            .as_chunks::<32>()
            .0
            .iter()
            .filter(|c| asked.insert(**c))
            .copied()
            .collect();
        let room = Self::ask_room(&mut st, &from, ids.len());
        let give: Vec<SignedDetails> = ids
            .iter()
            .take(room)
            .filter_map(|c| {
                let id = crate::keys::Key32(*c);
                if id == self.ident.id {
                    st.my_details.as_ref().map(|(_, s)| s.clone())
                } else {
                    st.records
                        .get(&id)
                        .and_then(|r| r.details.as_ref())
                        .map(|(_, s)| s.clone())
                }
            })
            .collect();
        for f in details_frames(&give) {
            self.send_peer(&st, &from, f);
        }
    }

    /// Everything we know, for a new link to `to`.
    /// For a node that takes details apart, only our own record and a digest instead of all
    /// records: it pulls what it doesn't have (a new node linking to N nodes would get all
    /// records N times, about 4 MB each at 200 nodes), and learns from the digest who is alive.
    fn full_table(&self, st: &State, to: &NodeId) -> Vec<Vec<u8>> {
        let split = Self::splits(st, to);
        let mut all: Vec<SignedInfo> = st
            .records
            .values()
            // Digest answers leave out the newest records (`DIGEST_GRACE_MS`): those come now.
            .filter(|r| !split || r.info.seq >= now_ms().saturating_sub(DIGEST_GRACE_MS))
            .filter_map(|r| Self::record_for(st, r, to))
            .collect();
        all.extend(Self::my_record_for(st, to));
        // Roster and admissions first: the records of invited nodes depend on them.
        let mut frames = self.admin_frames(st);
        frames.extend(self.doc_frames(st));
        frames.extend(gossip_frames(&all));
        if let Some(r) = &st.rotation {
            frames.splice(0..0, r.frames());
        }
        let forgotten: Vec<Forget> = st.forgotten.values().cloned().collect();
        for c in forgotten.chunks(256) {
            frames.push(frame(T_FORGET, &serde_json::to_vec(c).unwrap()));
        }
        if split {
            frames.extend(
                st.my_details
                    .as_ref()
                    .map(|(_, s)| frame(T_DETAILS, &serde_json::to_vec(&vec![s]).unwrap())),
            );
            frames.push(self.digest_frame(st, true));
        }
        // Too large for a link message (see send_digest): it would end the new link.
        frames.retain(|f| f.len() <= crate::link::MAX_PLAINTEXT);
        frames
    }

    // ----------------------------------------------------------------------------- ssh logins

    /// Settings of the built-in SSH server.
    pub fn ssh_config(&self) -> Arc<russh::server::Config> {
        self.ssh_cfg.clone()
    }

    /// Userspace mode: whether the built-in SSH server takes connections to port 22 (decided
    /// per connection: an sshd that starts later takes over).
    pub fn ssh_builtin_userspace(&self) -> bool {
        use crate::config::SshServer;
        match self.cfg.ssh_server {
            SshServer::Always => true,
            SshServer::Auto => !crate::userspace::listening_locally(22),
            SshServer::Never => false,
        }
    }

    /// Who answers port 22 here, published with our record (host key) - checked regularly.
    fn ssh_check(self: &Arc<Self>) {
        // Decided under the lock: a check that started before the listener came up must not
        // overwrite the result of one that started after.
        let mut st = self.state.lock().unwrap();
        let builtin = match self.io {
            PacketIo::Userspace(_) => self.ssh_builtin_userspace(),
            PacketIo::Tun(_) => self.ssh_listening.load(Ordering::Relaxed),
            PacketIo::App(_) => false,
        };
        let key = if builtin {
            Some(crate::sshserver::host_key_line(&self.ident))
        } else if crate::userspace::listening_locally(22) {
            // Asked again every 10 minutes (it may get new keys): the key it really presents.
            // Until the first answer, the ed25519 key from /etc/ssh.
            let due = st
                .sshd_probe
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(600));
            if due && !st.sshd_probing {
                st.sshd_probing = true;
                {
                    let me = self.clone();
                    tokio::spawn(async move {
                        let key = crate::sshserver::probe_host_key(22).await;
                        {
                            let mut st = me.state.lock().unwrap();
                            if key.is_none() {
                                debug!("ssh: the server on port 22 presented no host key");
                            }
                            st.sshd_probe = Some((Instant::now(), key));
                            st.sshd_probing = false;
                        }
                        me.ssh_check();
                    });
                }
            }
            match &st.sshd_probe {
                Some((_, Some(k))) => Some(k.clone()),
                _ => crate::sshserver::sshd_host_key(),
            }
        } else {
            st.sshd_probe = None;
            None
        };
        if st.my_ssh_host_key != key {
            if builtin && st.my_ssh_host_key.is_none() {
                info!(
                    "built-in SSH server active: ssh <user>@{}.{} (logins as set with meshvpn ssh allow)",
                    st.my_name,
                    crate::networks::suffix(&self.dir)
                );
            }
            st.my_ssh_host_key = key;
            if st.my_signed.is_some() {
                self.announce(&mut st);
            }
        }
    }

    /// Kernel mode: listen on the mesh address, port 22, if there is no sshd to do it (auto)
    /// or always (if the port is free). Retried, e.g. until the interface has its address.
    async fn ssh_listen_loop(self: Arc<Self>) {
        use crate::config::SshServer;
        let mut warned = false;
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            let wanted = match self.cfg.ssh_server {
                SshServer::Always => true,
                // An sshd starting after us would fail to bind 0.0.0.0:22: never take the port
                // where one is installed.
                _ => !crate::sshserver::sshd_installed() && !crate::userspace::listening_locally(22),
            };
            if wanted {
                match tokio::net::TcpListener::bind((self.my_ip, 22)).await {
                    Ok(l) => {
                        if let Some(ip6) = self.my_ip6 {
                            match tokio::net::TcpListener::bind((ip6, 22)).await {
                                Ok(l6) => {
                                    tokio::spawn(crate::sshserver::listen(self.clone(), l6));
                                }
                                Err(e) => info!("built-in SSH server: cannot listen on [{ip6}]:22: {e}"),
                            }
                        }
                        self.ssh_listening.store(true, Ordering::Relaxed);
                        self.ssh_check();
                        crate::sshserver::listen(self.clone(), l).await;
                    }
                    Err(e) if !warned => {
                        let msg = format!(
                            "built-in SSH server: cannot listen on {}:22: {e} (retrying)",
                            self.my_ip
                        );
                        if self.cfg.ssh_server == SshServer::Always {
                            warn!("{msg}");
                        } else {
                            info!("{msg}");
                        }
                        warned = true;
                    }
                    Err(_) => {}
                }
            }
            let pause = if attempts < 12 { 5 } else { 30 };
            tokio::time::sleep(Duration::from_secs(pause)).await;
        }
    }

    /// May the key `key` log in as `user`, coming from mesh address `ip`? Same rules as for
    /// sshd (authorized_keys below). Returns `user@node` of the matching key, or why not.
    pub fn ssh_login_check(
        &self,
        user: &str,
        ip: Ipv4Addr,
        key: &russh::keys::PublicKey,
    ) -> std::result::Result<String, String> {
        let access = self.ext_ssh_access();
        let st = self.state.lock().unwrap();
        let Some(rec) = st.ip_map.get(&ip).and_then(|id| st.records.get(id)) else {
            return Err(format!("{ip} is not a known mesh node"));
        };
        let node = &rec.info.name;
        if st.banned.contains_key(&rec.info.id) {
            return Err(format!("{node} is banned"));
        }
        // The extension's keys (only those without sshd options: those need sshd).
        for k in access
            .keys
            .iter()
            .filter(|k| k.user == user && k.from.contains(&ip) && k.options.is_empty())
        {
            if let Ok(pk) = russh::keys::PublicKey::from_openssh(&k.key)
                && pk.key_data() == key.key_data()
            {
                return Ok(format!("{} via {}", k.comment, rec.info.name));
            }
        }
        let all_rules = Self::ssh_rules(&st, &access);
        let in_scope = access.only.as_ref().is_none_or(|o| o.contains(&rec.info.id));
        if in_scope {
            for k in st.ssh_allow_keys.iter().filter(|k| k.users.iter().any(|u| u == user)) {
                if let Ok(pk) = russh::keys::PublicKey::from_openssh(&k.key)
                    && pk.key_data() == key.key_data()
                {
                    return Ok(format!("key {} via {node}", k.comment));
                }
            }
        }
        let everyone = in_scope && st.ssh_allow_all.iter().any(|u| u == user);
        let rules: Vec<_> = all_rules
            .iter()
            .filter(|r| r.node == rec.info.id && r.users.iter().any(|u| u == user))
            .collect();
        if !everyone && rules.is_empty() {
            return Err(format!(
                "no rule lets {node} log in as {user} (allow it: meshvpn ssh allow {node} --as {user})"
            ));
        }
        let allowed: Vec<&crate::proto::SshKey> = rec
            .info
            .ssh_keys
            .iter()
            .filter(|k| everyone || rules.iter().any(|r| r.from_user.as_ref().is_none_or(|u| *u == k.user)))
            .collect();
        for k in &allowed {
            if let Ok(pk) = russh::keys::PublicKey::from_openssh(&k.key)
                && pk.key_data() == key.key_data()
            {
                return Ok(format!("{}@{}", k.user, rec.info.name));
            }
        }
        let fp = key.fingerprint(russh::keys::HashAlg::Sha256);
        if rec.info.ssh_keys.is_empty() {
            return Err(format!(
                "{node} publishes no SSH keys (meshvpn older than 0.5 there, publish_ssh_keys = false, or no \
                 ~/.ssh/id_* keys of local users)"
            ));
        }
        if allowed.is_empty() {
            return Err(format!("the rules only allow users of {node} that publish no SSH key"));
        }
        let mut users: Vec<&str> = allowed.iter().map(|k| k.user.as_str()).collect();
        users.dedup();
        Err(format!(
            "{node} does not publish the offered key {fp} (it publishes keys of {}; only ~/.ssh/id_ed25519, \
             id_ecdsa and id_rsa of local users are published)",
            users.join(", ")
        ))
    }

    /// May the account's own authorized_keys let in someone coming from mesh address `ip`?
    /// Returns the node's name.
    pub fn ssh_own_keys_from(&self, ip: Ipv4Addr) -> Option<String> {
        if !self.cfg.ssh_authorized_keys || crate::ext::get().is_some() {
            return None;
        }
        let st = self.state.lock().unwrap();
        let rec = st.ip_map.get(&ip).and_then(|id| st.records.get(id))?;
        (!st.banned.contains_key(&rec.info.id)).then(|| rec.info.name.clone())
    }

    /// A refused login to the built-in SSH server, for doctor and `meshvpn ssh list`.
    pub fn ssh_refused(&self, text: String) {
        let mut st = self.state.lock().unwrap();
        st.ssh_refused.push_back((now_ms(), text));
        while st.ssh_refused.len() > 10 {
            st.ssh_refused.pop_front();
        }
    }

    /// What sshd asks (AuthorizedKeysCommand): keys that may log in as local `user`, each
    /// pinned to its node's mesh IP (which meshvpn guarantees can't be spoofed).
    pub fn authorized_keys(&self, user: &str) -> String {
        let access = self.ext_ssh_access();
        let st = self.state.lock().unwrap();
        let all_rules = Self::ssh_rules(&st, &access);
        let mut lines: Vec<String> = vec![];
        for rec in st.records.values() {
            let in_scope = access.only.as_ref().is_none_or(|o| o.contains(&rec.info.id));
            let everyone = in_scope && st.ssh_allow_all.iter().any(|u| u == user);
            let rules: Vec<_> = all_rules
                .iter()
                .filter(|r| r.node == rec.info.id && r.users.iter().any(|u| u == user))
                .collect();
            // Both addresses: ssh may come over either.
            let ip = format!("{},{}", rec.info.ip(), overlay_ip6(&self.net, &rec.info.id));
            if in_scope && !st.banned.contains_key(&rec.info.id) {
                for k in st.ssh_allow_keys.iter().filter(|k| k.users.iter().any(|u| u == user)) {
                    lines.push(format!("from=\"{ip}\" {} meshvpn:key:{}\n", k.key, k.comment));
                }
            }
            for k in &rec.info.ssh_keys {
                if everyone || rules.iter().any(|r| r.from_user.as_ref().is_none_or(|u| *u == k.user)) {
                    let line = format!("from=\"{ip}\" {} meshvpn:{}@{}\n", k.key, k.user, rec.info.name);
                    if !lines.contains(&line) {
                        lines.push(line);
                    }
                }
            }
        }
        let v6_of = |ip: Ipv4Addr| st.ip_map.get(&ip).map(|id| overlay_ip6(&self.net, id));
        for line in Self::ext_key_lines(&access, user, v6_of) {
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        lines.concat()
    }

    /// The accounts of this machine that `user` on node `from` may log in as by SSH (the rules
    /// of `authorized_keys` that name the node): what it may work with here as that user
    /// (volumes). Only a user that publishes a key could log in at all.
    #[cfg(target_os = "linux")]
    pub fn ssh_accounts(&self, from: &NodeId, user: &str) -> Vec<String> {
        let access = self.ext_ssh_access();
        let st = self.state.lock().unwrap();
        let Some(rec) = st.records.get(from) else {
            return vec![];
        };
        if st.banned.contains_key(from) || !access.only.as_ref().is_none_or(|o| o.contains(from)) {
            return vec![];
        }
        let keys: Vec<&str> = rec
            .info
            .ssh_keys
            .iter()
            .filter(|k| k.user == user)
            .map(|k| k.key.as_str())
            .collect();
        if keys.is_empty() {
            return vec![];
        }
        let mut out = st.ssh_allow_all.clone();
        for r in Self::ssh_rules(&st, &access) {
            if r.node == *from && r.from_user.as_ref().is_none_or(|u| u == user) {
                out.extend(r.users.iter().cloned());
            }
        }
        // Rules by key alone don't count: the SSH server checks that the client holds the key,
        // but here only the node speaks, and any node can publish someone else's public key.
        // An extension's key rule counts when it names this node's address.
        for k in &access.keys {
            if keys.contains(&k.key.as_str()) && k.from.contains(&rec.info.ip()) {
                out.push(k.user.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// This machine's login rules (limited by an extension, if it says so) and the extension's.
    fn ssh_rules(st: &State, access: &crate::ext::SshAccess) -> Vec<crate::config::SshAllow> {
        st.ssh_allow
            .iter()
            .filter(|r| access.only.as_ref().is_none_or(|o| o.contains(&r.node)))
            .cloned()
            .collect()
    }

    /// Resolves `[user@]node` to a rule key.
    fn resolve_ssh_source(&self, st: &State, who: &str) -> Result<(NodeId, String, Option<String>)> {
        let (user, node) = match who.split_once('@') {
            Some((u, n)) => (Some(u.to_string()), n),
            None => (None, who),
        };
        if let Some(u) = &user
            && !crate::proto::valid_user(u)
        {
            bail!("invalid user name {u:?}");
        }
        let node = node.trim().to_lowercase();
        let mut matches: Vec<&Record> = st
            .records
            .values()
            .filter(|r| r.info.name == node || (node.len() >= 4 && r.info.id.hex().starts_with(&node)))
            .collect();
        matches.sort_by_key(|r| self.name_rank(st, r));
        // A permission must not land on whichever device took that name last.
        if matches.len() > 1 {
            let ids: Vec<String> = matches
                .iter()
                .map(|r| {
                    let state = if self.is_online(st, &r.info.id) {
                        "online"
                    } else {
                        "offline"
                    };
                    format!("  {} ({}, {state})", r.info.id.hex(), r.info.name)
                })
                .collect();
            bail!(
                "{} nodes match {node:?}. Say which one by its id, or by the user's SSH public key:\n{}",
                matches.len(),
                ids.join("\n")
            );
        }
        let Some(rec) = matches.first() else {
            bail!("no node named {node:?} (see meshvpn status)");
        };
        Ok((rec.info.id, rec.info.name.clone(), user))
    }

    fn save_ssh_rules(&self, st: &State) -> Result<()> {
        let mut cfg = Config::load(&self.dir)?;
        cfg.ssh_allow = st.ssh_allow.clone();
        cfg.ssh_allow_all = st.ssh_allow_all.clone();
        cfg.ssh_allow_keys = st.ssh_allow_keys.clone();
        cfg.save(&self.dir)
    }

    /// `meshvpn ssh allow [user@]node --as local-user...`
    pub fn ssh_allow(&self, who: &str, users: Vec<String>) -> Result<String> {
        if let Some(u) = users.iter().find(|u| !crate::proto::valid_user(u)) {
            bail!("invalid user name {u:?}");
        }
        let mut st = self.state.lock().unwrap();
        if is_everyone(who) {
            for u in &users {
                if !st.ssh_allow_all.contains(u) {
                    st.ssh_allow_all.push(u.clone());
                }
            }
            self.save_ssh_rules(&st)?;
            return Ok(format!(
                "every node of the network may now log in here as {} without a password \
                 (also nodes that join later)",
                users.join(", ")
            ));
        }
        if crate::proto::looks_like_ssh_key(who) {
            let msg = crate::config::SshAllowKey::allow(&mut st.ssh_allow_keys, who, &users)?;
            self.save_ssh_rules(&st)?;
            return Ok(msg);
        }
        let (node, name, from_user) = self.resolve_ssh_source(&st, who)?;
        let keys = st.records[&node]
            .info
            .ssh_keys
            .iter()
            .filter(|k| from_user.as_ref().is_none_or(|u| *u == k.user))
            .count();
        match st
            .ssh_allow
            .iter_mut()
            .find(|r| r.node == node && r.from_user == from_user)
        {
            Some(rule) => {
                for u in &users {
                    if !rule.users.contains(u) {
                        rule.users.push(u.clone());
                    }
                }
                rule.name = name.clone();
            }
            None => st.ssh_allow.push(crate::config::SshAllow {
                node,
                name: name.clone(),
                from_user: from_user.clone(),
                users: users.clone(),
            }),
        }
        self.save_ssh_rules(&st)?;
        let src = from_user
            .map(|u| format!("{u}@{name}"))
            .unwrap_or_else(|| format!("any user on {name}"));
        let mut msg = format!("{src} may now log in here as {} without a password", users.join(", "));
        if keys == 0 {
            msg.push_str(&format!(
                "\nnote: {name} publishes no SSH key for that user yet - create one there with `ssh-keygen` \
                 (it is picked up within a minute)"
            ));
        }
        Ok(msg)
    }

    /// `meshvpn ssh deny [user@]node [--as local-user...]` (no users = remove the rule).
    pub fn ssh_deny(&self, who: &str, users: Vec<String>) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        if is_everyone(who) {
            let before = st.ssh_allow_all.len();
            if users.is_empty() {
                st.ssh_allow_all.clear();
            } else {
                st.ssh_allow_all.retain(|u| !users.contains(u));
            }
            if st.ssh_allow_all.len() == before {
                bail!("no rule for everyone (see meshvpn ssh list)");
            }
            self.save_ssh_rules(&st)?;
            return Ok("updated password-less logins for everyone".into());
        }
        if crate::proto::looks_like_ssh_key(who) {
            let msg = crate::config::SshAllowKey::deny(&mut st.ssh_allow_keys, who, &users)?;
            self.save_ssh_rules(&st)?;
            return Ok(msg);
        }
        let (node, name, from_user) = match self.resolve_ssh_source(&st, who) {
            Ok(r) => r,
            // The node may be gone already, or its name not unique: match the rules.
            Err(_) => {
                let (u, n) = match who.split_once('@') {
                    Some((u, n)) => (Some(u.to_string()), n.to_string()),
                    None => (None, who.to_string()),
                };
                let n = n.trim().to_lowercase();
                let rules: Vec<_> = st
                    .ssh_allow
                    .iter()
                    .filter(|r| (r.name == n || (n.len() >= 4 && r.node.hex().starts_with(&n))) && r.from_user == u)
                    .collect();
                match rules[..] {
                    [] => bail!("no rule for {who} (see meshvpn ssh list)"),
                    [rule] => (rule.node, n, u),
                    _ => bail!("several rules match {who}: say which node by its id (see meshvpn ssh list)"),
                }
            }
        };
        let before = st.ssh_allow.clone();
        for rule in st
            .ssh_allow
            .iter_mut()
            .filter(|r| r.node == node && r.from_user == from_user)
        {
            if users.is_empty() {
                rule.users.clear();
            } else {
                rule.users.retain(|u| !users.contains(u));
            }
        }
        st.ssh_allow.retain(|r| !r.users.is_empty());
        if st.ssh_allow == before {
            bail!("no rule for {who} (see meshvpn ssh list)");
        }
        self.save_ssh_rules(&st)?;
        Ok(format!("updated password-less logins from {name}"))
    }

    pub fn ssh_list(&self) -> String {
        let st = self.state.lock().unwrap();
        let mut out = String::from("Password-less SSH logins into this machine:\n");
        let derived = (st.ssh_allow_all.len() == 1).then(|| st.ssh_allow_all[0].clone());
        if let Some(u) = st.login_user.clone().or(derived) {
            out.push_str(&format!(
                "  (others log in as {u} by default - meshvpn ssh default-user)\n"
            ));
        }
        if !st.ssh_allow_all.is_empty() {
            out.push_str(&format!(
                "  {:<32} -> {}\n",
                "everyone (all nodes)",
                st.ssh_allow_all.join(", ")
            ));
        }
        if st.ssh_allow.is_empty() && st.ssh_allow_all.is_empty() && st.ssh_allow_keys.is_empty() {
            out.push_str("  (none) - allow some with: sudo meshvpn ssh allow [user@]node --as <local user>\n");
        }
        for r in &st.ssh_allow {
            // Rules follow the node, also when it was renamed.
            let name = st.records.get(&r.node).map(|x| &x.info.name).unwrap_or(&r.name);
            let src = r
                .from_user
                .as_ref()
                .map(|u| format!("{u}@{name}"))
                .unwrap_or(format!("{name} (any user)"));
            let gone = if st.records.contains_key(&r.node) {
                ""
            } else {
                "  [node unknown/offline]"
            };
            out.push_str(&format!(
                "  {src:<32} -> {}  [id {}]{gone}\n",
                r.users.join(", "),
                r.node.short()
            ));
        }
        for k in &st.ssh_allow_keys {
            let fp = russh::keys::PublicKey::from_openssh(&k.key)
                .map(|p| p.fingerprint(russh::keys::HashAlg::Sha256).to_string())
                .unwrap_or_default();
            let label = if k.comment.is_empty() {
                "key".to_string()
            } else {
                format!("key {}", k.comment)
            };
            out.push_str(&format!(
                "  {label:<32} -> {}  [{fp}, from any node]\n",
                k.users.join(", ")
            ));
        }
        out.push_str("\nSSH keys this machine offers to other nodes:\n");
        let keys = &st.my_ssh_keys;
        if keys.is_empty() {
            out.push_str("  (none)\n");
        }
        for k in keys {
            let fp = russh::keys::PublicKey::from_openssh(&k.key)
                .map(|p| p.fingerprint(russh::keys::HashAlg::Sha256).to_string())
                .unwrap_or_default();
            out.push_str(&format!(
                "  {:<16} {:<12} {fp}\n",
                k.user,
                k.key.split(' ').next().unwrap_or("")
            ));
        }
        if !st.ssh_refused.is_empty() {
            out.push_str("\nRecently refused logins (built-in SSH server):\n");
            for (at, text) in &st.ssh_refused {
                out.push_str(&format!(
                    "  {} min ago: {text}\n",
                    now_ms().saturating_sub(*at) / 60_000
                ));
            }
        }
        out
    }

    /// Everything the SSH permission editor needs.
    pub fn ssh_overview(&self) -> SshOverview {
        let st = self.state.lock().unwrap();
        let mut nodes: Vec<SshSource> = st
            .records
            .values()
            .map(|r| {
                let mut users: Vec<String> = r.info.ssh_keys.iter().map(|k| k.user.clone()).collect();
                users.dedup();
                SshSource {
                    id: r.info.id,
                    name: r.info.name.clone(),
                    online: self.is_online(&st, &r.info.id),
                    users,
                }
            })
            .collect();
        nodes.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
        SshOverview {
            hostname: st.my_name.clone(),
            nodes,
            rules: st.ssh_allow.clone(),
            allow_all: st.ssh_allow_all.clone(),
        }
    }

    /// Replaces all rules (the permission editor saves everything at once).
    pub fn ssh_set_rules(&self, rules: Vec<crate::config::SshAllow>, allow_all: Vec<String>) -> Result<()> {
        for r in &rules {
            if r.users.iter().chain(&r.from_user).any(|u| !crate::proto::valid_user(u)) {
                bail!("invalid user name in rule for {}", r.name);
            }
        }
        if allow_all.iter().any(|u| !crate::proto::valid_user(u)) {
            bail!("invalid user name in the rule for everyone");
        }
        let mut st = self.state.lock().unwrap();
        st.ssh_allow_all = allow_all;
        st.ssh_allow = rules.into_iter().filter(|r| !r.users.is_empty()).collect();
        self.save_ssh_rules(&st)
    }

    // ----------------------------------------------------------------------------- banning

    /// Drops a banned node: its record, its link and its address.
    fn ban_local(&self, st: &mut State, id: NodeId, name: &str) {
        if id == self.ident.id || st.banned.contains_key(&id) {
            return;
        }
        st.banned.insert(id, name.to_string());
        st.records.remove(&id);
        st.ciphers.remove(&id);
        if let Some(l) = st.links.remove(&id) {
            l.kill.notify_one();
        }
        warn!("banned node {name} ({id})");
    }

    /// Accepts a (newer) rotation: applies its bans and unseals our copy of the new key.
    fn apply_rotation(&self, st: &mut State, signed: SignedRotation) -> bool {
        let r = match signed.verify(&self.net) {
            Ok(r) => r,
            Err(e) => {
                debug!("dropping key rotation: {e}");
                return false;
            }
        };
        if st.banned.contains_key(&r.issuer) || !Self::is_admin(st, &r.issuer) {
            return false; // in managed networks only admins ban
        }
        if r.version < st.key_version {
            return false;
        }
        let own = r.issuer == self.ident.id || r.envelopes.iter().any(|e| e.to == self.ident.id);
        // Another part of the one we have, or one more that isn't for us: kept and passed on
        // (once: a copy coming back is known).
        let ours = |p: &&mut RotationParts| p.of(&r) && (p.has(r.part) || !own);
        let mut held = st.rotation.as_mut().filter(ours);
        if held.is_none() {
            held = st.rotation_pending.as_mut().filter(ours);
        }
        if let Some(held) = held {
            if !held.add(signed, r.clone()) {
                return false;
            }
            if !own && held.parts.len() == r.parts as usize && !held.seals_for(&self.ident.id) {
                warn!("the network key was changed and this node did not get the new one (banned?)");
            }
            for (id, name) in &r.banned {
                self.ban_local(st, *id, name);
            }
            self.save_keys(st);
            self.rebuild(st);
            return true;
        }
        let current = st.rotation.as_ref().map(|c| (c.version, c.issuer));
        let newer =
            r.version > st.key_version || (r.version == st.key_version && current < Some((r.version, r.issuer)));
        if !newer {
            return false;
        }
        for (id, name) in &r.banned {
            if *id == self.ident.id {
                warn!("this node was banned from the network");
            }
            self.ban_local(st, *id, name);
        }
        if r.issuer != self.ident.id {
            let Some(env) = r.envelopes.iter().find(|e| e.to == self.ident.id) else {
                if r.parts <= 1 {
                    // Not passed on: the nodes that got their key do that.
                    warn!("the network key was changed and this node did not get the new one (banned?)");
                    return false;
                }
                // (of two newer ones, the later: the one that will count)
                if st
                    .rotation_pending
                    .as_ref()
                    .is_some_and(|p| (p.version, p.issuer) > (r.version, r.issuer))
                {
                    return false;
                }
                st.rotation_pending = Some(RotationParts::new(signed, r));
                self.rebuild(st);
                return true;
            };
            match self.unseal(&r, env) {
                Some(key) => {
                    st.keys.insert(r.version, key);
                    st.key_version = r.version;
                    // Handshakes that failed with the old key may work now.
                    st.addr_backoff.clear();
                    info!("network key changed to version {} (after a ban)", r.version);
                }
                None => {
                    warn!("could not open the new network key");
                    return false;
                }
            }
        }
        let mut parts = RotationParts::new(signed, r);
        // (parts of one newer still wait on)
        if let Some(p) = st
            .rotation_pending
            .take_if(|p| (p.version, p.issuer) <= (parts.version, parts.issuer))
            && (p.version, p.issuer) == (parts.version, parts.issuer)
        {
            parts.parts.extend(p.parts);
        }
        st.rotation = Some(parts);
        self.save_keys(st);
        self.rebuild(st);
        true
    }

    fn unseal(&self, r: &Rotation, env: &Envelope) -> Option<[u8; 32]> {
        let key = self.ident.envelope_key(&r.issuer_noise, r.version);
        let nonce: [u8; 24] = crate::keys::unb64(&env.nonce).ok()?.try_into().ok()?;
        let sealed = crate::keys::unb64(&env.sealed).ok()?;
        let plain = XChaCha20Poly1305::new(&key.into())
            .decrypt(&XNonce::from(nonce), sealed.as_slice())
            .ok()?;
        plain.try_into().ok()
    }

    /// Persists keys and bans, so they survive restarts and new invites carry the new key.
    fn save_keys(&self, st: &State) {
        let res = (|| -> Result<()> {
            let mut cfg = Config::load(&self.dir)?;
            if cfg.network_id.is_empty() {
                cfg.network_id = self.net.clone();
            }
            let current = st.keys.get(&st.key_version).context("current key missing")?;
            cfg.network_key = crate::keys::b64(current);
            cfg.key_version = st.key_version;
            let mut old: Vec<_> = st.keys.iter().filter(|(v, _)| **v != st.key_version).collect();
            old.sort_by_key(|(v, _)| **v);
            cfg.old_keys = old
                .into_iter()
                .map(|(v, k)| crate::config::OldKey {
                    version: *v,
                    key: crate::keys::b64(k),
                })
                .collect();
            cfg.banned = st
                .banned
                .iter()
                .map(|(id, name)| crate::config::BannedNode {
                    id: *id,
                    name: name.clone(),
                })
                .collect();
            cfg.save(&self.dir)
        })();
        if let Err(e) = res {
            warn!("saving the new network key: {e:#}");
        }
    }

    fn handle_rotation(&self, from: NodeId, payload: &[u8]) {
        let Ok(signed) = serde_json::from_slice::<SignedRotation>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        if self.apply_rotation(&mut st, signed.clone()) {
            self.broadcast(&st, &frame(T_ROTATE, &serde_json::to_vec(&signed).unwrap()), Some(from));
            drop(st);
            self.save_state();
            self.update_hosts();
        }
    }

    /// `meshvpn ban NAME|ID`: bans the node everywhere and gives everyone else a new key.
    pub fn ban(&self, who: &str) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        if !Self::is_admin(&st, &self.ident.id) {
            bail!("only admins can ban in this managed network (see meshvpn admin status)");
        }
        let w = who.trim().to_lowercase();
        if w == st.my_name || (w.len() >= 4 && self.ident.id.hex().starts_with(&w)) {
            bail!("{w} is this node");
        }
        let targets: Vec<(NodeId, String)> = {
            let found: Vec<&Record> = st
                .records
                .values()
                .filter(|r| r.info.name == w || (w.len() >= 4 && r.info.id.hex().starts_with(&w)))
                .collect();
            if found.is_empty() {
                bail!("no node named {w:?} (see meshvpn status)");
            }
            // Several of that name: banning the wrong one would be hard to notice.
            Self::one_node(&found, &w)?;
            found.iter().map(|r| (r.info.id, r.info.name.clone())).collect()
        };
        for (id, name) in &targets {
            self.ban_local(&mut st, *id, name);
        }

        let version = st.key_version + 1;
        let new_key = crate::keys::random32();
        let envelopes: Vec<Envelope> = st
            .records
            .values()
            .map(|r| {
                let key = self.ident.envelope_key(&r.info.noise_pub, version);
                let mut nonce = [0u8; 24];
                rand::rngs::OsRng.fill_bytes(&mut nonce);
                let sealed = XChaCha20Poly1305::new(&key.into())
                    .encrypt(&XNonce::from(nonce), new_key.as_slice())
                    .expect("sealing");
                Envelope {
                    to: r.info.id,
                    nonce: crate::keys::b64(&nonce),
                    sealed: crate::keys::b64(&sealed),
                }
            })
            .collect();
        let members = envelopes.len();
        let rotation = RotationParts::make(
            Rotation {
                net: self.net.clone(),
                version,
                issuer: self.ident.id,
                issuer_noise: self.ident.noise_pub,
                banned: st.banned.iter().map(|(id, n)| (*id, n.clone())).collect(),
                envelopes,
                at: now_ms(),
                part: 0,
                parts: 1,
            },
            &self.ident,
        );
        st.keys.insert(version, new_key);
        st.key_version = version;
        st.addr_backoff.clear();
        let frames = rotation.frames();
        st.rotation = Some(rotation);
        st.rotation_pending = None;
        self.save_keys(&st);
        self.rebuild(&mut st);
        for f in &frames {
            self.broadcast(&st, f, None);
        }
        drop(st);
        self.save_state();
        self.update_hosts();
        let names: Vec<_> = targets.into_iter().map(|(_, n)| n).collect();
        Ok(format!(
            "banned {}. The network key was changed and sent to the other {members} member(s); \
             members that are offline now get it when they reconnect. Old invites no longer work - \
             create new ones with `meshvpn invite`.",
            names.join(", ")
        ))
    }

    // ----------------------------------------------------------------------------- forgetting

    /// Records a tombstone and drops the node if we only know that version or older. One from
    /// the network (`remote`) needs the signature of a member we know, in a managed network of
    /// an admin, and can't reach into the future (it would keep the node out for good).
    fn apply_forget(&self, st: &mut State, f: Forget, remote: bool) -> bool {
        if f.id == self.ident.id || st.forgotten.get(&f.id).is_some_and(|old| old.seq >= f.seq) {
            return false;
        }
        // A node that leaves the network forgets itself (`meshvpn leave`): any member may.
        let mut leaving = false;
        if remote {
            let now = now_ms();
            let Some(by) = f.signer() else { return false };
            leaving = by == f.id;
            let known = by == self.ident.id || st.records.contains_key(&by);
            if !known
                || !Self::admitted(st, &by)
                || (!leaving && !Self::is_admin(st, &by))
                || f.seq > f.at
                || f.at > now + 300_000
            {
                return false;
            }
            if !leaving {
                // Forgetting is for nodes that are gone: one that is online here stays (in an
                // open network every member may forget, so any of them could hide others).
                if self.is_online(st, &f.id) {
                    return false;
                }
                let have = st.records.get(&f.id).map(|r| r.info.seq);
                // Open network: only a version we know, so the node's next record brings it back.
                if st.roster.is_none() && have.is_some_and(|s| f.seq > s) {
                    return false;
                }
                // Tombstones of nodes we never knew: a bounded number.
                if have.is_none() && !st.forgotten.contains_key(&f.id) && st.forgotten.len() >= MAX_FORGOTTEN {
                    return false;
                }
            }
        }
        st.forgotten.insert(f.id, f.clone());
        if leaving && let Some(l) = st.links.remove(&f.id) {
            l.kill.notify_one();
        }
        if st.records.get(&f.id).is_some_and(|r| r.info.seq <= f.seq) && !st.links.contains_key(&f.id) {
            let r = st.records.remove(&f.id).unwrap();
            st.ciphers.remove(&f.id);
            info!("forgot node {} ({})", r.info.name, f.id);
        }
        true
    }

    fn handle_forget(&self, from: NodeId, payload: &[u8]) {
        let Ok(list) = serde_json::from_slice::<Vec<Forget>>(payload) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let changed: Vec<Forget> = list
            .into_iter()
            .filter(|f| self.apply_forget(&mut st, f.clone(), true))
            .collect();
        if !changed.is_empty() {
            self.rebuild(&mut st);
            self.broadcast(
                &st,
                &frame(T_FORGET, &serde_json::to_vec(&changed).unwrap()),
                Some(from),
            );
            drop(st);
            self.update_hosts();
        }
    }

    /// Forgets offline nodes everywhere in the network. Returns their names.
    fn forget_ids(&self, st: &mut State, ids: &[NodeId]) -> Vec<String> {
        let mut names = vec![];
        let mut sent = vec![];
        for id in ids {
            let Some(r) = st.records.get(id) else { continue };
            // Never dated before the version it forgets (that node's clock may run ahead).
            let f = Forget::sign(*id, r.info.seq, now_ms().max(r.info.seq), &self.ident);
            names.push(r.info.name.clone());
            if self.apply_forget(st, f.clone(), false) {
                sent.push(f);
            }
        }
        if !sent.is_empty() {
            self.rebuild(st);
            self.broadcast(st, &frame(T_FORGET, &serde_json::to_vec(&sent).unwrap()), None);
        }
        names
    }

    /// `meshvpn leave`: this node leaves the network. Admins hand over first: the last one can't
    /// leave (make another node admin first). The others forget this node; the CLI then stops
    /// meshvpn here and removes the configuration.
    pub fn leave(&self) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        let me = self.ident.id;
        let mut note = String::new();
        if let Some((_, r)) = st.roster.clone()
            && r.admins.contains(&me)
        {
            let others: Vec<NodeId> = r
                .admins
                .iter()
                .copied()
                .filter(|a| *a != me && !st.banned.contains_key(a))
                .collect();
            if others.is_empty() {
                bail!(
                    "this node is the only admin of the network - make another node admin first \
                     (sudo meshvpn admin add <node>), then leave"
                );
            }
            // Still a member until the forget arrives, so the others keep the link to hear it.
            let members = self.current_members(&st);
            self.publish_roster(&mut st, others.clone(), members)?;
            let names: Vec<String> = others
                .iter()
                .map(|id| st.records.get(id).map_or_else(|| id.short(), |r| r.info.name.clone()))
                .collect();
            note = format!(" (admins now: {})", names.join(", "));
        }
        self.leaving.store(true, Ordering::Relaxed);
        let f = Forget::sign(me, st.my_seq, now_ms().max(st.my_seq), &self.ident);
        self.broadcast(&st, &frame(T_FORGET, &serde_json::to_vec(&vec![f]).unwrap()), None);
        let told = st.links.len();
        Ok(match told {
            0 => format!("no node is connected: the others still list this node until one of them forgets it{note}"),
            _ => format!("told the network that this node leaves{note}"),
        })
    }

    /// How long a node has been offline (None = online).
    fn offline_for(&self, st: &State, id: &NodeId) -> Option<Duration> {
        if self.is_online(st, id) {
            return None;
        }
        let heard = st.records.get(id)?.last_heard.map(|t| t.elapsed());
        Some(heard.unwrap_or(self.started.elapsed()).saturating_sub(ONLINE_WINDOW))
    }

    /// `meshvpn forget NAME|ID` or `meshvpn forget --offline`.
    pub fn forget(&self, who: Option<&str>) -> Result<String> {
        self.forget_where(who, None, None)
    }

    /// How long a node has surely been offline, also for one not heard of since this start: its
    /// record was signed again at least every `HEARTBEAT` while it ran. None = online.
    fn offline_at_least(&self, st: &State, id: &NodeId) -> Option<Duration> {
        let d = self.offline_for(st, id)?;
        let r = st.records.get(id)?;
        if r.last_heard.is_some() {
            return Some(d);
        }
        let since_record =
            Duration::from_millis(now_ms().saturating_sub(r.info.seq)).saturating_sub(HEARTBEAT + ONLINE_WINDOW);
        Some(d.max(since_record))
    }

    /// `meshvpn forget --offline-since 70m`: the nodes offline for longer than that.
    /// Only nodes with tag `tag`, if given (e.g. the servers, not the people's laptops).
    pub fn forget_offline_since(&self, since: Duration, tag: Option<&str>) -> Result<String> {
        self.forget_where(None, Some(since), tag)
    }

    fn forget_where(&self, who: Option<&str>, since: Option<Duration>, tag: Option<&str>) -> Result<String> {
        let mut st = self.state.lock().unwrap();
        let ids: Vec<NodeId> = match who {
            None => st
                .records
                .keys()
                .copied()
                .filter(|id| match since {
                    Some(since) if !since.is_zero() => self.offline_at_least(&st, id).is_some_and(|d| d > since),
                    _ => !self.is_online(&st, id),
                })
                .filter(|id| tag.is_none_or(|t| st.records[id].info.tags.iter().any(|x| x == t)))
                .collect(),
            Some(w) => {
                let w = w.trim().to_lowercase();
                let matches: Vec<NodeId> = st
                    .records
                    .values()
                    .filter(|r| r.info.name == w || (w.len() >= 4 && r.info.id.hex().starts_with(&w)))
                    .map(|r| r.info.id)
                    .collect();
                if matches.is_empty() && w == st.my_name {
                    bail!("{w} is this node");
                }
                if matches.is_empty() {
                    bail!("no node named {w:?} (see meshvpn status)");
                }
                let offline: Vec<NodeId> = matches.iter().copied().filter(|id| !self.is_online(&st, id)).collect();
                if offline.is_empty() {
                    bail!("{w} is online - it would come right back (stop meshvpn on it first)");
                }
                offline
            }
        };
        let names = self.forget_ids(&mut st, &ids);
        let everywhere = Self::is_admin(&st, &self.ident.id);
        drop(st);
        self.update_hosts();
        Ok(match names.len() {
            0 => {
                let with_tag = tag.map(|t| format!(" with tag {t}")).unwrap_or_default();
                if since.is_some_and(|d| !d.is_zero()) {
                    format!("no node{with_tag} has been offline that long")
                } else {
                    format!("no offline nodes{with_tag} to forget")
                }
            }
            _ if everywhere => format!("forgot {} (on every node of the network)", names.join(", ")),
            _ => format!(
                "forgot {} here (in a managed network only an admin makes every node forget it)",
                names.join(", ")
            ),
        })
    }

    /// Who has each name (for `name_rank`). The node that has a name keeps it while it is online,
    /// whatever another node publishes (a newer record, an earlier admission); once it is
    /// offline, the name goes to one of that name that is online - so a machine set up again
    /// gets its name back from its old identity. A client (a user's computer) has a name only
    /// while no node publishes it.
    fn settle_names(&self, st: &mut State) {
        let mut by_name: HashMap<&str, Vec<&Record>> = HashMap::new();
        for r in st.records.values() {
            by_name.entry(&r.info.name).or_default().push(r);
        }
        let mut holders = HashMap::with_capacity(by_name.len());
        for (name, recs) in by_name {
            let wanting: Vec<NameWanted<_>> = recs
                .iter()
                .map(|r| NameWanted {
                    id: r.info.id,
                    client: Self::client_of(st, &r.info.id).is_some(),
                    // After a start nobody is online yet: `offline_for` counts from the start
                    // then, so the node that has the name has the same time to show up as it
                    // has after its last sign of life.
                    present: self.offline_for(st, &r.info.id).is_none_or(|d| d.is_zero()),
                    online: self.is_online(st, &r.info.id),
                    rank: self.new_holder_rank(st, r),
                })
                .collect();
            if let Some(h) = name_holder(st.name_holders.get(name).copied(), &wanting) {
                holders.insert(name.to_string(), h);
            }
        }
        st.name_holders = holders;
    }

    /// A machine that was set up again leaves its old identity behind under the same name. In a
    /// managed network only for one admitted after the old identity's last record (a reinstall
    /// joins anew): an existing member taking the name of one that is offline doesn't count.
    ///
    /// Nodes and clients (users' computers) apart: a client that is online never makes the
    /// others forget a node of its name.
    fn auto_forget(&self, st: &mut State) {
        let me = st.my_name.clone();
        let managed = Self::managed(st);
        let client = |id: &NodeId| Self::client_of(st, id).is_some();
        let mut newest: HashMap<(&str, bool), u64> = HashMap::new();
        newest.insert((&me, client(&self.ident.id)), u64::MAX);
        for r in st.records.values() {
            if self.is_online(st, &r.info.id) {
                let since = if managed {
                    st.claims.get(&r.info.id).map_or(0, |a| a.claim.at)
                } else {
                    r.info.seq
                };
                let e = newest.entry((&r.info.name, client(&r.info.id))).or_default();
                *e = (*e).max(since);
            }
        }
        let stale: Vec<NodeId> = st
            .records
            .values()
            .filter(|r| {
                newest
                    .get(&(r.info.name.as_str(), client(&r.info.id)))
                    .is_some_and(|&s| s > r.info.seq)
            })
            .filter(|r| self.offline_for(st, &r.info.id).is_some_and(|d| d > AUTO_FORGET_AFTER))
            .map(|r| r.info.id)
            .collect();
        if !stale.is_empty() {
            let names = self.forget_ids(st, &stale);
            info!("forgot replaced node(s): {}", names.join(", "));
        }
    }

    /// Sends a link frame towards `to`: over the link to it, or to the first hop of its route.
    /// One copy per hop, whatever the size of the network.
    fn send_toward(&self, st: &State, to: &NodeId, f: &[u8]) -> bool {
        let hop = if st.links.contains_key(to) {
            Some(*to)
        } else {
            self.next_hop(st, to)
        };
        hop.is_some_and(|h| self.to_hop(st, &h, f.to_vec()))
    }

    /// The next hop towards `dst`: the first of its route, or else - no route from what we know
    /// (records lag behind, or a part of the way is missing from them) - a node we have a direct
    /// path to that names a path to `dst`, or that `dst` names (it decides on from there).
    fn next_hop(&self, st: &State, dst: &NodeId) -> Option<NodeId> {
        self.next_hop_avoiding(st, dst, None)
    }

    /// `next_hop`, never back to `from` (where a relayed frame came from): with views of the
    /// network that lag behind, two nodes could each take the other for the way on.
    fn next_hop_avoiding(&self, st: &State, dst: &NodeId, from: Option<&NodeId>) -> Option<NodeId> {
        let usable = |h: &NodeId| {
            Some(h) != from
                && (st.links.contains_key(h)
                    || st.udp_paths.get(h).is_some_and(|p| p.usable())
                        && st.records.get(h).is_some_and(|r| r.info.udp_relay))
        };
        // Routes are made every few seconds: the UDP path a route starts with may have gone quiet since.
        if let Some(h) = st.routes.get(dst).filter(|h| usable(h)) {
            return Some(*h);
        }
        let names = |a: &NodeId, b: &NodeId| {
            st.records
                .get(a)
                .is_some_and(|r| r.info.neighbors.contains(b) || r.info.udp_neighbors.contains(b))
        };
        let mut hops: Vec<NodeId> = st
            .links
            .keys()
            .chain(st.udp_paths.keys())
            .filter(|h| *h != dst && (names(h, dst) || names(dst, h)) && usable(h) && Self::client_of(st, h).is_none())
            .copied()
            .collect();
        hops.sort();
        hops.first().copied()
    }

    /// What carries the routed frame `f` (data, ext, why) to the next hop: its link, or else its
    /// UDP path (sealed for it, `udp_relay_datagrams`).
    fn hop_carrier(&self, st: &State, hop: &NodeId, f: Vec<u8>) -> Option<Outgoing> {
        if let Some(l) = st.links.get(hop) {
            return Some(Outgoing::Link(l.tx.clone(), f));
        }
        let (addr, datagrams) = self.udp_relay_datagrams(st, hop, &f)?;
        Some(Outgoing::Udp(addr, datagrams))
    }

    /// Hands the routed frame `f` to the next hop (dropped when congested, like a network).
    fn to_hop(&self, st: &State, hop: &NodeId, f: Vec<u8>) -> bool {
        match self.hop_carrier(st, hop, f) {
            Some(Outgoing::Link(tx, f)) => tx.try_send(f).is_ok(),
            Some(Outgoing::Udp(addr, datagrams)) => {
                let Some(sock) = self.udp_socket(&addr) else {
                    return false;
                };
                for d in datagrams {
                    let _ = sock.try_send_to(&d, addr);
                }
                true
            }
            None => false,
        }
    }

    /// A link or a working UDP path to `id`.
    fn direct(&self, st: &State, id: &NodeId) -> bool {
        st.links.contains_key(id) || st.udp_paths.get(id).is_some_and(|p| p.usable())
    }

    /// A network too big for a link to every node (`FULL_MESH_MAX`).
    fn on_demand(&self, st: &State) -> bool {
        self.is_app() || st.records.len() > on_demand_limits().max
    }

    /// A phone (`NodeInfo::quiet`).
    fn is_quiet(st: &State, id: &NodeId) -> bool {
        st.records.get(id).is_some_and(|r| r.info.quiet)
    }

    /// A link that pings rarely: from a phone to an anchor that understands it, or to a phone.
    fn quiet_link(&self, st: &State, id: &NodeId) -> bool {
        Self::is_quiet(st, id) || (self.is_app() && st.records.get(id).is_some_and(|r| r.info.quiet_links))
    }

    /// Traffic to or from `id` lately (`talk_to`).
    fn talking_to(st: &State, id: &NodeId) -> bool {
        st.talking
            .get(id)
            .is_some_and(|t| t.elapsed() < on_demand_limits().idle)
    }

    /// A phone's anchors: online nodes others can dial, ones it has a link to already first.
    fn anchors(&self, st: &State) -> HashSet<NodeId> {
        let me = self.ident.id;
        let mut c: Vec<&Record> = st
            .records
            .values()
            .filter(|r| {
                let id = &r.info.id;
                *id != me
                    && !r.info.quiet
                    && !st.banned.contains_key(id)
                    && Self::client_of(st, id).is_none()
                    && self.is_online(st, id)
            })
            .collect();
        c.sort_by_key(|r| {
            (
                !r.info.quiet_links,
                r.info.endpoints.is_empty(),
                !st.links.contains_key(&r.info.id),
                std::cmp::Reverse(r.info.links),
                pair_hash(&me, &r.info.id),
            )
        });
        c.into_iter().take(PHONE_ANCHORS).map(|r| r.info.id).collect()
    }

    /// The links a big network keeps whether or not traffic flows: to the `RING_LINKS` nearest
    /// nodes by id on each side (both ends pick each other, so the ring holds even between
    /// nodes of which only one can be dialed), and to `RANDOM_LINKS` nodes others can dial,
    /// the ones whose pair hash with us is lowest (stable while nodes come and go). Clients
    /// relay nothing and are nobody's structural link; they pick theirs like everyone else.
    fn structural(&self, st: &State) -> HashSet<NodeId> {
        if self.is_app() {
            return self.anchors(st);
        }
        let me = self.ident.id;
        let eligible: Vec<NodeId> = st
            .records
            .keys()
            .filter(|id| {
                **id != me
                    && !st.banned.contains_key(*id)
                    && Self::client_of(st, id).is_none()
                    && !Self::is_quiet(st, id)
            })
            .copied()
            .collect();
        let mut ring: Vec<NodeId> = eligible.iter().filter(|id| self.is_online(st, id)).copied().collect();
        // Nobody online, as right after a restart: no neighbours to pick from, and nobody who sees
        // this node offline dials it. So every node with an address is wanted, until a link brings
        // the others' state (then the usual few, and the rest close after `UNWANTED_GRACE`).
        if ring.is_empty() {
            return eligible
                .into_iter()
                .filter(|id| st.records.get(id).is_some_and(|r| !r.info.endpoints.is_empty()))
                .collect();
        }
        let candidates = ring.clone();
        ring.push(me);
        ring.sort();
        let mut out = HashSet::new();
        if ring.len() > 1 {
            let at = ring.iter().position(|id| *id == me).unwrap_or(0);
            let n = ring.len();
            for d in 1..=on_demand_limits().ring.min(n - 1) {
                out.insert(ring[(at + d) % n]);
                out.insert(ring[(at + n - d) % n]);
            }
            out.remove(&me);
        }
        let mut far: Vec<NodeId> = candidates
            .into_iter()
            .filter(|id| !out.contains(id))
            .filter(|id| st.records.get(id).is_some_and(|r| !r.info.endpoints.is_empty()))
            .collect();
        far.sort_by_cached_key(|p| pair_hash(&me, p));
        out.extend(far.into_iter().take(on_demand_limits().random));
        out
    }

    /// Whether we want a link (or UDP path) to `id`: always in a small network; in a big one if
    /// it is structural or we talked to it lately.
    fn wanted(&self, st: &State, id: &NodeId) -> bool {
        // A phone: the link it keeps to us, or while traffic flows.
        if Self::is_quiet(st, id) && !self.is_app() {
            return st.links.contains_key(id) || Self::talking_to(st, id);
        }
        !self.on_demand(st)
            || st.structural.contains(id)
            || st
                .talking
                .get(id)
                .is_some_and(|t| t.elapsed() < on_demand_limits().idle)
    }

    /// Notes that we send to `id`: in a big network, a direct path to it comes up (at once if
    /// there was none) and stays while traffic flows.
    fn talk_to(&self, st: &mut State, id: &NodeId) {
        let now = Instant::now();
        let fresh = st
            .talking
            .insert(*id, now)
            .is_none_or(|t| now - t >= on_demand_limits().idle);
        if fresh && self.on_demand(st) && !st.links.contains_key(id) {
            self.want_now.notify_one();
        }
    }

    /// Direct paths (a link or UDP) to `ids` within `wait`, in a network that links nodes on
    /// demand (in a small one they are up anyway). Returns how many of them are direct.
    pub async fn open_paths(&self, ids: &[NodeId], wait: Duration) -> usize {
        let direct = |st: &State| {
            ids.iter()
                .filter(|id| st.links.contains_key(*id) || st.udp_paths.get(*id).is_some_and(|p| p.usable()))
                .count()
        };
        {
            let mut st = self.state.lock().unwrap();
            let known: Vec<NodeId> = ids
                .iter()
                .filter(|id| **id != self.ident.id && st.records.contains_key(*id))
                .copied()
                .collect();
            for id in &known {
                self.talk_to(&mut st, id);
            }
        }
        let until = Instant::now() + wait;
        let want = ids.iter().filter(|id| **id != self.ident.id).count();
        loop {
            let n = direct(&self.state.lock().unwrap());
            if n >= want || Instant::now() >= until {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Closes links we dialed that nothing wants any more (after `UNWANTED_GRACE`).
    fn close_unwanted(&self, st: &mut State) {
        let now = Instant::now();
        st.talking.retain(|_, t| now - *t < on_demand_limits().idle);
        let unwanted: HashSet<NodeId> = st.links.keys().filter(|id| !self.wanted(st, id)).copied().collect();
        for (id, l) in st.links.iter_mut() {
            if !l.outbound || !unwanted.contains(id) {
                l.unwanted_since = None;
                continue;
            }
            let since = *l.unwanted_since.get_or_insert(now);
            if now - since >= on_demand_limits().grace {
                debug!("closing the idle link to {id}");
                l.kill.notify_one();
            }
        }
    }

    fn is_online(&self, st: &State, id: &NodeId) -> bool {
        st.links.contains_key(id)
            || st
                .udp_paths
                .get(id)
                .is_some_and(|p| p.last_rx.elapsed() < udp::PATH_TIMEOUT)
            || st
                .records
                .get(id)
                .and_then(|r| r.last_heard)
                .is_some_and(|t| t.elapsed() < ONLINE_WINDOW)
    }

    /// Rebuilds the IP map and the routing table.
    fn rebuild(&self, st: &mut State) {
        let claims: Vec<(NodeId, Ipv4Addr, Instant)> = st
            .records
            .values()
            .map(|r| (r.info.id, r.info.ip(), r.first_seen))
            .collect();
        let (ip_map, conflicts) = assign_ips(claims.iter().copied(), self.my_ip, self.started, &mut st.burned_ips);
        // Ours is contested: the next candidate nobody claims, from the next start (at once, see tick).
        if st.burned_ips.contains(&self.my_ip) && st.next_ip_index == st.ip_index {
            let taken: HashSet<Ipv4Addr> = claims.iter().map(|(_, ip, _)| *ip).collect();
            let next = (st.ip_index + 1..IP_CANDIDATES).find(|&i| {
                let ip = overlay_ip_at(&self.ident.id, i);
                !taken.contains(&ip) && !st.burned_ips.contains(&ip)
            });
            match next {
                Some(i) => {
                    warn!(
                        "another node has this node's address {}: moving to {} (restarting)",
                        self.my_ip,
                        overlay_ip_at(&self.ident.id, i)
                    );
                    st.next_ip_index = i;
                }
                None => warn!(
                    "another node has this node's address {} and no other is free",
                    self.my_ip
                ),
            }
        }
        if conflicts != st.ip_conflicts {
            for (ip, owners) in &conflicts {
                let names: Vec<String> = owners
                    .iter()
                    .map(|id| format!("{} ({id})", st.records.get(id).map_or("?", |r| r.info.name.as_str())))
                    .collect();
                warn!(
                    "address conflict: {ip} is claimed by {}{} - no traffic to or from it (nodes from 0.31.1 on move to another address)",
                    names.join(", "),
                    if *ip == self.my_ip { " and this node" } else { "" }
                );
            }
        }
        st.ip_conflicts = conflicts;
        st.ip_of = ip_map.iter().map(|(ip, id)| (*id, *ip)).collect();
        st.ip_map = ip_map;
        self.lan_rebuild(st);
        let with_ipv6: Vec<NodeId> = st.records.values().filter(|r| r.info.ipv6).map(|r| r.info.id).collect();
        st.ip6_map = assign_ips6(with_ipv6.iter(), &self.net, self.my_ip6);
        self.sync_routes(st);
        st.id_prefix = st
            .records
            .keys()
            .map(|id| (id.0[..8].try_into().unwrap(), *id))
            .collect();

        // Breadth-first search over the neighbor lists of online nodes (links both ends name),
        // from our links. Then, for the nodes not reached that way, also over UDP paths both
        // ends name, from ours too: those come and go with traffic in a big network, and the
        // others hear of it late, so they only fill the gaps (nodes only UDP gets through to).
        let mut routes: HashMap<NodeId, NodeId> = HashMap::new();
        let mut order: Vec<NodeId> = vec![];
        let mut queue: VecDeque<NodeId> = st.links.keys().copied().collect();
        for n in &queue {
            routes.insert(*n, *n);
        }
        let links = |r: &NodeInfo| r.neighbors.clone();
        let both = |r: &NodeInfo| {
            r.neighbors
                .iter()
                .chain(r.udp_neighbors.iter())
                .copied()
                .collect::<Vec<_>>()
        };
        for udp in [false, true] {
            if udp {
                // (UDP paths only to nodes that take relay datagrams.)
                let relays = |id: &NodeId| st.records.get(id).is_some_and(|r| r.info.udp_relay);
                let mine: Vec<NodeId> = st
                    .udp_paths
                    .iter()
                    .filter(|(id, p)| p.usable() && relays(id))
                    .map(|(id, _)| *id)
                    .collect();
                queue = order.iter().copied().collect();
                for n in mine {
                    if routes.insert(n, n).is_none() {
                        queue.push_back(n);
                    }
                }
            }
            let edges = |r: &NodeInfo| if udp { both(r) } else { links(r) };
            while let Some(cur) = queue.pop_front() {
                if !udp {
                    order.push(cur);
                }
                let first = routes[&cur];
                let Some(rec) = st.records.get(&cur) else { continue };
                // Clients relay nothing: nobody is reached through one.
                if !self.is_online(st, &cur) || Self::client_of(st, &cur).is_some() {
                    continue;
                }
                // Only links both ends name: one node's word alone could pull traffic through it.
                for nb in edges(&rec.info) {
                    let mutual = st.records.get(&nb).is_some_and(|r| edges(&r.info).contains(&cur));
                    if mutual && nb != self.ident.id && !routes.contains_key(&nb) {
                        routes.insert(nb, first);
                        queue.push_back(nb);
                    }
                }
            }
        }
        st.routes = routes;
    }

    // ----------------------------------------------------------------------------- data path

    /// The replay check of an authentic packet from `src` (`replay`).
    fn replayed(&self, src: &NodeId, nonce: &[u8; 24]) -> replay::Verdict {
        // Only for packets that decrypted: one window per node we have (had) a record of.
        let mut st = self.state.lock().unwrap();
        st.replay.entry(*src).or_default().check(nonce)
    }

    fn cipher_for(&self, st: &mut State, peer: &NodeId) -> Option<XChaCha20Poly1305> {
        if let Some(c) = st.ciphers.get(peer) {
            return Some(c.clone());
        }
        let rec = st.records.get(peer)?;
        let key = self.ident.e2e_key(&rec.info.noise_pub, &self.net);
        let c = XChaCha20Poly1305::new(&key.into());
        st.ciphers.insert(*peer, c.clone());
        Some(c)
    }

    /// Encrypts an IP packet end-to-end for `dst` and hands it to the first hop.
    pub(crate) fn send_packet(&self, dst_ip: Ipv4Addr, pkt: &[u8]) {
        self.send_to(IpAddr::V4(dst_ip), pkt)
    }

    /// An IPv6 packet: only to nodes (no exit for IPv6).
    fn send_packet6(&self, dst_ip: Ipv6Addr, pkt: &[u8]) {
        self.send_to(IpAddr::V6(dst_ip), pkt)
    }

    fn send_to(&self, dst_ip: IpAddr, pkt: &[u8]) {
        match self.outgoing(dst_ip, pkt) {
            // Drop on congestion, like a real network.
            Some(Outgoing::Udp(addr, datagrams)) => {
                if let Some(sock) = self.udp_socket(&addr) {
                    for d in datagrams {
                        let _ = sock.try_send_to(&d, addr);
                    }
                }
            }
            Some(Outgoing::Link(tx, f)) => {
                let _ = tx.try_send(f);
            }
            None => {}
        }
    }

    /// Like `send_packet`, but waits for room instead of dropping (throughput tests).
    async fn send_packet_waiting(&self, dst_ip: Ipv4Addr, pkt: &[u8]) {
        match self.outgoing(IpAddr::V4(dst_ip), pkt) {
            Some(Outgoing::Udp(addr, datagrams)) => {
                if let Some(sock) = self.udp_socket(&addr) {
                    for d in datagrams {
                        let _ = sock.send_to(&d, addr).await;
                    }
                }
            }
            Some(Outgoing::Link(tx, f)) => {
                let _ = tx.send(f).await;
            }
            None => {}
        }
    }

    /// What carries `pkt` to `dst_ip`: straight over UDP if there is a direct path, else the
    /// first hop of the route (a direct link or a relay).
    fn outgoing(&self, dst_ip: IpAddr, pkt: &[u8]) -> Option<Outgoing> {
        let direct = {
            let mut st = self.state.lock().unwrap();
            let dst = self.node_for(&st, dst_ip)?;
            self.talk_to(&mut st, &dst);
            st.udp_paths
                .get(&dst)
                .is_some_and(|p| p.usable())
                .then(|| self.cipher_for(&mut st, &dst).map(|c| (dst, c)))
                .flatten()
        };
        if let Some((dst, cipher)) = direct
            && let Some((addr, datagrams)) = self.udp_datagrams(&dst, &cipher, pkt)
        {
            return Some(Outgoing::Udp(addr, datagrams));
        }
        let (dst, hop, cipher) = {
            let mut st = self.state.lock().unwrap();
            let dst = self.node_for(&st, dst_ip)?;
            let Some(hop) = self.next_hop(&st, &dst) else {
                debug!("no way to {dst}");
                return None;
            };
            let cipher = self.cipher_for(&mut st, &dst)?;
            (dst, hop, cipher)
        };
        let nonce = self.nonces.nonce();
        let ct = cipher.encrypt(&XNonce::from(nonce), pkt).ok()?;
        let mut f = Vec::with_capacity(1 + DATA_HDR + ct.len());
        f.push(T_DATA);
        f.extend_from_slice(&dst.0);
        f.extend_from_slice(&self.ident.id.0);
        f.push(DEFAULT_TTL);
        f.extend_from_slice(&nonce);
        f.extend_from_slice(&ct);
        let st = self.state.lock().unwrap();
        self.hop_carrier(&st, &hop, f)
    }

    /// Handles a data frame: returns the IP packet if it is for us, otherwise relays it.
    fn handle_data(&self, mut f: Vec<u8>, from: NodeId) -> Option<Vec<u8>> {
        if f.len() < 1 + DATA_HDR {
            return None;
        }
        let dst = NodeId::from_slice(&f[1..33]).ok()?;
        let src = NodeId::from_slice(&f[33..65]).ok()?;
        if dst != self.ident.id {
            // Relay for others. Contents are end-to-end encrypted; we can't read them.
            // A sender may set any TTL; we never pass on more than we would start with.
            let ttl = f[65].min(DEFAULT_TTL);
            if ttl <= 1 {
                return None;
            }
            f[65] = ttl - 1;
            let st = self.state.lock().unwrap();
            if Self::client_of(&st, &self.ident.id).is_some() {
                return None; // clients relay nothing
            }
            let Some(hop) = self.next_hop_avoiding(&st, &dst, Some(&from)) else {
                debug!("relay: no way on to {dst}");
                return None;
            };
            if !self.to_hop(&st, &hop, f) {
                debug!("relay: {hop} (towards {dst}) didn't take it");
            }
            return None;
        }
        let cipher = {
            let mut st = self.state.lock().unwrap();
            self.cipher_for(&mut st, &src)?
        };
        let nonce: [u8; 24] = f[66..90].try_into().ok()?;
        let pkt = cipher.decrypt(&XNonce::from(nonce), &f[1 + DATA_HDR..]).ok()?;
        // Anti-spoofing: the inner source address must belong to the sender (and only to it).
        if !self.source_ok(&src, &pkt) {
            return None;
        }
        // Each packet once (a relay could send it again).
        if self.replayed(&src, &nonce) == replay::Verdict::Replay {
            return None;
        }
        Some(pkt)
    }

    /// Hands an IP packet for this node to the kernel or the userspace stack.
    async fn deliver(&self, pkt: Vec<u8>) {
        // Throughput tests end here instead of in the kernel.
        if pkt.len() >= 20 + 21 && pkt[0] >> 4 == 4 && pkt[9] == BENCH_PROTO && pkt[20..24] == *BENCH_MAGIC {
            self.handle_ip_bench(&pkt);
            return;
        }
        // Only for us - or for the internet if we are an exit. Never into the LANs behind us
        // (the kernel would forward them wherever IP forwarding is on).
        if !self.may_deliver(&pkt) {
            return;
        }
        match &self.io {
            PacketIo::Tun(tun) => {
                let _ = tun.send(&pkt).await;
            }
            PacketIo::Userspace(tx) => {
                crate::userspace::offer(tx, pkt);
            }
            PacketIo::App(sink) => sink(&pkt),
        }
    }

    /// The node that gets packets for `ip`: the node with that address, or our exit.
    fn node_for(&self, st: &State, ip: IpAddr) -> Option<NodeId> {
        match ip {
            IpAddr::V4(v4) => st
                .ip_map
                .get(&v4)
                .copied()
                .or_else(|| Self::lan_gateway(st, v4))
                .or_else(|| self.exit_for(st, v4)),
            IpAddr::V6(v6) => st.ip6_map.get(&v6).copied(),
        }
    }

    /// The IPv4 mesh address of the node that has IPv6 mesh address `ip`: who a connection is
    /// from, whichever address it came over.
    pub fn mesh_ip_of6(&self, ip: Ipv6Addr) -> Option<Ipv4Addr> {
        let st = self.state.lock().unwrap();
        let id = st.ip6_map.get(&ip)?;
        st.ip_of.get(id).copied()
    }

    /// `id` is the only node with its IPv6 mesh address.
    pub(crate) fn owns_ip6(&self, id: &NodeId) -> bool {
        let st = self.state.lock().unwrap();
        st.ip6_map.get(&overlay_ip6(&self.net, id)) == Some(id)
    }

    pub fn my_ip(&self) -> Ipv4Addr {
        self.my_ip
    }

    /// Userspace mode: where a connection from the mesh to `port` here goes. The share server of
    /// a further network has its own address, as the first network's has 127.0.0.1.
    pub fn local_service(&self, port: u16) -> std::net::SocketAddr {
        let ip = match crate::networks::share_loopback(&self.dir) {
            Some(ip) if port == crate::share::PORT => ip,
            _ => Ipv4Addr::LOCALHOST,
        };
        std::net::SocketAddr::from((ip, port))
    }

    /// Where this network's share server listens: everywhere for the first network (other nodes
    /// fetch from its LAN addresses too), on its own address for a further one.
    pub fn share_listen(&self) -> std::net::SocketAddr {
        let ip = match (crate::networks::is_extra(&self.dir), self.kernel_interface()) {
            (false, _) => Ipv4Addr::UNSPECIFIED,
            (true, true) => self.my_ip,
            (true, false) => crate::networks::share_loopback(&self.dir).unwrap_or(Ipv4Addr::LOCALHOST),
        };
        std::net::SocketAddr::from((ip, crate::share::PORT))
    }

    /// A kernel network interface (not the userspace stack).
    pub fn kernel_interface(&self) -> bool {
        matches!(self.io, PacketIo::Tun(_))
    }

    /// Mesh address of `host` (`name`, `name.mesh` or a mesh IP); None if it isn't in the mesh.
    pub fn resolve(&self, host: &str) -> Option<Ipv4Addr> {
        let full = host.trim_end_matches('.').to_lowercase();
        let h = crate::networks::strip_suffix(&self.dir, &full);
        if let Ok(ip) = h.parse::<Ipv4Addr>() {
            return is_overlay(IpAddr::V4(ip)).then_some(ip);
        }
        // `localhost`, `wpad`: never a node by the plain name (`wpad.mesh` is one).
        if h.len() == full.len() && crate::hosts::reserved(h) {
            return None;
        }
        let st = self.state.lock().unwrap();
        if h == st.my_name {
            return Some(self.my_ip);
        }
        let mut matches: Vec<&Record> = st.records.values().filter(|r| r.info.name == h).collect();
        matches.sort_by_key(|r| self.name_rank(&st, r));
        matches
            .first()
            .map(|r| r.info.ip())
            .or_else(|| self.lan_names(&st).into_iter().find(|(n, _)| n == h).map(|(_, ip)| ip))
    }

    /// The tunnel an app sets up for its system (`crate::mobile::tunnel_settings`): the mesh's
    /// ranges into the tunnel, mesh names to `APP_DNS`.
    pub(crate) fn app_settings(&self) -> serde_json::Value {
        serde_json::json!({
            "ipv4": self.my_ip,
            "ipv4_prefix": OVERLAY_PREFIX,
            "ipv6": self.my_ip6,
            "ipv6_prefix": 64,
            "mtu": self.cfg.mtu,
            "dns": APP_DNS,
            "dns_domain": crate::networks::suffix(&self.dir),
        })
    }

    /// Runs inside an app (`crate::mobile`).
    pub(crate) fn is_app(&self) -> bool {
        matches!(self.io, PacketIo::App(_))
    }

    /// An IP packet from the app's system: into the mesh, or a DNS query for a mesh name
    /// answered here.
    pub fn packet_from_app(&self, pkt: &[u8]) {
        match pkt.first().map(|b| b >> 4) {
            Some(4) if pkt.len() >= 20 => {
                let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
                if dst == APP_DNS {
                    if let (Some(answer), PacketIo::App(sink)) = (self.answer_dns(pkt), &self.io) {
                        sink(&answer);
                    }
                    return;
                }
                self.send_packet(dst, pkt);
            }
            Some(6) if pkt.len() >= 40 => {
                let dst: [u8; 16] = pkt[24..40].try_into().unwrap();
                self.send_packet6(Ipv6Addr::from(dst), pkt);
            }
            _ => {}
        }
    }

    /// The answer to a DNS query (IPv4/UDP to `APP_DNS`:53) for a mesh name, as an IP packet.
    fn answer_dns(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        let ihl = usize::from(pkt[0] & 0x0f) * 4;
        if pkt[9] != 17 || pkt.len() < ihl + 8 {
            return None;
        }
        let udp = &pkt[ihl..];
        if u16::from_be_bytes([udp[2], udp[3]]) != 53 {
            return None;
        }
        let reply = crate::mobile::dns_reply(&udp[8..], |name| self.resolve(name))?;
        let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let sport = u16::from_be_bytes([udp[0], udp[1]]);
        Some(crate::mobile::udp_packet(APP_DNS, 53, src, sport, &reply))
    }

    async fn tun_loop(self: Arc<Self>) {
        let mut buf = vec![0u8; 65536];
        loop {
            let PacketIo::Tun(tun) = &self.io else { return };
            let n = match tun.recv(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    warn!("reading from {}: {e}", self.cfg.interface);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let pkt = &buf[..n];
            match pkt.first().map(|b| b >> 4) {
                Some(4) if n >= 20 => {
                    let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
                    self.send_packet(dst, pkt);
                }
                Some(6) if n >= 40 => {
                    let dst: [u8; 16] = pkt[24..40].try_into().unwrap();
                    self.send_packet6(Ipv6Addr::from(dst), pkt);
                }
                _ => {}
            }
        }
    }

    // ----------------------------------------------------------------------------- links

    async fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        // Connections still in their handshake (anyone can open them): a limited number, and
        // only a few per address, so they can't use up memory and descriptors.
        let handshakes = Arc::new(tokio::sync::Semaphore::new(HANDSHAKES));
        // (per address or IPv6 /64, and per network around it: one holder of a few addresses
        // or of an IPv6 prefix doesn't take all the slots)
        let per_ip: Arc<Mutex<HashMap<IpAddr, u32>>> = Arc::default();
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    if self.leaving.load(Ordering::Relaxed) {
                        continue;
                    }
                    let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                        continue;
                    };
                    let src = per_source(addr.ip());
                    let net = per_network(addr.ip());
                    {
                        let mut m = per_ip.lock().unwrap();
                        if m.get(&src).copied().unwrap_or(0) >= HANDSHAKES_PER_ADDRESS
                            || m.get(&net).copied().unwrap_or(0) >= HANDSHAKES_PER_NETWORK
                        {
                            continue;
                        }
                        *m.entry(src).or_default() += 1;
                        *m.entry(net).or_default() += 1;
                    }
                    let node = self.clone();
                    let per_ip = per_ip.clone();
                    tokio::spawn(async move {
                        let est = node.establish(stream, false, addr.to_string()).await;
                        drop(permit);
                        {
                            let mut m = per_ip.lock().unwrap();
                            for k in [src, net] {
                                if let Some(n) = m.get_mut(&k) {
                                    *n -= 1;
                                    if *n == 0 {
                                        m.remove(&k);
                                    }
                                }
                            }
                        }
                        match est {
                            Ok(est) => {
                                node.serve(est).await;
                            }
                            Err(e)
                                if ["banned", "outdated network key", "not admitted"]
                                    .iter()
                                    .any(|k| e.to_string().contains(k)) =>
                            {
                                warn!("rejected connection from {addr}: {e:#}")
                            }
                            Err(e) => debug!("incoming connection from {addr}: {e:#}"),
                        }
                    });
                }
                Err(e) => {
                    warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }

    /// An address inside the mesh, IPv4 or IPv6: no link or path may lead there.
    fn in_mesh(&self, ip: IpAddr) -> bool {
        is_overlay(ip) || matches!(ip, IpAddr::V6(v6) if v6.octets()[..8] == crate::keys::overlay_prefix6(&self.net))
    }

    async fn connect(&self, addr: &str) -> Result<TcpStream> {
        let fut = async {
            match &self.socks {
                Some(proxy) => link::socks5_connect(proxy, addr).await,
                None => {
                    // Never run a link through the mesh itself: a name like `hub` may resolve to
                    // a mesh address via the /etc/hosts entries meshvpn maintains.
                    // A name may stand for many addresses: a few are enough.
                    let targets: Vec<SocketAddr> = tokio::net::lookup_host(addr)
                        .await?
                        .filter(|a| !self.in_mesh(a.ip()))
                        .take(4)
                        .collect();
                    if targets.is_empty() {
                        bail!("{addr} only resolves to mesh addresses");
                    }
                    // Marked: links stay off an exit node's default route.
                    let mut last = None;
                    for a in targets {
                        let s = if a.is_ipv4() {
                            TcpSocket::new_v4()?
                        } else {
                            TcpSocket::new_v6()?
                        };
                        exit::mark(&s);
                        match s.connect(a).await {
                            Ok(s) => return Ok(s),
                            Err(e) => last = Some(e),
                        }
                    }
                    Err(last.map_or_else(|| anyhow!("no address"), anyhow::Error::from))
                }
            }
        };
        timeout(CONNECT_TIMEOUT, fut).await.map_err(|_| anyhow!("timed out"))?
    }

    /// Handshake + hello exchange + registration.
    async fn establish(self: &Arc<Self>, mut stream: TcpStream, initiator: bool, addr: String) -> Result<Established> {
        stream.set_nodelay(true).ok();
        let observed = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        let (my_version, keys) = {
            let st = self.state.lock().unwrap();
            (st.key_version, st.keys.clone())
        };
        let (transport, remote_static, version) = match timeout(
            HANDSHAKE_TIMEOUT,
            link::handshake(&mut stream, initiator, &self.ident.noise_secret, my_version, &keys),
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(e.context(NOT_A_NODE)),
            Err(_) => bail!("{NOT_A_NODE}: handshake timed out"),
        };
        let cipher = Cipher::new(transport);
        let (r, w) = stream.into_split();
        let mut reader = LinkReader::new(r, cipher.clone());
        let mut writer = LinkWriter::new(w, cipher);

        let (my_full, my_core) = {
            let st = self.state.lock().unwrap();
            (st.my_full.clone().unwrap(), st.my_signed.clone())
        };
        let my_nonce = rand::rngs::OsRng.next_u64();
        let my_claim = self.state.lock().unwrap().my_claim.clone();
        let hello = Hello {
            info: my_full,
            observed,
            nonce: my_nonce,
            claim: my_claim,
            core: my_core,
        };
        writer.send(&frame(T_HELLO, &serde_json::to_vec(&hello)?)).await?;
        let msg = timeout(HANDSHAKE_TIMEOUT, reader.recv())
            .await
            .map_err(|_| anyhow!("hello timed out"))??;
        if msg.first() != Some(&T_HELLO) {
            bail!("expected hello");
        }
        let hello: Hello = serde_json::from_slice(&msg[1..])?;
        let info = hello.info.verify(&self.net)?;
        if info.noise_pub != remote_static {
            bail!("record does not match link key");
        }
        let peer = info.id;
        if peer == self.ident.id {
            bail!("connected to myself");
        }
        // Membership checks: (our log message, what the turned-away node is told).
        let refusal: Option<(String, String)> = {
            let mut st = self.state.lock().unwrap();
            if st.banned.contains_key(&peer) {
                Some((
                    format!("{} ({peer}) is banned", info.name),
                    "this node is banned from the network".into(),
                ))
            } else if !Self::admitted(&st, &peer) {
                // Managed network: the network key is not enough, the node needs an admission.
                match hello.claim.clone() {
                    None => Some((
                        format!(
                            "{} ({peer}) is not admitted to this managed network (it needs an invite from an \
                             admin: meshvpn invite on an admin node)",
                            info.name
                        ),
                        "this network is managed: joining needs an invite from an admin (meshvpn invite on \
                         an admin node)"
                            .into(),
                    )),
                    Some(c) => match self.accept_claim(&mut st, c) {
                        // Taken now or before - unless it has lost to another node's since, or is
                        // another node's altogether.
                        Ok(m) => {
                            if let Some(m) = m {
                                self.broadcast(&st, &frame(T_CLAIM, &serde_json::to_vec(&m).unwrap()), None);
                            }
                            (!Self::admitted(&st, &peer)).then(|| (
                            format!(
                                "{} ({peer}) is not admitted: its admission no longer counts",
                                info.name
                            ),
                            "this admission no longer counts (another node used the invite first, or a client's time is up) - ask an admin for a new invite".into(),
                        ))
                        }
                        Err(e) => Some((
                            format!("{} ({peer}) is not admitted: {e:#}", info.name),
                            format!("{e:#}"),
                        )),
                    },
                }
            } else {
                None
            }
            .or_else(|| {
                // An old network key is only good for members that got the new one sealed for
                // them; they receive it right after connecting.
                (version < st.key_version
                    && !st.rotation.as_ref().is_some_and(|r| r.seals_for(&peer)))
                .then(|| {
                    (
                        format!(
                            "{} ({peer}) uses an outdated network key and was not a member when it changed \
                             (banned, or it joined with an old invite - give it a new one)",
                            info.name
                        ),
                        "the invite is from before the network key changed (a node was banned) - ask an \
                         admin for a new one"
                            .into(),
                    )
                })
            })
        };
        if let Some((log, told)) = refusal {
            let _ = timeout(Duration::from_secs(2), writer.send(&frame(T_REJECT, told.as_bytes()))).await;
            bail!("{log}");
        }

        let (tx, rx) = mpsc::channel(1024);
        let link_id = self.next_link_id.fetch_add(1, Ordering::Relaxed);
        let kill = Arc::new(Notify::new());
        // Only one link per pair. When connections race, both ends keep the one with the
        // lowest rank: prefer links opened by the smaller id, then the lower nonce.
        let initiator_id = if initiator { self.ident.id } else { peer };
        let rank = (initiator_id != self.ident.id.min(peer), my_nonce ^ hello.nonce);
        {
            let mut st = self.state.lock().unwrap();
            if let Some(existing) = st.links.get(&peer) {
                if existing.rank <= rank {
                    bail!("duplicate link");
                }
                existing.kill.notify_one();
            }
            let entry = LinkEntry {
                link_id,
                tx,
                rank,
                kill: kill.clone(),
                addr: addr.clone(),
                rtt: None,
                digest_at: None,
                outbound: initiator,
                unwanted_since: None,
                asked: (Instant::now(), 0),
            };
            st.links.insert(peer, entry);
            // Said again right away if it still holds (the peer's roster comes first).
            st.other_admins.remove(&peer);
            self.ingest(&mut st, hello.info.clone(), true);
            if let Some(core) = hello.core.clone()
                && core.peek().is_some_and(|(id, _)| id == peer)
            {
                self.ingest(&mut st, core, true);
            }
            if let Ok(obs) = hello.observed.parse::<SocketAddr>() {
                let ip = obs.ip();
                if !ip.is_loopback() && !ip.is_unspecified() && !self.in_mesh(ip) && !st.observed_ips.contains(&ip) {
                    st.observed_ips.insert(0, ip);
                    st.observed_ips.truncate(3);
                }
            }
            self.links_changed(&mut st);
            self.rebuild(&mut st);
            // Tell the new neighbor everything we know.
            let link = st.links.get(&peer).unwrap();
            for f in self.full_table(&st, &peer) {
                let _ = link.tx.try_send(f);
            }
        }
        info!("link up: {} ({}) via {}", info.name, peer, addr);
        // The record came with the hello: the gossip that follows brings nothing new.
        self.update_hosts();
        Ok(Established {
            peer,
            link_id,
            kill,
            reader,
            writer,
            rx,
        })
    }

    /// Runs a link until it ends. Returns whether the other side turned this node away.
    async fn serve(self: Arc<Self>, est: Established) -> bool {
        let Established {
            peer,
            link_id,
            kill,
            mut reader,
            mut writer,
            mut rx,
        } = est;
        let writer_task = tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                if writer.send(&f).await.is_err() {
                    break;
                }
            }
        });
        let reason = loop {
            let limit = if self.quiet_link(&self.state.lock().unwrap(), &peer) {
                QUIET_LINK_TIMEOUT
            } else {
                LINK_TIMEOUT
            };
            let msg = tokio::select! {
                r = timeout(limit, reader.recv()) => match r {
                    Err(_) => break "timeout".to_string(),
                    Ok(Err(e)) => break e.to_string(),
                    Ok(Ok(m)) => m,
                },
                _ = kill.notified() => break "replaced by a better connection".to_string(),
            };
            let Some((&kind, payload)) = msg.split_first() else {
                continue;
            };
            match kind {
                T_DATA => {
                    if let Some(pkt) = self.handle_data(msg, peer) {
                        self.deliver(pkt).await;
                    }
                }
                T_GOSSIP => self.handle_gossip(peer, payload),
                T_DIGEST => self.handle_digest(peer, payload),
                T_WANT => self.handle_want(peer, payload),
                T_DETAILS => self.handle_details(peer, payload),
                T_DIGEST2 => self.handle_digest2(peer, payload),
                T_WANT_DETAILS => self.handle_want_details(peer, payload),
                T_FORGET => self.handle_forget(peer, payload),
                // Measurement requests of other nodes (before 0.30.1: every node in the request
                // sent test data to every other) are ignored: a node measures only when asked
                // by its own owner, and only from itself (`start_measure`).
                T_MEASURE => {}
                T_WHY => self.handle_why(peer, payload),
                T_WHY_REPLY => self.handle_why_reply(peer, payload),
                T_ROSTER | T_CLAIM | T_ENDORSE => {
                    self.dispatch_admin(kind, peer, payload);
                }
                T_DOC => self.handle_doc(peer, payload),
                T_EXT => self.handle_ext(payload),
                T_REJECT => {
                    // The text comes from the peer and ends up in the terminal: no escape sequences.
                    let why: String = String::from_utf8_lossy(payload)
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(300)
                        .collect();
                    let mut st = self.state.lock().unwrap();
                    let by = st
                        .records
                        .get(&peer)
                        .map(|r| r.info.name.clone())
                        .unwrap_or(peer.short());
                    warn!("{by} turned this node away: {why}");
                    st.rejected = Some((by, why.clone()));
                    if why.contains("admission is too old") {
                        self.renew_stale_claim(&mut st);
                    }
                    // A member that doesn't count this node as one: its list of admins is another.
                    if Self::managed(&st)
                        && (why.starts_with("this network is managed") || why.contains("not issued by an admin"))
                    {
                        self.note_other_admins(&mut st, peer);
                    }
                    break format!("turned away: {why}");
                }
                T_BENCH_START => {
                    if let Ok(m) = serde_json::from_slice::<BenchMsg>(payload) {
                        self.state
                            .lock()
                            .unwrap()
                            .bench_rx
                            .insert(peer, (m.id, Instant::now(), 0));
                    }
                }
                T_BENCH_DATA => {
                    if let Some(b) = self.state.lock().unwrap().bench_rx.get_mut(&peer) {
                        b.2 += payload.len() as u64;
                    }
                }
                T_BENCH_END => {
                    let mut st = self.state.lock().unwrap();
                    if let Some((id, started, bytes)) = st.bench_rx.remove(&peer) {
                        let secs = started.elapsed().as_secs_f64().max(1e-6);
                        let mbps = (bytes as f64 * 8.0 / secs / 1e6) as f32;
                        if let Some(l) = st.links.get(&peer) {
                            let _ = l.tx.try_send(frame(
                                T_BENCH_RESULT,
                                &serde_json::to_vec(&BenchMsg { id, mbps }).unwrap(),
                            ));
                        }
                    }
                }
                T_BENCH_RESULT => {
                    if let Ok(m) = serde_json::from_slice::<BenchMsg>(payload)
                        && let Some(w) = self.state.lock().unwrap().bench_wait.remove(&m.id)
                    {
                        let _ = w.send(m.mbps);
                    }
                }
                T_ROTATE => self.handle_rotation(peer, payload),
                T_PING => {
                    let st = self.state.lock().unwrap();
                    if let Some(l) = st.links.get(&peer) {
                        let _ = l.tx.try_send(frame(T_PONG, payload));
                    }
                }
                T_PONG => {
                    if let Ok(b) = <[u8; 8]>::try_from(payload) {
                        let sent = Duration::from_micros(u64::from_be_bytes(b));
                        let rtt = self.started.elapsed().saturating_sub(sent);
                        let mut st = self.state.lock().unwrap();
                        if let Some(l) = st.links.get_mut(&peer)
                            && l.link_id == link_id
                        {
                            l.rtt = Some(rtt);
                        }
                    }
                }
                _ => {}
            }
        };
        writer_task.abort();
        let mut st = self.state.lock().unwrap();
        if st.links.get(&peer).is_some_and(|l| l.link_id == link_id) {
            st.links.remove(&peer);
            let name = st.records.get(&peer).map(|r| r.info.name.clone()).unwrap_or_default();
            info!("link down: {name} ({peer}): {reason}");
            self.links_changed(&mut st);
            self.rebuild(&mut st);
            drop(st);
            // Try to get it back right away instead of waiting for the next tick - unless it
            // turned us away (then the dialer's backoff decides).
            if !reason.starts_with("turned away") {
                let node = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    node.dial_now();
                });
            }
        }
        reason.starts_with("turned away")
    }

    // ----------------------------------------------------------------------------- port mapping

    /// Keeps the listen port (TCP, and the UDP port) open on the home router, so this node can
    /// be reached from the internet: an anchor for the others without a manual port forward.
    async fn portmap_loop(self: Arc<Self>) {
        if self.cfg.no_outbound || self.cfg.effective_socks().is_some() {
            return;
        }
        // WSL2's NAT: nothing from outside gets in (a port forward on the router ends at Windows),
        // and asking the router can't work either. Said in status instead.
        if self.cfg.listen.is_some() && crate::sys::wsl_nat() {
            let note = format!(
                "not possible: this runs in WSL2 with its NAT networking, so nothing from outside reaches this \
                 node (a port forward on the router ends at Windows), only connections it makes itself. To make \
                 it reachable: on Windows add networkingMode=mirrored under [wsl2] in %UserProfile%\\.wslconfig, \
                 run wsl --shutdown, and allow port {} in the Windows firewall (a company laptop may ignore own \
                 rules on networks marked Public)",
                self.cfg.listen_port().unwrap_or(crate::config::DEFAULT_PORT)
            );
            info!("port mapping: {note}");
            self.state.lock().unwrap().port_mapping_note = Some(note);
            return;
        }
        if !self.cfg.port_mapping {
            return;
        }
        let tcp = self
            .cfg
            .listen
            .as_ref()
            .and_then(|l| l.parse::<SocketAddr>().ok())
            .filter(|a| !a.ip().is_loopback())
            .map(|a| a.port());
        // Only a node that accepts connections opens anything: one that only dials out (and its
        // UDP port) has no use for an open port on the router.
        let Some(tcp) = tcp else { return };
        let mut ports = vec![(crate::portmap::TCP, tcp)];
        if let Some(p) = self.udp.as_ref().and_then(|s| s.local_addr().ok()).map(|a| a.port()) {
            ports.push((crate::portmap::UDP, p));
        }
        let mut last: Option<String> = None;
        // The same for every start of this node: the router keeps its mappings by it.
        let seed: [u8; 32] = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"meshvpn port mapping");
            h.update(self.ident.noise_secret);
            h.finalize().into()
        };
        loop {
            let prev = self.state.lock().unwrap().port_mapping.clone();
            let res = crate::portmap::map(&ports, &self.cfg.interface, &seed, prev.as_ref()).await;
            let (mapping, note, wait) = match res {
                Ok(m) => {
                    let note = if m.public() {
                        None
                    } else {
                        Some(format!(
                            "the router has no public IPv4 address itself ({}: DS-Lite or carrier-grade NAT), \
                             so ports opened on it can't be reached from the internet",
                            m.external
                        ))
                    };
                    let wait = match m.lifetime {
                        0 => 1800,
                        l => (l as u64 / 2).clamp(60, 1800),
                    };
                    (Some(m), note, wait)
                }
                Err(crate::portmap::NoMapping::NotNeeded) | Err(crate::portmap::NoMapping::NoGateway) => {
                    (None, None, 600)
                }
                Err(crate::portmap::NoMapping::Failed(e)) => {
                    let note = format!(
                        "could not open the port on the router: {e} - tried again every 10 minutes; allowed it \
                         on the router just now? restart meshvpn"
                    );
                    (None, Some(note), 600)
                }
            };
            let summary = match (&mapping, &note) {
                (Some(m), None) => Some(format!("{}, public {}", m.describe(), m.external)),
                (_, Some(n)) => Some(n.clone()),
                _ => None,
            };
            if summary != last {
                if let Some(s) = &summary {
                    info!("port mapping: {s}");
                }
                last = summary;
            }
            {
                let mut st = self.state.lock().unwrap();
                st.port_mapping = mapping;
                st.port_mapping_note = note;
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    }

    // ----------------------------------------------------------------------------- dialing

    fn dial_candidates(&self, st: &mut State) -> Vec<(String, Vec<String>, Option<String>)> {
        let mut out = vec![];
        if self.cfg.no_outbound || self.leaving.load(Ordering::Relaxed) {
            return out;
        }
        let now = Instant::now();
        let ready =
            |st: &State, key: &str| !st.dialing.contains(key) && st.backoff.get(key).is_none_or(|b| b.next <= now);
        st.dht_hints.retain(|_, (_, at)| at.elapsed() < rendezvous::HINT_TTL);
        for (id, rec) in &st.records {
            let key = id.hex();
            if st.links.contains_key(id) || !ready(st, &key) || !self.wanted(st, id) {
                continue;
            }
            // Addresses found through the rendezvous first: they are newer than the record.
            let hinted = st.dht_hints.get(id).map(|(e, _)| e.as_slice()).unwrap_or_default();
            // A node's word for where it listens: never this machine itself or the link-local
            // range (cloud metadata services), which would make every node connect there. A few
            // only, each with its own backoff, so a record naming other people's addresses costs
            // them a connection now and then, not one per node and minute.
            let mut eps: Vec<String> = vec![];
            for e in hinted.iter().chain(&rec.info.endpoints) {
                if eps.len() >= DIAL_PER_NODE {
                    break;
                }
                if dialable(e) && !eps.contains(e) {
                    eps.push(e.clone());
                }
            }
            eps.retain(|e| !st.dialing_addrs.contains(e) && st.addr_backoff.get(e).is_none_or(|b| b.next <= now));
            if !eps.is_empty() {
                out.push((key, eps, None));
            }
        }
        if st.addr_backoff.len() > MAX_ADDR_BACKOFF {
            st.addr_backoff.retain(|_, b| b.next > now);
        }
        st.newcomer_hints.retain(|_, at| at.elapsed() < rendezvous::HINT_TTL);
        let boots: Vec<String> = self
            .cfg
            .bootstrap
            .iter()
            .chain(&st.extra_bootstrap)
            .chain(
                st.newcomer_hints
                    .keys()
                    .filter(|a| dialable(a) && st.addr_backoff.get(*a).is_none_or(|b| b.next <= now)),
            )
            .cloned()
            .collect();
        // Nodes found through the rendezvous that this one has no record of yet (the admins or
        // the inviting node, looked up by a node that knows no one): dialed like bootstrap
        // addresses, their entries are sealed with the network key.
        let unrecorded: Vec<String> = st
            .dht_hints
            .iter()
            .filter(|(id, _)| !st.records.contains_key(id) && !st.links.contains_key(id))
            .flat_map(|(_, (eps, _))| eps.iter().filter(|e| dialable(e)).take(DIAL_PER_NODE))
            .cloned()
            .collect();
        let boots: Vec<String> = boots.into_iter().chain(unrecorded).fold(vec![], |mut v, a| {
            if !v.contains(&a) {
                v.push(a);
            }
            v
        });
        let known: HashSet<&String> = st.records.values().flat_map(|r| &r.info.endpoints).collect();
        for addr in boots {
            let key = format!("boot:{addr}");
            // Addresses of nodes we already know are dialed through their record instead.
            if known.contains(&addr) {
                continue;
            }
            if let Some(id) = st.bootstrap_ids.get(&addr)
                && (*id == self.ident.id || st.links.contains_key(id))
            {
                continue;
            }
            if ready(st, &key) {
                out.push((key, vec![addr.clone()], Some(addr)));
            }
        }
        for (key, addrs, boot) in &out {
            st.dialing.insert(key.clone());
            if boot.is_none() {
                st.dialing_addrs.extend(addrs.iter().cloned());
            }
        }
        out
    }

    /// A record address failed: its own backoff (long when it answered without being a node).
    fn addr_failed(st: &mut State, addr: &str, e: &anyhow::Error) {
        let not_ours = e.chain().any(|c| c.to_string().starts_with(NOT_A_NODE));
        let b = st.addr_backoff.entry(addr.to_string()).or_insert(Backoff {
            next: Instant::now(),
            delay: Duration::from_secs(5),
        });
        if not_ours {
            b.delay = NOT_A_NODE_BACKOFF;
        }
        b.next = Instant::now() + b.delay;
        b.delay = (b.delay * 2).min(if not_ours { NOT_A_NODE_BACKOFF } else { MAX_BACKOFF });
    }

    /// The next try of `key` after a growing pause. Returns the pause in seconds.
    fn backoff(st: &mut State, key: &str) -> u64 {
        let b = st.backoff.entry(key.to_string()).or_insert(Backoff {
            next: Instant::now(),
            delay: Duration::from_secs(5),
        });
        b.next = Instant::now() + b.delay;
        let retry = b.delay.as_secs();
        b.delay = (b.delay * 2).min(MAX_BACKOFF);
        retry
    }

    async fn dial(self: Arc<Self>, key: String, addrs: Vec<String>, bootstrap: Option<String>) {
        let mut last_err = None;
        for addr in &addrs {
            let res = match self.connect(addr).await {
                Ok(stream) => self.establish(stream, true, addr.clone()).await,
                Err(e) => Err(e),
            };
            match res {
                Ok(est) => {
                    {
                        let mut st = self.state.lock().unwrap();
                        st.dialing.remove(&key);
                        st.backoff.remove(&key);
                        for a in &addrs {
                            st.dialing_addrs.remove(a);
                        }
                        st.addr_backoff.remove(addr);
                        if let Some(b) = &bootstrap {
                            st.bootstrap_ids.insert(b.clone(), est.peer);
                        }
                    }
                    // Turned away once up (not admitted): again only after the backoff.
                    if self.clone().serve(est).await {
                        let mut st = self.state.lock().unwrap();
                        Self::backoff(&mut st, &key);
                    }
                    return;
                }
                Err(e) => {
                    if e.to_string().contains("myself")
                        && let Some(b) = &bootstrap
                    {
                        let mut st = self.state.lock().unwrap();
                        st.bootstrap_ids.insert(b.clone(), self.ident.id);
                    }
                    debug!("dial {addr}: {e:#}");
                    {
                        let mut st = self.state.lock().unwrap();
                        if bootstrap.is_none() || st.newcomer_hints.contains_key(addr) {
                            Self::addr_failed(&mut st, addr, &e);
                        }
                    }
                    last_err = Some(e);
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        st.dialing.remove(&key);
        for a in &addrs {
            st.dialing_addrs.remove(a);
        }
        let retry = Self::backoff(&mut st, &key);
        if let Some(e) = last_err {
            let msg = format!("cannot reach {}: {e:#} (retrying in {retry}s)", addrs.join(", "));
            // Once we are part of the mesh, unreachable addresses are normal (NAT, firewalls).
            if st.links.is_empty() {
                warn!("{msg}")
            } else {
                debug!("{msg}")
            }
        }
    }

    // ----------------------------------------------------------------------------- periodic

    /// A user's new key reaches the others within seconds: made with ssh-keygen, it is used
    /// right after. Reads the files outside the lock and off the async threads (a home
    /// directory on a network file system may hang).
    async fn ssh_keys_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(SSH_KEYS_EVERY).await;
            let Ok(keys) = tokio::task::spawn_blocking(local_ssh_keys).await else {
                continue;
            };
            let mut st = self.state.lock().unwrap();
            st.local_ssh_keys = keys;
            if st.local_ssh_keys != st.my_ssh_keys {
                self.announce(&mut st);
            }
        }
    }

    async fn tick_loop(self: Arc<Self>) {
        let mut last_announce = Instant::now();
        let mut ticks: u64 = 0;
        loop {
            let dials = {
                let mut st = self.state.lock().unwrap();
                let ping = frame(T_PING, &(self.started.elapsed().as_micros() as u64).to_be_bytes());
                // Quiet links: only the phone pings, rarely.
                for (id, l) in &st.links {
                    if !self.quiet_link(&st, id) || (self.is_app() && ticks.is_multiple_of(QUIET_PING_TICKS)) {
                        let _ = l.tx.try_send(ping.clone());
                    }
                }
                if last_announce.elapsed() >= self.heartbeat(&st)
                    || self.endpoints(&st) != st.my_endpoints
                    || self.udp_candidates(&st) != st.my_udp
                    || self.udp6_candidates() != st.my_udp6
                    || (self.udp_neighbor_list(&st) != st.my_udp_neighbors
                        && (!self.on_demand(&st) || last_announce.elapsed() >= UDP_NEIGHBORS_GAP))
                {
                    self.announce(&mut st);
                    last_announce = Instant::now();
                }
                // Forget nodes that have been gone for a long time.
                let cutoff = now_ms().saturating_sub(FORGET_AFTER_MS);
                let links = &st.links;
                let before = st.records.len();
                let stale: Vec<NodeId> = st
                    .records
                    .iter()
                    .filter(|(id, r)| r.info.seq < cutoff && !links.contains_key(*id))
                    .map(|(id, _)| *id)
                    .collect();
                for id in stale {
                    st.records.remove(&id);
                }
                if st.records.len() != before {
                    info!("forgot {} long-gone node(s)", before - st.records.len());
                }
                st.forgotten.retain(|_, f| f.at > cutoff);
                let State {
                    records,
                    record_rate,
                    details_rate,
                    ..
                } = &mut *st;
                record_rate.retain(|id, _| records.contains_key(id));
                details_rate.retain(|id, _| records.contains_key(id));
                let State {
                    udp_paths, udp_gossip, ..
                } = &mut *st;
                udp_gossip.retain(|id, _| udp_paths.contains_key(id));
                self.expire_leases(&mut st);
                self.expire_clients(&mut st);
                // An admin's word for the roster it didn't sign (also after an update from a
                // version without it).
                if let Some(f) = self.endorse_roster(&mut st) {
                    self.broadcast(&st, &f, None);
                }
                st.other_admins.retain(|_, at| at.elapsed() < Duration::from_secs(3600));
                self.auto_forget(&mut st);
                if ticks.is_multiple_of(6) {
                    self.note_newer_versions(&mut st);
                }
                self.flush_invite_rejects(&mut st);
                self.rebuild(&mut st);
                st.structural = if self.on_demand(&st) {
                    self.structural(&st)
                } else {
                    HashSet::new()
                };
                if self.on_demand(&st) {
                    self.close_unwanted(&mut st);
                }
                self.dial_candidates(&mut st)
            };
            for (key, addrs, boot) in dials {
                tokio::spawn(self.clone().dial(key, addrs, boot));
            }
            const _: () = assert!(DIGEST_EVERY.as_secs() == TICK.as_secs());
            if !self.is_app() || ticks.is_multiple_of(QUIET_PING_TICKS) {
                self.send_digest();
            }
            if ticks.is_multiple_of(6) {
                self.ssh_check();
            }
            self.update_hosts();
            self.share_leases();
            // Another node has our address: start again with the next one (the TUN device, the
            // userspace stack and the SSH server all have it from the start).
            let moved = {
                let st = self.state.lock().unwrap();
                st.next_ip_index != st.ip_index
            };
            if moved && let Ok(exe) = crate::update::current_exe() {
                self.restart(exe);
            }
            // Every minute, every 5 in big networks (where records change all the time and the
            // file has MB); on changes that matter at once (bans, rotations) and when stopping.
            let every = if self.state.lock().unwrap().records.len() > FULL_MESH_MAX {
                30
            } else {
                6
            };
            if ticks.is_multiple_of(every) {
                self.save_state();
            }
            ticks += 1;
            tokio::time::sleep(TICK).await;
        }
    }

    fn save_state(&self) {
        // One save at a time, so an older snapshot never overwrites a newer one.
        let mut last = self.saved_hash.lock().unwrap();
        let st = self.state.lock().unwrap();
        let saved = SavedState {
            me: st.my_signed.clone(),
            peers: st.records.values().map(|r| r.signed.clone()).collect(),
            details: st
                .records
                .values()
                .filter_map(|r| r.details.as_ref().map(|(_, s)| s.clone()))
                .collect(),
            forgotten: st.forgotten.values().cloned().collect(),
            rotation: None,
            rotation_parts: st
                .rotation
                .iter()
                .flat_map(|r| r.parts.values().map(|(s, _)| s.clone()))
                .collect(),
            roster: st.roster.as_ref().map(|(r, _)| r.clone()),
            endorsements: st.endorsements.values().map(|(d, _)| d.clone()).collect(),
            claims: st.claims.values().map(|a| a.msg.clone()).collect(),
            leases: st.leases.clone(),
            docs: st.docs.values().map(|(_, s)| s.clone()).collect(),
            join_slots: st.join_slots.clone(),
            name_holders: st.name_holders.clone().into_iter().collect(),
            lan_holders: st.lan_holders.clone().into_iter().collect(),
            ip_index: st.next_ip_index,
            burned_ips: st.burned_ips.iter().copied().collect(),
        };
        drop(st);
        if let Err(e) = saved.save_if_changed(&self.dir, &mut last) {
            warn!("saving state: {e:#}");
        }
    }

    /// Host keys of the nodes (as they publish them) for ssh clients, under the same names as
    /// in /etc/hosts.
    fn update_known_hosts(&self) {
        let aliases = self.ext_host_names();
        let mut st = self.state.lock().unwrap();
        let mut recs: Vec<_> = st.records.values().collect();
        recs.sort_by_key(|r| self.name_rank(&st, r));
        let mut used = HashSet::from([st.my_name.clone()]);
        let mut entries = vec![(st.my_name.clone(), self.my_ip, st.my_ssh_host_key.clone())];
        for r in recs {
            let name = if used.insert(r.info.name.clone()) {
                r.info.name.clone()
            } else {
                format!("{}-{}", r.info.name, r.info.id.short())
            };
            entries.push((name, r.info.ip(), r.info.ssh_host_key.clone()));
        }
        // The extension's names: the host key of the node they point to.
        for (alias, ip) in aliases {
            if used.insert(alias.clone())
                && let Some(key) = entries.iter().find(|e| e.1 == ip).map(|e| e.2.clone())
            {
                entries.push((alias, ip, key));
            }
        }
        let mut text = String::new();
        for (name, ip, key) in entries {
            let Some(key) = key.filter(|k| crate::proto::valid_host_key(k)) else {
                continue;
            };
            // Plain names only where /etc/hosts maps them to the mesh (else they may be LAN hosts).
            let suffix = crate::networks::suffix(&self.dir);
            let plain = match (self.cfg.manage_hosts, suffix.strip_suffix(".mesh")) {
                (false, _) => String::new(),
                (true, Some(net)) => format!(",{name}.{net}"),
                (true, None) if crate::hosts::reserved(&name) => String::new(),
                (true, None) => format!(",{name}"),
            };
            let id = if ip == self.my_ip {
                Some(self.ident.id)
            } else {
                st.ip_map.get(&ip).copied()
            };
            let ip6 = id
                .map(|id| format!(",{}", overlay_ip6(&self.net, &id)))
                .unwrap_or_default();
            text.push_str(&format!("{name}.{suffix},{ip}{ip6}{plain} {key}\n"));
        }
        if text == st.known_hosts_written {
            return;
        }
        let path = known_hosts_path(&self.dir);
        let write = || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, &text)?;
            crate::sys::set_mode(&tmp, 0o644)?;
            std::fs::rename(&tmp, &path)
        };
        match write() {
            Ok(()) => st.known_hosts_written = text,
            Err(e) => {
                debug!("writing {}: {e}", path.display());
                st.known_hosts_written = text;
            }
        }
    }

    /// A further network of this machine: one route per node of it, through its interface (the
    /// whole range belongs to the machine's first network). The more specific routes win over the
    /// first network's range, on Linux and macOS alike.
    fn sync_routes(&self, st: &mut State) {
        let PacketIo::Tun(_) = &self.io else { return };
        if !crate::networks::is_extra(&self.dir) {
            return;
        }
        let mut ips: Vec<Ipv4Addr> = st.ip_map.keys().copied().filter(|ip| *ip != self.my_ip).collect();
        ips.sort();
        // Looked at again when this network's nodes change, or the first network's (on disk).
        let first = crate::networks::base(&self.dir);
        let first_changed = std::fs::metadata(crate::config::SavedState::path(&first))
            .and_then(|m| m.modified())
            .ok();
        let routed =
            |st: &State| ips.iter().filter(|ip| !st.v4_withheld.contains(ip)).count() == st.kernel_routes.len();
        if ips == st.route_ips && first_changed == st.route_first_changed && routed(st) {
            return;
        }
        st.route_ips = ips.clone();
        st.route_first_changed = first_changed;
        // The same address in this machine's first network: the first network keeps it (a member
        // of this one could make an identity with any address, about 2^22 tries). This
        // network's node is reached over IPv6, or not at all from this machine.
        let theirs: HashMap<Ipv4Addr, String> = Config::load(&first)
            .map(|c| {
                let net = c.network_id();
                crate::config::SavedState::load(&first)
                    .peers
                    .iter()
                    .filter_map(|p| p.verify(&net).ok())
                    .map(|i| (i.ip(), i.name))
                    .collect()
            })
            .unwrap_or_default();
        let suffix = crate::networks::suffix(&self.dir);
        let mut clashes = vec![];
        let mut withheld = HashSet::new();
        for ip in &ips {
            if let Some(other) = theirs.get(ip) {
                let ours = st
                    .ip_map
                    .get(ip)
                    .and_then(|id| st.records.get(id))
                    .map_or("?", |r| r.info.name.as_str());
                withheld.insert(*ip);
                let text = if self.my_ip6.is_some() {
                    format!(
                        "address clash: {ip} is {ours} in this network and {other} in this machine's first network - \
                         {other} keeps it here, {ours}.{suffix} is reached over IPv6"
                    )
                } else {
                    format!(
                        "address clash: {ip} is {ours} in this network and {other} in this machine's first network - \
                         {other} keeps it here, so {ours} can't be reached from this machine (with IPv6 on, it could)"
                    )
                };
                if !st.address_clashes.contains(&text) {
                    warn!("{text}");
                }
                clashes.push(text);
            }
        }
        st.address_clashes = clashes;
        st.v4_withheld = withheld;
        let want: HashSet<Ipv4Addr> = ips.into_iter().filter(|ip| !st.v4_withheld.contains(ip)).collect();
        let iface = self.cfg.interface.clone();
        let src = self.my_ip.to_string();
        let run = |cmd: &str, args: &[&str]| {
            let out = std::process::Command::new(cmd).args(args).output();
            match out {
                Ok(o) if o.status.success() => true,
                Ok(o) => {
                    warn!(
                        "{cmd} {}: {}",
                        args.join(" "),
                        String::from_utf8_lossy(&o.stderr).trim()
                    );
                    false
                }
                Err(e) if cfg!(target_os = "linux") => {
                    warn!(
                        "{cmd} {}: {e} (a further network needs the ip command, iproute2)",
                        args.join(" ")
                    );
                    false
                }
                Err(e) => {
                    warn!("{cmd} {}: {e}", args.join(" "));
                    false
                }
            }
        };
        let del = |ip: &Ipv4Addr| {
            let ip = ip.to_string();
            if cfg!(target_os = "macos") {
                run("route", &["-q", "-n", "delete", "-host", &ip, "-interface", &iface])
            } else {
                run("ip", &["route", "del", &format!("{ip}/32"), "dev", &iface])
            }
        };
        let add = |ip: &Ipv4Addr| {
            let ip = ip.to_string();
            if cfg!(target_os = "macos") {
                // `route add` fails on a route that's there already: this interface's own.
                let _ = std::process::Command::new("route")
                    .args(["-q", "-n", "delete", "-host", &ip, "-interface", &iface])
                    .output();
                run("route", &["-q", "-n", "add", "-host", &ip, "-interface", &iface])
            } else {
                run(
                    "ip",
                    &["route", "replace", &format!("{ip}/32"), "dev", &iface, "src", &src],
                )
            }
        };
        for gone in st.kernel_routes.difference(&want) {
            del(gone);
        }
        let mut done = HashSet::new();
        for new in want.iter().filter(|w| !st.kernel_routes.contains(*w)) {
            if add(new) {
                done.insert(*new);
            }
        }
        // What failed is tried again next time.
        st.kernel_routes = st.kernel_routes.intersection(&want).copied().chain(done).collect();
    }

    fn update_hosts(&self) {
        {
            let mut st = self.state.lock().unwrap();
            self.settle_names(&mut st);
            self.lan_rebuild(&mut st);
        }
        self.update_known_hosts();
        if !self.cfg.manage_hosts {
            return;
        }
        // One at a time, so an older block never replaces a newer one. The file is written
        // without the state: another program may hold it up.
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = WRITING.lock().unwrap();
        let mut aliases = self.ext_host_names();
        let st = self.state.lock().unwrap();
        aliases.extend(self.lan_names(&st));
        let v6 = |id: &NodeId| self.my_ip6.map(|_| overlay_ip6(&self.net, id));
        let mut entries = vec![crate::hosts::Entry {
            name: st.my_name.clone(),
            v4: Some(self.my_ip),
            v6: self.my_ip6,
            id: self.ident.id,
        }];
        // If two nodes share a name, the plain name goes to the one `name_rank` puts first (e.g.
        // a machine that was set up again gets its name back from its old identity).
        let mut others: Vec<_> = st.records.values().collect();
        others.sort_by_key(|r| self.name_rank(&st, r));
        let others: Vec<_> = others
            .into_iter()
            .map(|r| {
                let ip = r.info.ip();
                crate::hosts::Entry {
                    name: r.info.name.clone(),
                    v4: (!st.v4_withheld.contains(&ip)).then_some(ip),
                    v6: v6(&r.info.id).filter(|_| r.info.ipv6),
                    id: r.info.id,
                }
            })
            .collect();
        entries.extend(others);
        let taken: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
        let suffix = crate::networks::suffix(&self.dir);
        let block = crate::hosts::render(&entries, &suffix) + &crate::hosts::render_aliases(&aliases, &taken, &suffix);
        if block == st.hosts_written {
            return;
        }
        drop(st);
        match crate::hosts::write(crate::networks::name(&self.dir).as_deref(), Some(&block)) {
            Ok(()) => self.state.lock().unwrap().hosts_written = block,
            Err(e) => warn!("updating /etc/hosts: {e} (set manage_hosts = false to disable)"),
        }
    }

    // ----------------------------------------------------------------------------- control

    pub fn status(&self) -> Status {
        let st = self.state.lock().unwrap();
        let mut peers: Vec<PeerStatus> = st
            .records
            .values()
            .map(|r| {
                let id = r.info.id;
                let udp = st.udp_paths.get(&id).filter(|p| p.usable());
                let path = if let Some(p) = udp {
                    format!(
                        "direct UDP {}{}",
                        p.addr,
                        if p.splitting() { " (small MTU: splitting)" } else { "" }
                    )
                } else if let Some(l) = st.links.get(&id) {
                    format!("direct {}", l.addr)
                } else if let Some(hop) = self.next_hop(&st, &id) {
                    let via = st.records.get(&hop).map(|r| r.info.name.clone()).unwrap_or(hop.short());
                    format!("relay via {via}")
                } else if self.is_online(&st, &id) {
                    NO_ROUTE.into()
                } else {
                    "-".into()
                };
                PeerStatus {
                    name: r.info.name.clone(),
                    admin: st.roster.as_ref().is_some_and(|(_, ro)| ro.admins.contains(&id))
                        && !st.banned.contains_key(&id),
                    client: Self::client_of(&st, &id).map(|c| c.user.clone()),
                    login_user: r.info.login_user.clone(),
                    version: r.info.version.clone(),
                    exit: r.info.exit,
                    id: id.hex(),
                    ip: r.info.ip(),
                    ip6: r.info.ipv6.then(|| overlay_ip6(&self.net, &id)),
                    online: self.is_online(&st, &id),
                    path,
                    rtt_ms: udp
                        .and_then(|p| p.rtt)
                        .or_else(|| st.links.get(&id).and_then(|l| l.rtt))
                        .map(|d| d.as_millis() as u64),
                    endpoints: r.info.endpoints.clone(),
                    last_seen_secs: r.last_heard.map(|t| t.elapsed().as_secs()),
                    tags: r.info.tags.clone(),
                    inventory: r.info.inventory.clone(),
                    objects: r.info.objects.clone(),
                    lan: r.info.lan.clone(),
                    perf: r.info.perf.clone(),
                    measured: r.info.measured,
                    leases: r.info.leases.iter().filter(|l| l.expires > now_ms()).cloned().collect(),
                }
            })
            .collect();
        peers.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
        let (nat, ipv6) = self.nat_report(&st);
        Status {
            on_demand: self.on_demand(&st),
            name: st.my_name.clone(),
            network: self.cfg.network.clone(),
            id: self.ident.id.hex(),
            ip: self.my_ip,
            mesh_ip6: self.my_ip6,
            interface: self.cfg.interface.clone(),
            endpoints: st.my_endpoints.clone(),
            ssh_tunnel: self.cfg.ssh_tunnel.as_ref().map(|t| match t.remote_port {
                0 => format!("{} (outgoing only)", t.server),
                _ => format!("{} -> {}", t.server, t.public_endpoint()),
            }),
            outbound_via: if self.cfg.no_outbound {
                Some("disabled".into())
            } else {
                self.socks.clone()
            },
            warnings: {
                let mut w = range_conflicts(&self.dir, &self.cfg.interface);
                for (_, r, _) in st.pending_rosters.values() {
                    let n = st
                        .records
                        .get(&r.issuer)
                        .map_or_else(|| r.issuer.short(), |x| x.info.name.clone());
                    w.push(format!(
                        "{n} wants to make this network managed with itself as admin; if that's right: \
                         sudo meshvpn admin trust {n}"
                    ));
                }
                for id in st.other_admins.keys().filter(|id| self.is_online(&st, id)) {
                    let n = st.records.get(id).map_or_else(|| id.short(), |r| r.info.name.clone());
                    w.push(format!(
                        "{n} has another list of admins than this node (the admins changed while one of the \
                         two was away). Join the one that is wrong again with a new invite: \
                         sudo meshvpn join --force <invite>"
                    ));
                }
                for (ip, owners) in &st.ip_conflicts {
                    let names: Vec<String> = owners
                        .iter()
                        .map(|id| st.records.get(id).map_or_else(|| id.short(), |r| r.info.name.clone()))
                        .collect();
                    w.push(format!(
                        "address conflict: {ip} is claimed by {}{} - unreachable there (nodes from 0.31.1 on move to another address; older ones need an update, or a ban)",
                        names.join(" and "),
                        if *ip == self.my_ip { " and this node" } else { "" }
                    ));
                }
                let alone = !self.cfg.bootstrap.is_empty()
                    && st.links.is_empty()
                    && st.rejected.is_none()
                    && !st.records.keys().any(|id| self.is_online(&st, id));
                if alone && self.started.elapsed() > Duration::from_secs(30) {
                    let me = st
                        .my_endpoints
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "<this node's address>".into());
                    w.push(format!(
                        "cannot reach any node of the network. If they can reach this node but not the other way \
                         round (this node is on the internet, they are behind a firewall), run on one of them: \
                         meshvpn connect {me}{}",
                        if crate::sys::wsl_nat() {
                            " - but this node runs in WSL2's NAT networking, so nothing reaches it from outside: \
                             see \"port mapping\" below"
                        } else {
                            ""
                        }
                    ));
                }
                w.extend(self.exit_status(&st).1);
                // With IPv6 a clash is taken care of (see sync_routes): no warning then.
                if self.my_ip6.is_none() {
                    w.extend(st.address_clashes.iter().cloned());
                }
                w
            },
            exit_offer: st.exit_offer,
            exit_via: self.exit_status(&st).0,
            lan_devices: self.lan_status(&st),
            // Before the roster is here: the admins the invite named.
            admins: st
                .roster
                .as_ref()
                .map(|(_, r)| r.admins.as_slice())
                .or_else(|| st.invited.then_some(st.trusted_admins.as_slice()))
                .map(|admins| {
                    admins
                        .iter()
                        .filter(|id| !st.banned.contains_key(id))
                        .map(|id| {
                            if *id == self.ident.id {
                                st.my_name.clone()
                            } else {
                                st.records.get(id).map_or_else(|| id.short(), |r| r.info.name.clone())
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            is_admin: st
                .roster
                .as_ref()
                .is_some_and(|(_, r)| r.admins.contains(&self.ident.id)),
            port_mapping: match (&st.port_mapping, &st.port_mapping_note) {
                (_, Some(n)) => Some(n.clone()),
                (Some(m), None) => Some(format!("{}, public {}", m.describe(), m.external)),
                _ => None,
            },
            rendezvous: self.rendezvous_status(&st),
            nat: nat.as_ref().map(|n| n.describe()),
            nat_hard: nat == Some(udp::NatKind::ChangesPort),
            ipv6,
            extension: None,
            version: crate::update::current(),
            update_available: st.update_available.clone(),
            auto_update: self.auto_update(),
            update_problem: st.update_problem.clone().filter(|_| self.auto_update()),
            banned: st.banned.values().cloned().collect(),
            socks: matches!(self.io, PacketIo::Userspace(_)).then(|| self.cfg.socks_listen.clone()),
            // Also while links are left: a node whose invite another node used first still has
            // them for a while, at members that haven't heard of the earlier one yet.
            turned_away: st
                .rejected
                .as_ref()
                .filter(|_| st.links.is_empty() || st.my_invite_lost)
                .map(|(by, why)| format!("{by}: {why}")),
            ssh_refused: st
                .ssh_refused
                .iter()
                .map(|(at, text)| format!("{} min ago: {text}", now_ms().saturating_sub(*at) / 60_000))
                .collect(),
            ssh_server: st.my_ssh_host_key.as_ref().map(|k| {
                if *k == crate::sshserver::host_key_line(&self.ident) {
                    "built-in".to_string()
                } else {
                    "sshd".to_string()
                }
            }),
            tags: st.my_tags.clone(),
            inventory: st.inventory.clone(),
            lan: crate::net::local_lans()
                .into_iter()
                .map(|(_, ip, p)| format!("{ip}/{p}"))
                .collect(),
            perf: st.perf.values().cloned().collect(),
            measured: st.measured,
            objects: st.objects_ad.clone(),
            leases: Self::published_leases(&st),
            peers,
            client: Self::client_of(&st, &self.ident.id).cloned(),
        }
    }

    // ----------------------------------------------------------------------------- updates

    fn update_client(&self) -> Result<reqwest::Client> {
        if self.cfg.no_outbound && self.socks.is_none() {
            bail!("this node does not connect out (no_outbound), so it cannot reach GitHub");
        }
        crate::update::client(self.socks.as_deref())
    }

    /// Checks GitHub for a newer release and (unless `check_only`) installs it and restarts.
    pub async fn update_now(self: &Arc<Self>, check_only: bool, force: bool) -> Result<String> {
        use crate::update;
        let client = self.update_client()?;
        let tag = update::latest_tag(&client).await?;
        if !update::is_newer(&tag, &update::current()) {
            self.state.lock().unwrap().update_available = None;
            return Ok(format!("meshvpn {} is up to date", update::current()));
        }
        self.state.lock().unwrap().update_available = Some(tag.clone());
        if check_only {
            return Ok(format!("meshvpn {tag} is available (running {})", update::current()));
        }
        if update::is_dev_build() && !force {
            bail!("this is a development build - update it with git pull && cargo build (or use --force)");
        }
        info!("updating to meshvpn {tag}");
        let exe = update::install(&client, &tag).await?;
        info!("installed meshvpn {tag}; restarting");
        let node = self.clone();
        tokio::spawn(async move {
            // Give the control socket a moment to deliver the answer.
            tokio::time::sleep(Duration::from_millis(500)).await;
            node.restart(exe);
        });
        Ok(format!("updated {} -> {tag}, restarting", update::current()))
    }

    /// `meshvpn autoupdate on`: read from the configuration each time, so switching it takes
    /// effect without a restart.
    fn auto_update(&self) -> bool {
        Config::load(&self.dir).is_ok_and(|c| c.auto_update) && !crate::update::is_dev_build()
    }

    async fn update_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut last_try: Option<Instant> = None;
        loop {
            let wait = if self.auto_update() {
                last_try = Some(Instant::now());
                self.auto_update_round().await
            } else {
                // Only checks: new releases are installed with `meshvpn update`.
                self.state.lock().unwrap().update_problem = None;
                match self.update_now(true, false).await {
                    Ok(msg) if msg.contains("available") => {
                        info!(
                            "{msg} - install it with: {} (or let it update by itself: {})",
                            crate::config::hint("sudo meshvpn update"),
                            crate::config::hint("sudo meshvpn autoupdate on")
                        )
                    }
                    Ok(msg) => debug!("{msg}"),
                    Err(e) => debug!("update check failed: {e:#}"),
                }
                UPDATE_CHECK_EVERY
            };
            // Spread checks out so a whole network does not hit GitHub at once.
            let jitter = Duration::from_secs(rand::rngs::OsRng.next_u64() % (wait.as_secs() / 6).max(1));
            tokio::select! {
                _ = tokio::time::sleep(wait + jitter) => {}
                // Another node runs a newer version: try now, but not more often than this.
                _ = self.update_wake.notified() => {
                    if let Some(t) = last_try {
                        let since = t.elapsed();
                        if since < AUTO_UPDATE_MIN_GAP {
                            tokio::time::sleep(AUTO_UPDATE_MIN_GAP - since).await;
                        }
                    }
                }
            }
        }
    }

    /// One try of an automatic update. Returns how long until the next one.
    async fn auto_update_round(self: &Arc<Self>) -> Duration {
        use crate::update;
        // Another network's meshvpn on this machine updated the program already: run that.
        if let Ok(exe) = update::current_exe()
            && let Some(v) = update::installed_version(&exe)
            && update::is_newer(&v, &update::current())
        {
            info!("meshvpn {v} is installed already (updated by another network's meshvpn); restarting");
            self.restart(exe);
        }
        match self.update_now(false, false).await {
            Ok(msg) => {
                debug!("automatic update: {msg}");
                self.state.lock().unwrap().update_problem = None;
                UPDATE_CHECK_EVERY
            }
            Err(e) => {
                let e = format!("{e:#}");
                // A download that arrived but doesn't check out, or can't be installed, is no
                // matter of the way out.
                let local = [
                    "does not connect out",
                    "not installing",
                    "writing",
                    "replacing",
                    "moving",
                ];
                let why = if local.iter().any(|k| e.contains(k)) {
                    format!("the update failed: {e}")
                } else {
                    format!(
                        "GitHub could not be reached ({e}). Behind a proxy that wants a login in the browser? \
                         Log in there - meshvpn tries again every {} minutes (or right away: {})",
                        AUTO_UPDATE_RETRY.as_secs() / 60,
                        crate::config::hint("sudo meshvpn update")
                    )
                };
                let mut st = self.state.lock().unwrap();
                if st.update_problem.as_deref() != Some(why.as_str()) {
                    warn!("automatic update: {why}");
                }
                st.update_problem = Some(why);
                AUTO_UPDATE_RETRY
            }
        }
    }

    /// With `auto_update`: wakes the update loop once per newer version another node runs.
    fn note_newer_versions(&self, st: &mut State) {
        let current = crate::update::current();
        let newest = st
            .records
            .values()
            .filter(|r| self.is_online(st, &r.info.id))
            .map(|r| r.info.version.clone())
            .filter(|v| crate::update::is_newer(v, &current))
            .max_by(|a, b| {
                if crate::update::is_newer(a, b) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            });
        if let Some(v) = newest
            && st.newer_seen.as_ref().is_none_or(|s| crate::update::is_newer(&v, s))
        {
            st.newer_seen = Some(v.clone());
            if self.auto_update() {
                info!("{v} runs on another node: looking for the update");
                self.update_wake.notify_one();
            }
        }
    }

    /// Replaces this process with the (new) binary, keeping pid and arguments.
    fn restart(&self, exe: PathBuf) {
        self.save_state();
        crate::ssh::kill_all();
        std::fs::remove_file(crate::control::socket_path(&self.dir)).ok();
        // Nothing of this process may live on in the new one: on macOS the utun interface stays
        // as long as its descriptor is open (one more interface with every update otherwise).
        #[cfg(unix)]
        unsafe {
            let max = libc::sysconf(libc::_SC_OPEN_MAX).clamp(256, 65536) as i32;
            for fd in 3..max {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
        #[cfg(unix)]
        let err = {
            use std::os::unix::process::CommandExt;
            std::process::Command::new(&exe)
                .args(std::env::args_os().skip(1))
                .exec()
        };
        // Windows: no exec - start the new binary and make room for it.
        #[cfg(windows)]
        let err = match std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .spawn()
        {
            Ok(_) => std::process::exit(0),
            Err(e) => e,
        };
        // exec only returns on failure; let the service manager restart us.
        warn!("restarting {}: {err}", exe.display());
        std::process::exit(1);
    }

    /// `meshvpn tag add/rm`: changes this node's tags and tells everyone.
    pub fn set_tags(&self, add: Vec<String>, remove: Vec<String>) -> Result<Vec<String>> {
        if let Some(t) = add.iter().find(|t| !crate::proto::valid_tag(t)) {
            bail!("invalid tag {t:?} (use a-z, 0-9, - _ . =)");
        }
        let mut st = self.state.lock().unwrap();
        let mut tags = st.my_tags.clone();
        tags.retain(|t| !remove.contains(t));
        for t in add {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        if tags.len() > 32 {
            bail!("at most 32 tags");
        }
        let mut cfg = Config::load(&self.dir)?;
        cfg.tags = tags.clone();
        cfg.save(&self.dir)?;
        st.my_tags = tags.clone();
        self.announce(&mut st);
        Ok(tags)
    }

    // ----------------------------------------------------------------------------- measuring

    /// Throughput to `peer` over the path real traffic takes (UDP, a link or a relay); from
    /// older nodes only over a direct link.
    async fn bench(self: &Arc<Self>, peer: NodeId, bytes: u64) -> Option<f32> {
        let over_data_path = {
            let st = self.state.lock().unwrap();
            st.records
                .get(&peer)
                .is_some_and(|r| crate::update::at_least(&r.info.version, IP_BENCH_VERSION))
        };
        if over_data_path {
            return self.bench_ip(peer, bytes).await;
        }
        self.bench_link(peer, bytes).await
    }

    /// Test data as IP packets of protocol 253 (experiments) through the normal data path; the
    /// peer counts them and reports the rate it received.
    async fn bench_ip(self: &Arc<Self>, peer: NodeId, bytes: u64) -> Option<f32> {
        let dst = self.state.lock().unwrap().ip_of.get(&peer).copied()?;
        let id = rand::rngs::OsRng.next_u64();
        let (otx, orx) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().bench_wait.insert(id, otx);
        let run = async {
            for _ in 0..2 {
                self.send_packet_waiting(dst, &self.bench_packet(dst, BENCH_START, id, 0, 64))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let size = self.cfg.mtu as usize;
            let data = self.bench_packet(dst, BENCH_DATA, id, 0, size);
            let mut sent = 0u64;
            let mut n = 0u32;
            let stop = Instant::now() + MAX_MEASURE_TIME;
            while sent < bytes && Instant::now() < stop {
                self.send_packet_waiting(dst, &data).await;
                sent += size as u64;
                n += 1;
                if n.is_multiple_of(32) {
                    tokio::task::yield_now().await;
                }
            }
            // The end marker until the result comes back: on a busy path (a relay's full
            // queue, UDP) the marker or the answer can get lost.
            let mut orx = orx;
            for _ in 0..10 {
                self.send_packet_waiting(dst, &self.bench_packet(dst, BENCH_END, id, sent, 64))
                    .await;
                if let Ok(r) = timeout(Duration::from_secs(1), &mut orx).await {
                    return r.ok();
                }
            }
            None
        };
        let res = timeout(Duration::from_secs(30 + bytes / 2_000_000), run)
            .await
            .ok()
            .flatten();
        self.state.lock().unwrap().bench_wait.remove(&id);
        res
    }

    /// Round trip over the data path (for peers reached through relays), best of three.
    async fn ping_ip(self: &Arc<Self>, peer: NodeId) -> Option<Duration> {
        let dst = self.state.lock().unwrap().ip_of.get(&peer).copied()?;
        let mut best: Option<Duration> = None;
        for _ in 0..3 {
            let id = rand::rngs::OsRng.next_u64();
            let (otx, orx) = tokio::sync::oneshot::channel();
            self.state.lock().unwrap().bench_wait.insert(id, otx);
            let t0 = Instant::now();
            self.send_packet(dst, &self.bench_packet(dst, BENCH_PING, id, 0, 64));
            if timeout(Duration::from_secs(2), orx).await.is_ok_and(|r| r.is_ok()) {
                let rtt = t0.elapsed();
                best = Some(best.map_or(rtt, |b| b.min(rtt)));
            }
            self.state.lock().unwrap().bench_wait.remove(&id);
        }
        best
    }

    /// An IPv4 packet of protocol 253 from us to `dst`, `size` bytes long:
    /// payload `MVB1 | kind | id u64 | value u64`, zero padded.
    fn bench_packet(&self, dst: Ipv4Addr, kind: u8, id: u64, value: u64, size: usize) -> Vec<u8> {
        let size = size.max(20 + 21);
        let mut p = vec![0u8; size];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(size as u16).to_be_bytes());
        p[6] = 0x40; // don't fragment
        p[8] = 64;
        p[9] = BENCH_PROTO;
        p[12..16].copy_from_slice(&self.my_ip.octets());
        p[16..20].copy_from_slice(&dst.octets());
        let sum = crate::net::ip_checksum(&p[..20]);
        p[10..12].copy_from_slice(&sum.to_be_bytes());
        p[20..24].copy_from_slice(BENCH_MAGIC);
        p[24] = kind;
        p[25..33].copy_from_slice(&id.to_be_bytes());
        p[33..41].copy_from_slice(&value.to_be_bytes());
        p
    }

    fn handle_ip_bench(&self, p: &[u8]) {
        let src = Ipv4Addr::new(p[12], p[13], p[14], p[15]);
        let kind = p[24];
        let id = u64::from_be_bytes(p[25..33].try_into().unwrap());
        let value = u64::from_be_bytes(p[33..41].try_into().unwrap());
        let mut st = self.state.lock().unwrap();
        match kind {
            BENCH_START => {
                // A few tests at a time, two per sender: anyone can send start markers, and
                // each would otherwise be kept (and looked through) for minutes.
                st.bench_ip_rx.retain(|_, b| b.2.elapsed() < Duration::from_secs(120));
                let from_src = st.bench_ip_rx.values().filter(|b| b.3 == src).count();
                if st.bench_ip_rx.contains_key(&id) || from_src >= 2 || st.bench_ip_rx.len() >= 16 {
                    return;
                }
                let now = Instant::now();
                st.bench_ip_rx.insert(id, (now, 0, now, src));
            }
            BENCH_DATA => {
                if let Some(b) = st.bench_ip_rx.get_mut(&id).filter(|b| b.3 == src) {
                    b.1 += p.len() as u64;
                    b.2 = Instant::now();
                }
            }
            BENCH_END => {
                let mbps = match st.bench_ip_rx.remove(&id) {
                    Some((first, got, last, _)) => {
                        let secs = last.duration_since(first).as_secs_f64().max(1e-4);
                        let mbps = (got as f64 * 8.0 / secs / 1e6) as f32;
                        debug!("throughput test from {src}: {got} of {value} bytes, {mbps:.0} Mbit/s");
                        st.bench_ip_done.retain(|_, d| d.1.elapsed() < Duration::from_secs(60));
                        if st.bench_ip_done.len() < 64 {
                            st.bench_ip_done.insert(id, (mbps, Instant::now()));
                        }
                        mbps
                    }
                    // A repeated end marker: the answer got lost, send it again.
                    None => match st.bench_ip_done.get(&id) {
                        Some(d) => d.0,
                        None => return,
                    },
                };
                drop(st);
                let reply = self.bench_packet(src, BENCH_RESULT, id, u64::from(mbps.to_bits()), 64);
                for _ in 0..3 {
                    self.send_packet(src, &reply);
                }
            }
            BENCH_RESULT | BENCH_PONG => {
                if let Some(w) = st.bench_wait.remove(&id) {
                    let _ = w.send(f32::from_bits(value as u32));
                }
            }
            BENCH_PING => {
                drop(st);
                self.send_packet(src, &self.bench_packet(src, BENCH_PONG, id, 0, 64));
            }
            _ => {}
        }
    }

    /// Throughput to a directly linked peer: sends `bytes` of test data, the peer reports
    /// how fast it arrived.
    async fn bench_link(self: &Arc<Self>, peer: NodeId, bytes: u64) -> Option<f32> {
        let (tx, id, done) = {
            let mut st = self.state.lock().unwrap();
            let tx = st.links.get(&peer)?.tx.clone();
            let id = rand::rngs::OsRng.next_u64();
            let (otx, orx) = tokio::sync::oneshot::channel();
            st.bench_wait.insert(id, otx);
            (tx, id, orx)
        };
        let msg = serde_json::to_vec(&BenchMsg { id, mbps: 0.0 }).unwrap();
        let data = frame(T_BENCH_DATA, &vec![0u8; 60_000]);
        let run = async {
            tx.send(frame(T_BENCH_START, &msg)).await.ok()?;
            let mut sent = 0u64;
            let stop = Instant::now() + MAX_MEASURE_TIME;
            while sent < bytes && Instant::now() < stop {
                tx.send(data.clone()).await.ok()?;
                sent += 60_000;
            }
            tx.send(frame(T_BENCH_END, &msg)).await.ok()?;
            done.await.ok()
        };
        let res = timeout(Duration::from_secs(90), run).await.ok().flatten();
        self.state.lock().unwrap().bench_wait.remove(&id);
        res
    }

    /// Round trip to a directly linked peer, measured now.
    async fn ping(&self, peer: NodeId) -> Option<Duration> {
        let before = {
            let mut st = self.state.lock().unwrap();
            let link = st.links.get_mut(&peer)?;
            let sent = link.rtt.take();
            let f = frame(T_PING, &(self.started.elapsed().as_micros() as u64).to_be_bytes());
            let _ = link.tx.try_send(f);
            sent
        };
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let st = self.state.lock().unwrap();
            if let Some(rtt) = st.links.get(&peer).and_then(|l| l.rtt) {
                return Some(rtt);
            }
        }
        before
    }

    /// `peer`'s address on a LAN we share, if it answers our authenticated UDP probe there
    /// (only the node itself can: anything else at that address - another site's host in the
    /// same private range, an address it names that isn't its own - doesn't count).
    async fn lan_check(&self, info: &NodeInfo) -> Option<Ipv4Addr> {
        let mine = crate::net::local_lans();
        // Its UDP port: that of its first candidates (its own addresses).
        let port = info
            .udp
            .iter()
            .find_map(|c| c.parse::<SocketAddr>().ok())
            .map(|a| a.port())?;
        let mut want = vec![];
        for l in &info.lan {
            let Some((ip, _)) = crate::net::parse_cidr(l) else {
                continue;
            };
            if !mine
                .iter()
                .any(|(_, m, p)| *m != ip && crate::net::same_subnet(*m, *p, ip))
            {
                continue;
            }
            want.push(ip);
        }
        if want.is_empty() {
            return None;
        }
        let answered = |st: &State| {
            st.udp_answered_from.get(&info.id).and_then(|l| {
                want.iter().copied().find(|ip| {
                    l.iter()
                        .any(|(a, at)| *a == IpAddr::V4(*ip) && at.elapsed() < Duration::from_secs(120))
                })
            })
        };
        if let Some(ip) = answered(&self.state.lock().unwrap()) {
            return Some(ip);
        }
        for _ in 0..3 {
            for ip in &want {
                self.udp_probe_to(&info.id, SocketAddr::new(IpAddr::V4(*ip), port));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(ip) = answered(&self.state.lock().unwrap()) {
                return Some(ip);
            }
        }
        None
    }

    /// A peer's own private address that a direct path to it already uses, outside the subnets
    /// of this machine (pods on different machines of a cluster are routed to each other, not in
    /// one subnet). The path is authenticated, so the address is really that node's, and it is
    /// one of its own interfaces: no NAT between, NCCL can use it as it is.
    fn direct_lan(&self, info: &NodeInfo) -> Option<Ipv4Addr> {
        let st = self.state.lock().unwrap();
        let mut seen: Vec<IpAddr> = vec![];
        if let Some(p) = st.udp_paths.get(&info.id).filter(|p| p.usable()) {
            seen.push(p.addr.ip());
        }
        if let Some(l) = st.links.get(&info.id)
            && let Ok(a) = l.addr.parse::<SocketAddr>()
        {
            seen.push(a.ip());
        }
        let own: Vec<Ipv4Addr> = info
            .lan
            .iter()
            .filter_map(|l| crate::net::parse_cidr(l))
            .map(|(ip, _)| ip)
            .collect();
        let mine: Vec<Ipv4Addr> = crate::net::local_lans().into_iter().map(|(_, ip, _)| ip).collect();
        seen.into_iter().find_map(|ip| match ip {
            IpAddr::V4(v4) if v4.is_private() && own.contains(&v4) && !mine.contains(&v4) => Some(v4),
            _ => None,
        })
    }

    /// Fills our row of the network matrix: RTT and LAN path for every online peer, and the
    /// throughput of direct links when `bytes` > 0. Then tells everyone.
    pub async fn measure(self: Arc<Self>, only: Option<Vec<NodeId>>, bytes: u64) {
        // A group (net check, net matrix --measure): direct paths first, so the round trips and
        // LAN paths are those its traffic will take (not the relays of a big network).
        let on_demand = self.on_demand(&self.state.lock().unwrap());
        if let Some(o) = only.as_ref().filter(|_| on_demand) {
            self.open_paths(o, Duration::from_secs(3)).await;
        }
        let peers: Vec<NodeInfo> = {
            let st = self.state.lock().unwrap();
            st.records
                .values()
                .filter(|r| self.is_online(&st, &r.info.id))
                // On its own, a node measures only the direct paths it has: no relayed
                // pings, which in a big network would be many.
                .filter(|r| match &only {
                    Some(o) => o.contains(&r.info.id),
                    None => self.direct(&st, &r.info.id),
                })
                .map(|r| r.info.clone())
                .collect()
        };
        if peers.is_empty() {
            return; // nothing measured: no new details to sign and send
        }
        // Round trips first: during throughput tests pings queue behind the test data.
        let mut rtts = HashMap::new();
        for info in &peers {
            let mut rtt = self.ping(info.id).await;
            let (udp_rtt, newer) = {
                let st = self.state.lock().unwrap();
                (
                    st.udp_paths.get(&info.id).and_then(|p| p.rtt),
                    crate::update::at_least(&info.version, IP_BENCH_VERSION),
                )
            };
            rtt = rtt.or(udp_rtt);
            // Neither a link nor a UDP path: the peer is reached through relays.
            if rtt.is_none() && newer {
                rtt = self.ping_ip(info.id).await;
            }
            rtts.insert(info.id, rtt);
        }
        for info in peers {
            let rtt = rtts.remove(&info.id).flatten();
            // Test data only over a direct path: through relays it would load other nodes'
            // links (and the gossip and pings on them).
            let direct = self.direct(&self.state.lock().unwrap(), &info.id);
            let mbps = if bytes > 0 && direct {
                self.bench(info.id, bytes).await
            } else {
                None
            };
            let lan_ip = match self.lan_check(&info).await {
                Some(ip) => Some(ip),
                None => self.direct_lan(&info),
            };
            // Several streams, as NCCL uses it: one TCP stream doesn't fill a fast link.
            let lan_mbps = match lan_ip {
                Some(ip) if bytes > 0 && direct => crate::share::lan_throughput(&self, info.id, ip, 4, 1.5).await,
                _ => None,
            };
            let mut st = self.state.lock().unwrap();
            let rtt_us = rtt
                .or_else(|| st.links.get(&info.id).and_then(|l| l.rtt))
                .or_else(|| st.udp_paths.get(&info.id).and_then(|p| p.rtt))
                .map(|d| d.as_micros() as u32);
            let old = st.perf.get(&info.id);
            let old_mbps = old.and_then(|p| p.mesh_mbps);
            let old_lan = old
                .filter(|p| p.lan_ip == lan_ip.map(|i| i.to_string()))
                .and_then(|p| p.lan_mbps);
            st.perf.insert(
                info.id,
                Perf {
                    peer: info.id,
                    rtt_us,
                    mesh_mbps: mbps.or(old_mbps),
                    lan_ip: lan_ip.map(|i| i.to_string()),
                    lan_mbps: lan_mbps.or(old_lan),
                    at: now_ms(),
                },
            );
        }
        let mut st = self.state.lock().unwrap();
        let alive: HashSet<NodeId> = st.records.keys().copied().collect();
        st.perf.retain(|id, _| alive.contains(id));
        if bytes > 0 {
            st.measured = now_ms();
        }
        self.announce(&mut st);
    }

    /// `meshvpn net matrix --measure`: measures from this node to `nodes` (at most
    /// `MAX_MEASURE_NODES`), with test data only over direct paths. Never on another node's
    /// request: one request making many nodes send would let a single user flood the network.
    pub fn start_measure(self: &Arc<Self>, nodes: Vec<NodeId>, bytes: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let others: Vec<NodeId> = nodes.into_iter().filter(|n| *n != self.ident.id).collect();
        // Nothing to measure would still re-sign and send our record: anyone could loop it.
        if others.is_empty() {
            bail!("name the nodes to measure towards");
        }
        if others.len() > MAX_MEASURE_NODES {
            bail!(
                "at most {MAX_MEASURE_NODES} nodes per measurement ({} asked)",
                others.len()
            );
        }
        if st.measuring {
            bail!("a measurement is already running on this node");
        }
        st.measuring = true;
        let node = self.clone();
        tokio::spawn(async move {
            node.clone().measure(Some(others), bytes.min(MAX_MEASURE_BYTES)).await;
            node.state.lock().unwrap().measuring = false;
        });
        Ok(())
    }

    // ----------------------------------------------------------------------------- sharing

    /// Network keys, current first (the chunk server accepts any of them during a rotation).
    pub fn network_keys(&self) -> Vec<[u8; 32]> {
        let st = self.state.lock().unwrap();
        let mut keys: Vec<(u32, [u8; 32])> = st.keys.iter().map(|(v, k)| (*v, *k)).collect();
        keys.sort_by_key(|(v, _)| std::cmp::Reverse(*v));
        keys.into_iter().map(|(_, k)| k).collect()
    }

    /// The stored network keys with their versions.
    pub fn network_key_versions(&self) -> Vec<(u32, [u8; 32])> {
        let st = self.state.lock().unwrap();
        st.keys.iter().map(|(v, k)| (*v, *k)).collect()
    }

    /// `server`: the node it is said to. Without it (before 0.34.39) that node could pass the
    /// signature on to another one and be taken for the client there.
    fn share_hello_bytes(&self, server: &NodeId, nonce: &[u8; 32], said: &[u8]) -> Vec<u8> {
        let mut m = format!("meshvpn share hello v2\n{}\n", self.net).into_bytes();
        m.extend_from_slice(&server.0);
        m.extend_from_slice(nonce);
        m.extend_from_slice(said);
        m
    }

    /// What this node answers the nonce of share server `server` with: its id and its signature,
    /// over `said` too (the rest of the hello).
    pub fn share_proof(&self, server: &NodeId, nonce: &[u8; 32], said: &[u8]) -> (NodeId, String) {
        (
            self.ident.id,
            crate::keys::b64(&self.ident.sign(&self.share_hello_bytes(server, nonce, said))),
        )
    }

    /// The key of a share connection with `peer`: of both nodes' own keys (X25519), so only
    /// the two know it, and bound to `context`. None: no record of `peer`.
    pub fn share_link_key(&self, peer: &NodeId, context: &[u8]) -> Option<[u8; 32]> {
        let noise = self.state.lock().unwrap().records.get(peer)?.info.noise_pub;
        Some(self.ident.share_key(&noise, context))
    }

    /// May the share client that proved a network key of `version` and signed our `nonce` as
    /// node `id` fetch here?
    pub fn share_admits(&self, id: &NodeId, version: u32, nonce: &[u8; 32], said: &[u8], sig: &str) -> bool {
        let Ok(sig) = crate::keys::unb64(sig) else {
            return false;
        };
        crate::keys::verify(id, &self.share_hello_bytes(&self.ident.id, nonce, said), &sig).is_ok()
            && self.share_member(id, version)
    }

    /// What a link asks of a node too: not banned, admitted, and with an old key only if the new
    /// one was sealed for it. Asked before every request: a ban ends open connections.
    pub fn share_member(&self, id: &NodeId, version: u32) -> bool {
        let st = self.state.lock().unwrap();
        *id == self.ident.id
            || (Self::admitted(&st, id)
                && (version >= st.key_version || st.rotation.as_ref().is_some_and(|r| r.seals_for(id))))
    }

    /// In userspace mode, connections into the mesh go through our own SOCKS proxy.
    pub fn socks_addr(&self) -> Option<String> {
        matches!(self.io, PacketIo::Userspace(_)).then(|| self.cfg.socks_listen.clone())
    }

    /// Re-announces which objects we serve.
    pub fn objects_changed(&self) {
        let mut st = self.state.lock().unwrap();
        st.objects_ad = self.shares.ads();
        self.announce(&mut st);
    }

    /// Online nodes that have object `id`, best first (verified LAN path, then low RTT).
    pub fn holders(&self, id: &str) -> Vec<crate::share::Holder> {
        let st = self.state.lock().unwrap();
        let mut list: Vec<(bool, u32, crate::share::Holder)> = st
            .records
            .values()
            .filter(|r| self.is_online(&st, &r.info.id) && r.info.objects.iter().any(|o| o.id == id))
            .map(|r| {
                let perf = st.perf.get(&r.info.id);
                let lan_ip = perf.and_then(|p| p.lan_ip.as_ref()).and_then(|ip| ip.parse().ok());
                let rtt = perf.and_then(|p| p.rtt_us).unwrap_or(u32::MAX);
                let h = crate::share::Holder {
                    id: r.info.id,
                    name: r.info.name.clone(),
                    mesh_ip: r.info.ip(),
                    lan_ip,
                };
                (lan_ip.is_none(), rtt, h)
            })
            .collect();
        list.sort_by_key(|(no_lan, rtt, _)| (*no_lan, *rtt));
        list.into_iter().map(|(_, _, h)| h).collect()
    }

    /// Keeps the inventory (load, free memory, GPU use) fresh.
    async fn inventory_loop(self: Arc<Self>) {
        let userspace = matches!(self.io, PacketIo::Userspace(_));
        // Light measurements (RTT, LAN paths) every 5 minutes; throughput only on request.
        let node = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            loop {
                node.clone().measure(None, 0).await;
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
        });
        loop {
            tokio::time::sleep(REANNOUNCE).await;
            if let Ok(inv) = tokio::task::spawn_blocking(move || crate::inventory::collect(userspace)).await {
                self.state.lock().unwrap().inventory = Some(inv);
            }
        }
    }

    /// `meshvpn rename NEW`: new name for this node; identity, IP and permissions stay.
    /// `meshvpn ssh default-user`: the account others log in as by default.
    pub fn set_login_user(&self, user: Option<String>) -> Result<String> {
        if let Some(u) = &user
            && !crate::proto::valid_user(u)
        {
            bail!("invalid user name {u:?}");
        }
        let mut cfg = Config::load(&self.dir)?;
        cfg.ssh_default_user = user.clone();
        cfg.save(&self.dir)?;
        let mut st = self.state.lock().unwrap();
        st.login_user = user.clone();
        self.announce(&mut st);
        Ok(match user {
            Some(u) => format!("others now log in here as {u} by default (console, desktop)"),
            None => "default login removed".into(),
        })
    }

    pub fn rename(&self, new: &str) -> Result<String> {
        let name = crate::config::sanitize_name(new);
        let mut st = self.state.lock().unwrap();
        if name == st.my_name {
            bail!("this node is already called {name}");
        }
        check_name_free(&name, st.records.values().map(|r| &r.info.name))?;
        let mut cfg = Config::load(&self.dir)?;
        cfg.name = name.clone();
        cfg.save(&self.dir)?;
        let old = std::mem::replace(&mut st.my_name, name.clone());
        self.announce(&mut st);
        drop(st);
        self.update_hosts();
        info!("renamed this node: {old} -> {name}");
        let mut msg = format!(
            "renamed {old} -> {name}; the other nodes see it as {name}.{} within seconds",
            crate::networks::suffix(&self.dir)
        );
        if name != new.trim() {
            msg.push_str(&format!(
                " (names may only contain a-z, 0-9 and -, so {new:?} became {name:?})"
            ));
        }
        Ok(msg)
    }

    /// Adds a node address to dial (and remembers it in the config).
    pub fn add_peer(&self, addr: String) -> Result<()> {
        {
            let mut st = self.state.lock().unwrap();
            if !st.extra_bootstrap.contains(&addr) && !self.cfg.bootstrap.contains(&addr) {
                st.extra_bootstrap.push(addr.clone());
            }
            st.backoff.remove(&format!("boot:{addr}"));
        }
        let mut cfg = Config::load(&self.dir)?;
        if !cfg.bootstrap.contains(&addr) {
            cfg.bootstrap.push(addr);
            cfg.save(&self.dir)?;
        }
        Ok(())
    }

    /// Kicks the dialer immediately.
    pub fn dial_now(self: &Arc<Self>) {
        let dials = {
            let mut st = self.state.lock().unwrap();
            self.dial_candidates(&mut st)
        };
        for (key, addrs, boot) in dials {
            tokio::spawn(self.clone().dial(key, addrs, boot));
        }
    }
}

/// Refuses a name another node already has: two nodes with one name confuse `<name>.mesh`, and
/// the older one would be cleaned up as "replaced machine".
pub fn check_name_free<'a>(name: &str, mut others: impl Iterator<Item = &'a String>) -> Result<()> {
    if others.any(|other| other == name) {
        bail!(
            "another node is already called {name} - pick another name, or remove that node first \
             (`meshvpn forget {name}` if it is gone for good)"
        );
    }
    Ok(())
}

/// The TUN device; `cfg.interface` becomes its real name (macOS picks `utunN` itself).
fn create_tun(cfg: &mut Config, my_ip: Ipv4Addr, extra: bool) -> std::result::Result<tun::AsyncDevice, String> {
    let mut tcfg = tun::Configuration::default();
    // A further network of this machine routes only its own nodes (see networks.rs): the
    // machine's first network has the whole range.
    let netmask = if extra { Ipv4Addr::BROADCAST } else { OVERLAY_NETMASK };
    tcfg.address(my_ip).netmask(netmask).mtu(cfg.mtu).up();
    #[cfg(any(target_os = "linux", windows))]
    tcfg.tun_name(&cfg.interface);
    // Wintun's driver comes as wintun.dll next to meshvpn.exe.
    #[cfg(windows)]
    {
        let dll = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("wintun.dll")))
            .filter(|d| d.exists())
            .ok_or_else(|| "wintun.dll is missing - it belongs next to meshvpn.exe (reinstall meshvpn)".to_string())?;
        tcfg.platform_config(|p| {
            p.wintun_file(dll.as_os_str());
        });
    }
    #[cfg(target_os = "macos")]
    tcfg.destination(my_ip).platform_config(|p| {
        p.enable_routing(false);
    });
    let dev = tun::create_as_async(&tcfg).map_err(|e| e.to_string())?;
    // Not to programs started from here, such as SSH sessions (the macOS backend leaves it
    // inheritable): raw access to the mesh's packets.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: a descriptor we own; flags only.
        unsafe { libc::fcntl(dev.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    #[cfg(target_os = "macos")]
    {
        use tun::AbstractDevice;
        cfg.interface = dev.tun_name().map_err(|e| e.to_string())?;
        // A further network routes its nodes one by one (sync_routes): the whole range is the
        // first network's.
        if extra {
            return Ok(dev);
        }
        // The whole mesh through this interface (a point-to-point link only routes its peer).
        let net = format!("{}/{}", Ipv4Addr::new(100, 64, 0, 0), OVERLAY_PREFIX);
        let _ = std::process::Command::new("route")
            .args(["-q", "-n", "delete", "-net", &net])
            .output();
        let out = std::process::Command::new("route")
            .args(["-q", "-n", "add", "-net", &net, "-interface", &cfg.interface])
            .output()
            .map_err(|e| format!("route: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "route add {net}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    Ok(dev)
}

/// Puts this node's IPv6 address on the interface. None where IPv6 is off: the mesh works over
/// IPv4 alone then, as before.
fn add_ipv6(cfg: &Config, ip: Ipv6Addr) -> Option<Ipv6Addr> {
    if !cfg.ipv6 || !cfg!(target_os = "linux") {
        return None;
    }
    let read = |f: &str| std::fs::read_to_string(format!("/proc/sys/net/ipv6/conf/{f}/disable_ipv6")).ok();
    match read("all").as_deref().map(str::trim) {
        Some("0") => {}
        Some(_) => {
            info!("IPv6 is off on this machine: the mesh uses IPv4 only");
            return None;
        }
        None => {
            info!("no IPv6 in this kernel: the mesh uses IPv4 only");
            return None;
        }
    }
    let iface = &cfg.interface;
    // New interfaces may start without IPv6 (net.ipv6.conf.default): ours gets it.
    if read(iface).as_deref().map(str::trim) == Some("1") {
        let _ = std::fs::write(format!("/proc/sys/net/ipv6/conf/{iface}/disable_ipv6"), "0");
    }
    // nodad: the address is ours alone, no need to wait for duplicate address detection.
    let out = std::process::Command::new("ip")
        .args(["-6", "addr", "replace", &format!("{ip}/64"), "dev", iface, "nodad"])
        .output();
    match out {
        Ok(o) if o.status.success() => Some(ip),
        Ok(o) => {
            warn!(
                "no IPv6 in the mesh: ip -6 addr add {ip}/64 dev {iface}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            None
        }
        Err(e) => {
            warn!("no IPv6 in the mesh: ip: {e} (it needs the ip command, iproute2)");
            None
        }
    }
}

fn permission_problem(msg: &str) -> bool {
    msg.contains("ermission") || msg.contains("EPERM") || msg.contains("not permitted")
}

/// The TUN device can't be had here (and probably never will): use the userspace stack.
fn tun_unavailable(msg: &str) -> bool {
    let missing = msg.contains("No such file") || msg.contains("No such device") || msg.contains("os error 2");
    // Not root on a normal machine is a mistake (sudo forgotten), not a reason to switch modes.
    let root_or_container = crate::sys::is_root() || crate::userspace::in_container() || crate::config::rootless();
    missing || (permission_problem(msg) && root_or_container)
}

fn tun_error(cfg: &Config, msg: &str) -> anyhow::Error {
    if msg.contains("busy") || msg.contains("os error 16") {
        anyhow!(
            "cannot create network interface {}: it is already in use, most likely by another meshvpn \
             that is still running (see `pgrep -a meshvpn`; if you installed the service, a copy started \
             by hand with `meshvpn up` has to be stopped first)",
            cfg.interface
        )
    } else if crate::userspace::in_container() {
        anyhow!(
            "cannot create network interface {}: {msg}\n  This container has no access to /dev/net/tun.\n  \
             Either start it with   docker run --cap-add=NET_ADMIN --device=/dev/net/tun ...\n  \
             (compose: cap_add: [NET_ADMIN] and devices: [\"/dev/net/tun:/dev/net/tun\"]),\n  \
             or let meshvpn run without it: set  userspace = \"auto\"  in the config.",
            cfg.interface
        )
    } else if permission_problem(msg) {
        anyhow!("cannot create the network interface: {msg}\n  -> meshvpn needs root: run `sudo meshvpn up`")
    } else {
        anyhow!("cannot create network interface {}: {msg}", cfg.interface)
    }
}

const SSH_CLIENT_DROPIN: &str = "/etc/ssh/ssh_config.d/meshvpn.conf";

/// Where the host keys of the mesh nodes are kept for ssh clients.
fn known_hosts_path(dir: &std::path::Path) -> PathBuf {
    if crate::config::rootless() || cfg!(windows) {
        dir.join("known_hosts")
    } else if let Some(n) = crate::networks::name(dir) {
        PathBuf::from(format!("/var/lib/meshvpn/networks/{n}/known_hosts"))
    } else {
        PathBuf::from("/var/lib/meshvpn/known_hosts")
    }
}

/// An ssh client drop-in: mesh host keys are known (no "are you sure" prompts), and in
/// userspace mode `ssh user@host.mesh` goes through meshvpn.
fn ssh_client_config(dir: &std::path::Path, userspace: bool) {
    #[cfg(windows)]
    {
        let _ = dir;
        windows_ssh_config(true, userspace);
    }
    #[cfg(unix)]
    match crate::networks::name(dir) {
        Some(n) => unix_ssh_client_config_extra(dir, &n, userspace),
        None => unix_ssh_client_config(userspace),
    }
}

/// The ssh client drop-in of a further network: its own known hosts, and its own way in. Read
/// before the first network's (`meshvpn-<name>.conf` sorts before `meshvpn.conf`), whose `*.mesh`
/// would otherwise match these names too.
#[cfg(unix)]
fn unix_ssh_client_config_extra(dir: &std::path::Path, name: &str, userspace: bool) {
    if !std::path::Path::new("/etc/ssh/ssh_config.d").is_dir() {
        return;
    }
    let known = known_hosts_path(dir);
    let proxy = if userspace {
        let exe = crate::update::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/local/bin/meshvpn"));
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        format!(
            "{} --dir {} nc %h %p",
            crate::agent::sh_quote(&exe.to_string_lossy()),
            crate::agent::sh_quote(&dir.to_string_lossy())
        )
    } else {
        "none".into()
    };
    let text = format!(
        "# Managed by meshvpn: the nodes of network {name}.
Host *.{name}.mesh *.{name}
             GlobalKnownHostsFile {}
    ProxyCommand {proxy}
",
        known.display()
    );
    let path = ssh_client_dropin_extra(name);
    if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
        return;
    }
    if let Err(e) = std::fs::write(&path, text) {
        debug!("writing {path}: {e}");
    }
}

pub fn ssh_client_dropin_extra(name: &str) -> String {
    format!("/etc/ssh/ssh_config.d/meshvpn-{name}.conf")
}

#[cfg(unix)]
fn unix_ssh_client_config(userspace: bool) {
    if !std::path::Path::new("/etc/ssh/ssh_config.d").is_dir() {
        return;
    }
    let mut text = String::from(
        "# Managed by meshvpn: host keys of the mesh nodes are known.\n\
         Host *\n    GlobalKnownHostsFile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2 /var/lib/meshvpn/known_hosts\n",
    );
    if userspace {
        let exe = crate::update::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/local/bin/meshvpn"));
        text.push_str(&format!(
            "# Userspace mode: ssh to *.mesh hosts goes through meshvpn.\nHost *.mesh\n    ProxyCommand {} nc %h %p\n",
            crate::agent::sh_quote(&exe.to_string_lossy())
        ));
    }
    if std::fs::read_to_string(SSH_CLIENT_DROPIN).is_ok_and(|t| t == text) {
        return;
    }
    if let Err(e) = std::fs::write(SSH_CLIENT_DROPIN, text) {
        debug!("writing {SSH_CLIENT_DROPIN}: {e}");
    }
}

/// `meshvpn uninstall`: remove the ssh client drop-in again.
/// Windows' OpenSSH has no drop-in directory: a marked block in its global ssh_config.
#[cfg(windows)]
fn windows_ssh_config(enable: bool, userspace: bool) {
    const FILE: &str = r"C:\ProgramData\ssh\ssh_config";
    const BEGIN: &str = "# >>> meshvpn: host keys of the mesh nodes are known";
    const END: &str = "# <<< meshvpn";
    let slashes = |p: PathBuf| format!("\"{}\"", p.to_string_lossy().replace('\\', "/"));
    let known = slashes(known_hosts_path(std::path::Path::new(crate::config::SYSTEM_DIR)));
    let mut block = format!("{BEGIN}\nHost *.mesh\n    GlobalKnownHostsFile {known}\n");
    if userspace && let Ok(exe) = crate::update::current_exe() {
        block.push_str(&format!("    ProxyCommand {} nc %h %p\n", slashes(exe)));
    }
    block.push_str(&format!("{END}\n"));
    let old = std::fs::read_to_string(FILE).unwrap_or_default();
    let new = replace_block(&old, BEGIN, END, if enable { &block } else { "" });
    if new != old {
        let _ = std::fs::create_dir_all(r"C:\ProgramData\ssh");
        if let Err(e) = std::fs::write(FILE, new) {
            debug!("writing {FILE}: {e}");
        }
    }
}

/// `old` with the block from `begin` to `end` replaced by `block` (appended if missing).
fn replace_block(old: &str, begin: &str, end: &str, block: &str) -> String {
    // Whole lines, the end after the begin: one block's marker may start another's.
    let line_at = |from: usize, marker: &str| {
        let mut at = from;
        while let Some(i) = old[at..].find(marker) {
            let i = at + i;
            let starts = i == 0 || old.as_bytes()[i - 1] == b'\n';
            let ends = old[i + marker.len()..].is_empty() || old[i + marker.len()..].starts_with('\n');
            if starts && ends {
                return Some(i);
            }
            at = i + marker.len();
        }
        None
    };
    let b = line_at(0, begin);
    let e = b.and_then(|b| line_at(b, end));
    match (b, e) {
        (Some(b), Some(e)) if e > b => {
            let stop = old[e..].find('\n').map_or(old.len(), |n| e + n + 1);
            format!("{}{block}{}", &old[..b], &old[stop..])
        }
        _ if block.is_empty() => old.to_string(),
        _ if old.is_empty() || old.ends_with('\n') => format!("{old}{block}"),
        _ => format!("{old}\n{block}"),
    }
}

pub fn remove_ssh_client_config() {
    #[cfg(windows)]
    windows_ssh_config(false, false);
    if std::fs::read_to_string(SSH_CLIENT_DROPIN).is_ok_and(|t| t.contains("Managed by meshvpn")) {
        let _ = std::fs::remove_file(SSH_CLIENT_DROPIN);
    }
}

/// Rootless: the same for this user, as a marked block in ~/.ssh/config (system files are off
/// limits). Kept up to date when the binary or directory moves.
pub fn user_ssh_config(dir: &std::path::Path, enable: bool) {
    // A further network has its own block, before the first network's (whose *.mesh would
    // match its names too: ssh takes the first value it finds).
    let net = crate::networks::name(dir);
    let (begin, end, hosts) = match &net {
        Some(n) => (
            format!("# >>> meshvpn network {n} (rootless userspace mode): ssh to *.{n}.mesh goes through meshvpn"),
            format!("# <<< meshvpn network {n}"),
            format!("*.{n}.mesh *.{n}"),
        ),
        None => (
            "# >>> meshvpn (rootless userspace mode): ssh to *.mesh goes through meshvpn".to_string(),
            "# <<< meshvpn".to_string(),
            "*.mesh".to_string(),
        ),
    };
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return;
    };
    let ssh_dir = PathBuf::from(home).join(".ssh");
    let file = ssh_dir.join("config");
    let exe = crate::update::current_exe().unwrap_or_else(|_| PathBuf::from("meshvpn"));
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let block = format!(
        "{begin}\nHost {hosts}\n    ProxyCommand {} --dir {} nc %h %p\n    UserKnownHostsFile ~/.ssh/known_hosts {}\n{end}\n",
        crate::agent::sh_quote(&exe.to_string_lossy()),
        crate::agent::sh_quote(&dir.to_string_lossy()),
        crate::agent::sh_quote(&known_hosts_path(&dir).to_string_lossy())
    );
    let old = std::fs::read_to_string(&file).unwrap_or_default();
    let new = if net.is_some() && enable && !old.contains(&begin) {
        format!("{block}{old}")
    } else {
        replace_block(&old, &begin, &end, if enable { &block } else { "" })
    };
    if new == old {
        return;
    }
    let _ = std::fs::create_dir_all(&ssh_dir);
    let _ = crate::sys::set_mode(&ssh_dir, 0o700);
    match std::fs::write(&file, new) {
        Ok(()) => {
            let _ = crate::sys::set_mode(&file, 0o600);
            if enable {
                info!("ssh to <node>.mesh goes through meshvpn ({})", file.display());
            }
        }
        Err(e) => warn!("writing {}: {e}", file.display()),
    }
}

/// Splits records into gossip frames by size (records carry inventory, measurements...).
/// `gossip_frames` for details.
fn details_frames(list: &[SignedDetails]) -> Vec<Vec<u8>> {
    let mut frames = vec![];
    let mut batch: Vec<&SignedDetails> = vec![];
    let mut size = 0;
    for d in list {
        let len = d.data.len() + d.sig.len() + 32;
        if !batch.is_empty() && size + len > GOSSIP_BYTES {
            frames.push(frame(T_DETAILS, &serde_json::to_vec(&batch).unwrap()));
            batch.clear();
            size = 0;
        }
        batch.push(d);
        size += len;
    }
    if !batch.is_empty() {
        frames.push(frame(T_DETAILS, &serde_json::to_vec(&batch).unwrap()));
    }
    frames
}

fn gossip_frames(records: &[SignedInfo]) -> Vec<Vec<u8>> {
    let mut frames = vec![];
    let mut batch: Vec<&SignedInfo> = vec![];
    let mut size = 0;
    for r in records {
        let len = r.data.len() + r.sig.len() + 32;
        if !batch.is_empty() && size + len > GOSSIP_BYTES {
            frames.push(frame(T_GOSSIP, &serde_json::to_vec(&batch).unwrap()));
            batch.clear();
            size = 0;
        }
        batch.push(r);
        size += len;
    }
    if !batch.is_empty() {
        frames.push(frame(T_GOSSIP, &serde_json::to_vec(&batch).unwrap()));
    }
    frames
}

/// A key change after a ban, in as many parts as links need (one, up to 200 members).
struct RotationParts {
    version: u32,
    issuer: NodeId,
    parts: std::collections::BTreeMap<u16, (SignedRotation, Rotation)>,
}

impl RotationParts {
    fn new(signed: SignedRotation, r: Rotation) -> Self {
        RotationParts {
            version: r.version,
            issuer: r.issuer,
            parts: [(r.part, (signed, r))].into(),
        }
    }

    /// `all` in parts of which each fits into one link message.
    fn make(all: Rotation, ident: &Identity) -> Self {
        const ENVELOPES: usize = 200;
        const BANNED: usize = 60;
        let n = all
            .envelopes
            .len()
            .div_ceil(ENVELOPES)
            .max(all.banned.len().div_ceil(BANNED))
            .max(1);
        let parts = (0..n)
            .map(|i| {
                let r = Rotation {
                    envelopes: all.envelopes.chunks(ENVELOPES).nth(i).unwrap_or_default().to_vec(),
                    banned: all.banned.chunks(BANNED).nth(i).unwrap_or_default().to_vec(),
                    part: i as u16,
                    parts: n as u16,
                    ..all.clone()
                };
                (r.part, (SignedRotation::sign(&r, ident), r))
            })
            .collect();
        RotationParts {
            version: all.version,
            issuer: all.issuer,
            parts,
        }
    }

    /// Is `r` a part of this one?
    fn of(&self, r: &Rotation) -> bool {
        (self.version, self.issuer) == (r.version, r.issuer)
    }

    fn has(&self, part: u16) -> bool {
        self.parts.contains_key(&part)
    }

    /// Keeps a part; false: it was here.
    fn add(&mut self, signed: SignedRotation, r: Rotation) -> bool {
        if self.has(r.part) {
            return false;
        }
        self.parts.insert(r.part, (signed, r));
        true
    }

    /// Was the new key sealed for `id`?
    fn seals_for(&self, id: &NodeId) -> bool {
        self.parts
            .values()
            .any(|(_, r)| r.envelopes.iter().any(|e| e.to == *id))
    }

    fn frames(&self) -> Vec<Vec<u8>> {
        self.parts
            .values()
            .map(|(s, _)| frame(T_ROTATE, &serde_json::to_vec(s).unwrap()))
            .collect()
    }
}

/// `meshvpn ssh allow everyone ...`
pub fn is_everyone(who: &str) -> bool {
    matches!(who.trim(), "*" | "everyone" | "all" | "everybody")
}

/// Public keys (`~/.ssh/id_*.pub`) of this machine's login accounts.
fn local_ssh_keys() -> Vec<crate::proto::SshKey> {
    let mut out = vec![];
    for (user, home) in crate::sys::login_users() {
        let (user, home) = (user.as_str(), home.to_string_lossy());
        if !crate::proto::valid_user(user) {
            continue;
        }
        for name in ["id_ed25519", "id_ecdsa", "id_rsa", "id_ed25519_sk", "id_ecdsa_sk"] {
            let private = format!("{home}/.ssh/{name}");
            let Some(text) = read_key_file(&format!("{private}.pub")).or_else(|| derive_public_key(&private)) else {
                continue;
            };
            let key: Vec<&str> = text.split_whitespace().take(2).collect();
            let key = key.join(" ");
            if crate::proto::valid_ssh_key(&key) && out.len() < 64 {
                out.push(crate::proto::SshKey {
                    user: user.to_string(),
                    key,
                });
            }
        }
    }
    out
}

/// A small regular file of a user's, or None: the user decides what is there (a pipe or a
/// device would hold this process up, or fill its memory).
fn open_key_file(path: &str) -> Option<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK | libc::O_NOCTTY);
    let f = o.open(path).ok()?;
    f.metadata().is_ok_and(|m| m.is_file() && m.len() <= 16384).then_some(f)
}

fn read_key_file(path: &str) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    open_key_file(path)?.take(16384).read_to_string(&mut text).ok()?;
    Some(text)
}

/// Public key of a private key file that has no `.pub` next to it (common on servers).
/// Keys with a passphrase are skipped: nothing may prompt here. Cached per file version.
fn derive_public_key(private: &str) -> Option<String> {
    use std::io::Read;
    type Cache = HashMap<String, (SystemTime, Option<String>)>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let modified = open_key_file(private)?.metadata().ok()?.modified().ok()?;
    let mut cache = CACHE.lock().unwrap();
    let cache = cache.get_or_insert_default();
    if let Some((m, key)) = cache.get(private)
        && *m == modified
    {
        return key.clone();
    }
    let key = std::process::Command::new("ssh-keygen")
        .args(["-y", "-P", "", "-f", private])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
        .and_then(|mut c| {
            // (its output is far smaller than the pipe holds)
            for _ in 0..150 {
                match c.try_wait() {
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Ok(Some(s)) if s.success() => {
                        let mut text = String::new();
                        c.stdout.take()?.take(16384).read_to_string(&mut text).ok()?;
                        return Some(text.trim().to_string());
                    }
                    _ => return None,
                }
            }
            let _ = c.kill();
            let _ = c.wait();
            None
        });
    cache.insert(private.to_string(), (modified, key.clone()));
    key
}

/// The address of the interface used for the default route (no packets are sent).
fn primary_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    exit::mark(&s); // not the exit node's route
    s.connect("1.1.1.1:80").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified() && !is_overlay(ip)).then_some(ip)
}

/// An endpoint from another node's record that may be dialed: host names, and addresses that
/// aren't loopback, link-local or unspecified (names that look like addresses must be proper
/// ones: the resolver would take `127.1` for loopback).
fn dialable(endpoint: &str) -> bool {
    let host = endpoint.rsplit_once(':').map_or(endpoint, |(h, _)| h);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(ip) => address_dialable(ip),
        Err(_) => {
            !host.eq_ignore_ascii_case("localhost")
                && !host.ends_with(".localhost")
                && host.contains(|c: char| c.is_ascii_alphabetic())
                && !host.starts_with("0x")
        }
    }
}

/// An address another node may make us connect or send to.
pub(crate) fn address_dialable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast())
        }
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) => address_dialable(IpAddr::V4(v4)),
            None => {
                !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || (ip.segments()[0] & 0xffc0) == 0xfe80)
            }
        },
    }
}

/// Connections in their handshake at most, per address (`per_source`), per network around it
/// (`per_network`).
const HANDSHAKES: usize = 1024;
const HANDSHAKES_PER_ADDRESS: u32 = 16;
const HANDSHAKES_PER_NETWORK: u32 = 32;

/// The network a connection counts against too: the IPv4 /24, the IPv6 /48 (a key distinct
/// from every `per_source` key: the last bits are set).
fn per_network(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0xffff))
        }
        IpAddr::V6(v6) => per_network(IpAddr::V4(v6.to_ipv4_mapped().unwrap())),
        IpAddr::V4(v4) => {
            let o = v4.octets();
            // As an IPv6 key, so it never equals an IPv4 address of `per_source`.
            IpAddr::V6(Ipv6Addr::new(
                0,
                0,
                0,
                0,
                0,
                0xfffe,
                u16::from_be_bytes([o[0], o[1]]),
                u16::from(o[2]) << 8,
            ))
        }
    }
}

/// Whom a connection counts against before its handshake: its IPv4 address, or its IPv6 /64 (one
/// machine there has a whole /64).
fn per_source(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        other => other,
    }
}

#[cfg(test)]
impl Drop for Node {
    fn drop(&mut self) {
        // (`test_net`'s own directories)
        if self.dir.to_string_lossy().contains("/meshvpn-node-") {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }
}

/// Nodes of one network that know each other, without links or a network interface.
#[cfg(test)]
pub(crate) fn test_net(names: &[&str]) -> Vec<Arc<Node>> {
    let nodes: Vec<Arc<Node>> = names
        .iter()
        .map(|name| {
            let dir = std::env::temp_dir().join(format!("meshvpn-node-{:x}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut cfg = Config::new(name.to_string(), "t".into(), [1; 32]);
            (cfg.publish_ssh_keys, cfg.manage_hosts) = (false, false);
            cfg.save(&dir).unwrap();
            let ident = Identity::from_config(&cfg).unwrap();
            let my_ip = overlay_ip_at(&ident.id, 0);
            let node = Node {
                net: cfg.network_id(),
                my_ip,
                my_ip6: None,
                io: PacketIo::App(Arc::new(|_: &[u8]| {})),
                state: Mutex::new(State::default()),
                next_link_id: AtomicU64::new(1),
                want_now: Notify::new(),
                update_wake: Notify::new(),
                started: Instant::now(),
                nonces: replay::Sender::new(&ident.id.0, None),
                socks: None,
                shares: crate::share::Store::load(&dir),
                #[cfg(target_os = "linux")]
                volumes: crate::volume::Volumes::new(&dir),
                udp6: None,
                ext_notify: Notify::new(),
                udp: None,
                ssh_cfg: crate::sshserver::config(&ident),
                ssh_listening: false.into(),
                dht: Mutex::new(None),
                leaving: false.into(),
                saved_hash: Mutex::new(None),
                ident,
                dir,
                cfg,
            };
            {
                let mut st = node.state.lock().unwrap();
                st.keys = node.cfg.all_keys().unwrap();
                st.my_name = name.to_string();
                node.resign(&mut st);
            }
            Arc::new(node)
        })
        .collect();
    let signed: Vec<SignedInfo> = nodes
        .iter()
        .map(|n| n.state.lock().unwrap().my_signed.clone().unwrap())
        .collect();
    for n in &nodes {
        let mut st = n.state.lock().unwrap();
        for s in &signed {
            n.ingest(&mut st, s.clone(), false);
        }
    }
    nodes
}

#[cfg(test)]
mod tests {
    #[test]
    fn records_rate_limited_per_node() {
        let id = crate::keys::Key32([7; 32]);
        let mut map = HashMap::new();
        assert_eq!(tokens(&map, &id), RECORD_BURST);
        // A burst is taken, then the bucket is empty...
        for _ in 0..RECORD_BURST as usize {
            let t = tokens(&map, &id);
            assert!(t >= 1.0);
            map.insert(id, (t - 1.0, Instant::now()));
        }
        assert!(tokens(&map, &id) < 1.0);
        // ...and refills at RECORD_RATE per second, up to the burst.
        map.insert(id, (0.0, Instant::now() - Duration::from_secs(2)));
        assert!((tokens(&map, &id) - 2.0 * RECORD_RATE).abs() < 0.1);
        map.insert(id, (0.0, Instant::now() - Duration::from_secs(3600)));
        assert_eq!(tokens(&map, &id), RECORD_BURST);
    }

    use super::*;

    #[test]
    fn a_node_that_is_online_keeps_its_name() {
        let id = |n: u8| crate::keys::Key32([n; 32]);
        let (old, new, laptop) = (id(1), id(2), id(3));
        let w = |id, client, present, online, rank: u8| NameWanted {
            id,
            client,
            present,
            online,
            rank,
        };
        let node = |id, online, rank| w(id, false, online, online, rank);
        // Nobody has the name yet: the best of those online.
        assert_eq!(name_holder(None, &[node(old, true, 1), node(new, true, 0)]), Some(new));
        assert_eq!(name_holder(None, &[node(old, false, 0), node(new, true, 1)]), Some(new));
        // Nobody online: nobody gets it (the order of `name_rank` decides what is shown).
        assert_eq!(name_holder(None, &[node(old, false, 0), node(new, false, 1)]), None);
        // The one that has it keeps it against a better rank (a newer record, an earlier
        // admission) while it is online...
        assert_eq!(
            name_holder(Some(old), &[node(old, true, 1), node(new, true, 0)]),
            Some(old)
        );
        // ...and for as long as nobody else of that name is online...
        assert_eq!(
            name_holder(Some(old), &[node(old, false, 1), node(new, false, 0)]),
            Some(old)
        );
        // ...and while it is not yet offline for long (this node just started).
        assert_eq!(
            name_holder(Some(old), &[w(old, false, true, false, 1), node(new, true, 0)]),
            Some(old)
        );
        // Offline: the machine set up again gets the name, and keeps it should the old one
        // come back.
        assert_eq!(
            name_holder(Some(old), &[node(old, false, 0), node(new, true, 1)]),
            Some(new)
        );
        assert_eq!(
            name_holder(Some(new), &[node(old, true, 0), node(new, true, 1)]),
            Some(new)
        );
        // It no longer publishes the name: the name is free.
        assert_eq!(name_holder(Some(old), &[node(new, true, 0)]), Some(new));
        assert_eq!(name_holder::<u8>(Some(old), &[]), None);
        // A client never has a name a node publishes, online or not - not even one it had.
        let client = |online| w(laptop, true, online, online, 0);
        assert_eq!(name_holder(None, &[client(true), node(old, false, 1)]), None);
        assert_eq!(name_holder(Some(laptop), &[client(true), node(old, false, 1)]), None);
        assert_eq!(
            name_holder(Some(laptop), &[client(true), node(old, true, 1)]),
            Some(old)
        );
        assert_eq!(name_holder(Some(old), &[client(true), node(old, false, 1)]), Some(old));
        // Among clients as among nodes.
        assert_eq!(name_holder(None, &[client(true)]), Some(laptop));
        assert_eq!(
            name_holder(Some(laptop), &[client(true), w(new, true, true, true, 0)]),
            Some(laptop)
        );
    }

    #[test]
    fn blocks_of_several_networks() {
        let lab = "# >>> lab\nHost *.lab.mesh\n# <<< meshvpn network lab\n";
        let first = "# >>> first\nHost *.mesh\n# <<< meshvpn\n";
        let old = format!("{lab}{first}");
        let new = replace_block(
            &old,
            "# >>> first",
            "# <<< meshvpn",
            "# >>> first\nnew\n# <<< meshvpn\n",
        );
        assert_eq!(new, format!("{lab}# >>> first\nnew\n# <<< meshvpn\n"));
        assert_eq!(replace_block(&old, "# >>> first", "# <<< meshvpn", ""), lab);
    }

    #[test]
    fn contested_addresses_belong_to_nobody() {
        use crate::keys::overlay_ip;
        // Grind ids until two share an address (22 bits: a few thousand tries).
        let mut seen: HashMap<Ipv4Addr, NodeId> = HashMap::new();
        let (a, b) = loop {
            let id = crate::keys::Key32(crate::keys::random32());
            if let Some(other) = seen.insert(overlay_ip(&id), id) {
                break (other, id);
            }
        };
        let c = crate::keys::Key32(crate::keys::random32());
        let mine = crate::keys::Key32(crate::keys::random32());
        let t = Instant::now();
        let claim = |id: &NodeId| (*id, overlay_ip(id), t);
        let mut burned = HashSet::new();
        let (map, conflicts) = assign_ips(
            [claim(&a), claim(&b), claim(&c)].into_iter(),
            overlay_ip(&mine),
            t,
            &mut burned,
        );
        assert_eq!(map.get(&overlay_ip(&c)), Some(&c));
        assert!(!map.contains_key(&overlay_ip(&a)));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].0, overlay_ip(&a));
        // b moves on; a, left alone with the address, still doesn't get it (it is burned).
        let (map, _) = assign_ips(
            [claim(&a), (b, overlay_ip_at(&b, 1), t), claim(&c)].into_iter(),
            overlay_ip(&mine),
            t,
            &mut burned,
        );
        assert!(!map.contains_key(&overlay_ip(&a)));
        assert_eq!(map.get(&overlay_ip_at(&b, 1)), Some(&b));
        // Someone claiming our own address gets nothing either.
        let (map, conflicts) = assign_ips([claim(&c)].into_iter(), overlay_ip(&c), t, &mut HashSet::new());
        assert!(map.is_empty() && conflicts.len() == 1);
        // ... unless it turned up much later: then ours stays ours, nothing is burned.
        let later = t + SENIOR_BY;
        let mut burned = HashSet::new();
        let (map, conflicts) = assign_ips(
            [(c, overlay_ip(&mine), later)].into_iter(),
            overlay_ip(&mine),
            t,
            &mut burned,
        );
        assert!(map.is_empty() && conflicts.is_empty() && burned.is_empty());
        // A node known long before the one that claims its address keeps it.
        let (map, conflicts) = assign_ips(
            [(a, overlay_ip(&a), t), (b, overlay_ip(&a), later)].into_iter(),
            overlay_ip(&mine),
            t,
            &mut burned,
        );
        assert_eq!(map.get(&overlay_ip(&a)), Some(&a));
        assert!(conflicts.is_empty() && burned.is_empty());
    }

    #[test]
    fn derives_public_keys_but_never_prompts() {
        let dir = std::env::temp_dir().join(format!("meshvpn-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let keygen = |name: &str, pass: &str| {
            let path = dir.join(name);
            let ok = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", pass, "-f"])
                .arg(&path)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            std::fs::remove_file(path.with_extension("pub")).unwrap();
            path.to_string_lossy().into_owned()
        };
        let plain = keygen("plain", "");
        let key = derive_public_key(&plain).expect("public key");
        assert!(crate::proto::valid_ssh_key(
            &key.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
        ));
        let locked = keygen("locked", "secret");
        assert_eq!(derive_public_key(&locked), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_ban_reaches_every_member_of_a_big_network() {
        let nodes = test_net(&["hub", "a", "b"]);
        let (hub, a, b) = (&nodes[0], &nodes[1], &nodes[2]);
        {
            // As many members as one message held no envelopes for.
            let mut st = hub.state.lock().unwrap();
            for n in 0..700u32 {
                let cfg = Config::new(format!("m{n}"), "t".into(), [1; 32]);
                let ident = Identity::from_config(&cfg).unwrap();
                let mut info = st.my_signed.as_ref().unwrap().verify(&hub.net).unwrap();
                (info.id, info.noise_pub, info.name) = (ident.id, ident.noise_pub, format!("m{n}"));
                assert!(hub.ingest(&mut st, SignedInfo::sign(&info, &ident), false));
            }
            for n in 0..150u8 {
                st.banned.insert(crate::keys::Key32([n; 32]), "x".repeat(63));
            }
        }
        hub.ban("b").unwrap();
        let frames = hub.state.lock().unwrap().rotation.as_ref().unwrap().frames();
        assert!(frames.len() >= 4);
        assert!(frames.iter().all(|f| f.len() <= crate::link::MAX_PLAINTEXT));
        let key = hub.state.lock().unwrap().keys[&1];
        for order in [false, true] {
            let mut frames = frames.clone();
            if order {
                frames.reverse();
            }
            for node in [a, b] {
                let mut st = node.state.lock().unwrap();
                (st.key_version, st.rotation, st.rotation_pending) = (0, None, None);
                st.keys.remove(&1);
                for f in &frames {
                    let s: SignedRotation = serde_json::from_slice(&f[1..]).unwrap();
                    // Passed on once, whichever part it is.
                    assert!(node.apply_rotation(&mut st, s.clone()));
                    assert!(!node.apply_rotation(&mut st, s));
                }
            }
            let st = a.state.lock().unwrap();
            assert_eq!(st.keys.get(&1), Some(&key));
            assert_eq!(st.rotation.as_ref().unwrap().frames().len(), frames.len());
            assert!(st.banned.contains_key(&b.ident.id) && st.banned.len() == 151);
            assert!(!b.state.lock().unwrap().keys.contains_key(&1));
        }
    }

    #[tokio::test]
    async fn a_used_invite_dated_back_takes_no_place() {
        let nodes = test_net(&["hub", "a", "b", "c"]);
        let (hub, a, b, c) = (&nodes[0], &nodes[1], &nodes[2], &nodes[3]);
        {
            // Only hub and a are members; b and c have the same single-use invite.
            let mut st = hub.state.lock().unwrap();
            hub.publish_roster(&mut st, vec![hub.ident.id], vec![hub.ident.id, a.ident.id])
                .unwrap();
        }
        let (ticket, _) = hub.issue_ticket(1, 3_600_000, None, None).unwrap();
        let ticket = ticket.unwrap();
        let claim = |n: &Node, at| ClaimMsg {
            claim: SignedDoc::sign(&n.make_claim_at(ticket.clone(), None, at), &n.ident),
            witness: None,
        };
        let now = now_ms();
        let mut st = hub.state.lock().unwrap();
        hub.accept_claim(&mut st, claim(b, now)).unwrap().unwrap();
        // c has a copy and says it was first.
        assert!(hub.accept_claim(&mut st, claim(c, now - 60_000)).is_err());
        assert!(Node::admitted(&st, &b.ident.id) && !Node::admitted(&st, &c.ident.id));
        // Nor with a word that isn't the member's.
        let mut m = claim(c, now - 50_000);
        m.witness = Some((a.ident.id, crate::keys::b64(&[0; 64])));
        assert!(hub.accept_claim(&mut st, m).is_err());
        // Taken by another member while the two were apart: the earlier one, as everywhere.
        let mut m = claim(c, now - 40_000);
        m.witness = Some((
            a.ident.id,
            crate::keys::b64(&a.ident.sign(&admin::witness_bytes(&m.claim))),
        ));
        assert!(hub.accept_claim(&mut st, m).unwrap().is_some());
        assert!(!Node::admitted(&st, &b.ident.id) && Node::admitted(&st, &c.ident.id));
    }

    #[tokio::test]
    async fn a_client_whose_time_is_up_does_not_get_in() {
        let nodes = test_net(&["hub", "b"]);
        let (hub, b) = (&nodes[0], &nodes[1]);
        let mut st = hub.state.lock().unwrap();
        hub.publish_roster(&mut st, vec![hub.ident.id], vec![hub.ident.id])
            .unwrap();
        drop(st);
        for (until, ok) in [(now_ms() - 1000, false), (now_ms() + 3_600_000, true)] {
            let grant = crate::proto::ClientGrant {
                until,
                user: "guest".into(),
            };
            let (ticket, _) = hub.issue_ticket(1, 3_600_000, Some(grant), None).unwrap();
            let m = ClaimMsg {
                claim: SignedDoc::sign(&b.make_claim_at(ticket.unwrap(), None, now_ms()), &b.ident),
                witness: None,
            };
            let mut st = hub.state.lock().unwrap();
            assert_eq!(hub.accept_claim(&mut st, m).is_ok(), ok);
            assert_eq!(Node::admitted(&st, &b.ident.id), ok);
        }
    }

    #[test]
    fn a_lan_device_stays_with_the_gateway_that_had_it() {
        let nodes = test_net(&["hub", "a", "b"]);
        let (hub, a, b) = (&nodes[0], &nodes[1], &nodes[2]);
        let dev = |name: &str, ip: &str| LanDevice {
            name: name.into(),
            ip: ip.parse().unwrap(),
            lan: "192.168.1.20".parse().unwrap(),
        };
        let publish = |n: &Node, devices: Vec<LanDevice>| {
            let mut st = hub.state.lock().unwrap();
            st.records.get_mut(&n.ident.id).unwrap().info.lan_devices = devices;
            hub.lan_rebuild(&mut st);
            (st.lan_map.clone(), hub.lan_names(&st))
        };
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        for (first, second) in [(a, b), (b, a)] {
            publish(first, vec![dev("nas", "100.70.0.1")]);
            // The other one names it too, at another address, and a second device at its address.
            let (map, names) = publish(second, vec![dev("nas", "100.70.0.2"), dev("cam", "100.70.0.1")]);
            assert_eq!(map[&ip("100.70.0.1")], (first.ident.id, "nas".into()));
            assert_eq!(names, vec![("nas".to_string(), ip("100.70.0.1"))]);
            // Given up: the other's.
            let (map, names) = publish(first, vec![]);
            assert_eq!(map[&ip("100.70.0.1")].0, second.ident.id);
            assert!(names.contains(&("nas".to_string(), ip("100.70.0.2"))));
            publish(second, vec![]);
        }
        // A node's address is no device's.
        let (map, names) = publish(
            a,
            vec![LanDevice {
                ip: b.my_ip,
                ..dev("fake", "100.70.0.1")
            }],
        );
        assert!(map.is_empty() && names.is_empty());
    }

    #[tokio::test]
    async fn reservations_are_announced_at_once_but_not_without_end() {
        let node = &test_net(&["a"])[0];
        let mut st = node.state.lock().unwrap();
        for i in 0..50 {
            let seq = st.my_seq;
            node.leases_changed(&mut st);
            assert_eq!(st.my_seq > seq, i < LEASE_BURST, "{i}");
        }
        assert!(st.announce_pending, "the last ones follow");
    }

    #[test]
    fn mesh_addresses_in_every_form() {
        for (ip, yes) in [
            ("100.70.0.1", true),
            ("::ffff:100.70.0.1", true),
            ("::ffff:192.168.1.1", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(is_overlay(ip.parse().unwrap()), yes, "{ip}");
        }
        let node = &test_net(&["a"])[0];
        let mut o = [1u8; 16];
        o[..8].copy_from_slice(&crate::keys::overlay_prefix6(&node.net));
        assert!(node.in_mesh(IpAddr::from(o)));
        o[0] ^= 1;
        assert!(!node.in_mesh(IpAddr::from(o)));
    }

    #[test]
    fn documents_are_limited_in_all() {
        let hub = &test_net(&["hub"])[0];
        let mut st = hub.state.lock().unwrap();
        hub.publish_roster(&mut st, vec![hub.ident.id], vec![hub.ident.id])
            .unwrap();
        drop(st);
        let mut n = 0;
        while hub.ext_publish(&format!("k{n}"), "x".repeat(400_000)).is_ok() {
            n += 1;
            assert!(n < 100);
        }
        assert!(n > 8, "{n}");
        // Known ones are still replaced.
        hub.ext_publish("k0", "new".into()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_users_key_files_hold_nothing_up() {
        let dir = std::env::temp_dir().join(format!("meshvpn-keys-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let fifo = std::ffi::CString::new(p("fifo")).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink("/dev/zero", p("zero")).unwrap();
        std::fs::write(p("big"), vec![b'a'; 20_000]).unwrap();
        std::fs::write(p("ok"), "ssh-ed25519 AAAA me").unwrap();
        for bad in ["fifo", "zero", "big", "none"] {
            assert_eq!(read_key_file(&p(bad)), None, "{bad}");
            assert_eq!(derive_public_key(&p(bad)), None, "{bad}");
        }
        assert_eq!(read_key_file(&p("ok")).as_deref(), Some("ssh-ed25519 AAAA me"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
