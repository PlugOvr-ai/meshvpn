//! Peer-to-peer distribution of datasets and checkpoints.
//!
//! `meshvpn share PATH` hashes a file or directory in 4 MB chunks (BLAKE3) and publishes a
//! manifest; its id is the hash of the manifest, so the id proves the content. `meshvpn fetch
//! ID DIR` pulls the chunks in parallel from every node that has the object - over a shared LAN
//! where possible, the mesh otherwise - verifies each one, and then serves them as well, so
//! every finished node speeds up the next ones.
//!
//! The chunk server listens on TCP 7871. Every connection must prove it knows the network key
//! (challenge/response); chunks are verified by their hash on arrival. Over the mesh the data
//! is encrypted; over a LAN path it is authenticated but not encrypted (like NCCL traffic).

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

/// Opening a symlink fails instead of following it.
#[cfg(unix)]
const NOFOLLOW: i32 = libc::O_NOFOLLOW;
/// Windows: opens a symlink or junction itself, not its target (FILE_FLAG_OPEN_REPARSE_POINT).
#[cfg(windows)]
const NOFOLLOW: u32 = 0x0020_0000;

/// Reads and writes at an offset, as `std::os::unix::fs::FileExt` does.
#[cfg(windows)]
trait FileExt {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()>;
    fn write_all_at(&self, buf: &[u8], off: u64) -> std::io::Result<()>;
}

#[cfg(windows)]
impl FileExt for std::fs::File {
    fn read_exact_at(&self, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt as _;
        while !buf.is_empty() {
            match self.seek_read(buf, off)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => {
                    buf = &mut buf[n..];
                    off += n as u64;
                }
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt as _;
        while !buf.is_empty() {
            let n = self.seek_write(buf, off)?;
            buf = &buf[n..];
            off += n as u64;
        }
        Ok(())
    }
}

/// Permission bits for the manifest (Windows has none: read-only or not).
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777
    }
    #[cfg(windows)]
    {
        if meta.permissions().readonly() { 0o444 } else { 0o644 }
    }
}
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::node::Node;
use crate::proto::ObjectAd;

pub const PORT: u16 = 7871;
const CHUNK: u64 = 4 * 1024 * 1024;
/// Requests a fetch has going at once (each a chunk, or a batch of small files).
const WORKERS: usize = 16;
/// Small files go many to a request (`Req::Files`): one round trip and one disk turn for a
/// folder of source files instead of one each. At most this many, and this many bytes.
const BATCH_FILES: usize = 256;
const BATCH_BYTES: u64 = CHUNK;
/// A file this small goes into batches.
const SMALL_FILE: u64 = 1 << 20;
/// Chunk reads (or batches) a server has going at once, each up to a chunk in memory.
static SERVE_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
const MISSING: u64 = u64::MAX;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileEntry {
    /// Relative path, `/`-separated.
    pub path: String,
    pub size: u64,
    pub mode: u32,
    /// BLAKE3 of each chunk (hex).
    pub chunks: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Manifest {
    pub name: String,
    pub chunk_size: u64,
    pub total: u64,
    pub files: Vec<FileEntry>,
}

impl Manifest {
    pub fn id(json: &[u8]) -> String {
        blake3::hash(json).to_hex()[..32].to_string()
    }

    /// Paths from other nodes must stay inside the destination.
    fn validate(&self) -> Result<()> {
        if !(64 * 1024..=64 * 1024 * 1024).contains(&self.chunk_size) || self.files.len() > 1_000_000 {
            bail!("unreasonable manifest");
        }
        // The name goes into this node's record once the object is here: one that records
        // may not carry would make the other nodes refuse the whole record.
        if !crate::proto::clean_text(&self.name) {
            bail!("invalid name in manifest");
        }
        for f in &self.files {
            let p = Path::new(&f.path);
            if f.path.is_empty()
                || p.is_absolute()
                || p.components().any(|c| !matches!(c, Component::Normal(_)))
                || f.chunks.len() as u64 != f.size.div_ceil(self.chunk_size).max(1)
            {
                bail!("invalid path or size in manifest: {:?}", f.path);
            }
        }
        Ok(())
    }
}

/// A shared object: its manifest and where its files are.
#[derive(Serialize, Deserialize, Clone)]
pub struct Stored {
    pub id: String,
    pub manifest: Manifest,
    pub root: PathBuf,
}

impl Stored {
    fn file(&self, idx: usize) -> PathBuf {
        self.root.join(&self.manifest.files[idx].path)
    }

    /// Files still there with the right sizes (a changed file would serve bad chunks).
    fn intact(&self) -> bool {
        self.manifest
            .files
            .iter()
            .enumerate()
            .all(|(i, f)| std::fs::metadata(self.file(i)).is_ok_and(|m| m.len() == f.size))
    }

    fn ad(&self) -> ObjectAd {
        ObjectAd {
            id: self.id.clone(),
            name: self.manifest.name.clone(),
            size: self.manifest.total,
        }
    }
}

/// Shared objects of this node, kept in `<dir>/objects/<id>.json`.
pub struct Store {
    dir: PathBuf,
    objects: Mutex<HashMap<String, Arc<Stored>>>,
    /// Fetches running on this node, by destination (`meshvpn fetch` shows their progress).
    fetching: Mutex<HashMap<PathBuf, Arc<Progress>>>,
}

/// How far a running fetch is.
pub struct Progress {
    id: String,
    dest: PathBuf,
    name: Mutex<String>,
    started: Instant,
    /// Still creating files and checking what is there already.
    preparing: std::sync::atomic::AtomicBool,
    files: AtomicU64,
    /// Bytes to fetch, fetched, and found there already.
    total: AtomicU64,
    done: AtomicU64,
    reused: AtomicU64,
}

impl Progress {
    fn json(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        serde_json::json!({
            "id": self.id,
            "dest": self.dest,
            "name": *self.name.lock().unwrap(),
            "preparing": self.preparing.load(Relaxed),
            "files": self.files.load(Relaxed),
            "total": self.total.load(Relaxed),
            "done": self.done.load(Relaxed),
            "reused": self.reused.load(Relaxed),
            "seconds": self.started.elapsed().as_secs_f64(),
        })
    }
}

/// Takes a fetch off the list when it ends, however it ends.
struct Running<'a>(&'a Store, PathBuf);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetching.lock().unwrap().remove(&self.1);
    }
}

impl Store {
    pub fn load(dir: &Path) -> Self {
        let dir = dir.join("objects");
        let mut objects = HashMap::new();
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(s) = std::fs::read(e.path())
                .map_err(anyhow::Error::from)
                .and_then(|b| serde_json::from_slice::<Stored>(&b).map_err(anyhow::Error::from))
            else {
                continue;
            };
            if s.intact() {
                objects.insert(s.id.clone(), Arc::new(s));
            } else {
                warn!(
                    "shared object {} ({}) changed or is gone - no longer shared",
                    s.id, s.manifest.name
                );
            }
        }
        Store {
            dir,
            objects: Mutex::new(objects),
            fetching: Mutex::new(HashMap::new()),
        }
    }

    pub fn ads(&self) -> Vec<ObjectAd> {
        // An object stored by an older version may have a name records can't carry: it stays
        // out of the record (the others would refuse the record with it).
        let mut v: Vec<ObjectAd> = self
            .objects
            .lock()
            .unwrap()
            .values()
            .map(|s| s.ad())
            .filter(|a| crate::proto::clean_text(&a.name))
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v.truncate(128); // keeps the node's record small enough for one link message
        v
    }

    /// The fetches running here, for `meshvpn fetch`'s progress (`id`: only that object's).
    pub fn progress(&self, id: Option<&str>) -> serde_json::Value {
        let v: Vec<serde_json::Value> = self
            .fetching
            .lock()
            .unwrap()
            .values()
            .filter(|p| id.is_none_or(|i| p.id == i))
            .map(|p| p.json())
            .collect();
        serde_json::Value::Array(v)
    }

    /// (Shared, not copied: a dataset's file list can be large, and every chunk served asks.)
    fn get(&self, id: &str) -> Option<Arc<Stored>> {
        self.objects.lock().unwrap().get(id).cloned()
    }

    fn add(&self, s: Stored) -> Result<()> {
        crate::config::create_dir(&self.dir)?;
        crate::config::write_private(&self.dir.join(format!("{}.json", s.id)), &serde_json::to_vec(&s)?)?;
        self.objects.lock().unwrap().insert(s.id.clone(), Arc::new(s));
        Ok(())
    }

    pub fn remove(&self, id: &str) -> bool {
        let _ = std::fs::remove_file(self.dir.join(format!("{id}.json")));
        self.objects.lock().unwrap().remove(id).is_some()
    }
}

// ---------------------------------------------------------------------------------------------
// Sharing

/// `f(0..n)` on all cores (at most 32 threads), results in order.
pub(crate) fn parallel<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism()
        .map_or(4, |t| t.get())
        .clamp(1, 32)
        .min(n.max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    *out[i].lock().unwrap() = Some(f(i));
                }
            });
        }
    });
    out.into_iter().map(|m| m.into_inner().unwrap().unwrap()).collect()
}

/// BLAKE3 of chunk `index` of a file of `size` bytes (hex).
fn hash_chunk(path: &Path, size: u64, index: u64) -> Result<String> {
    let f = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let off = index * CHUNK;
    let mut buf = vec![0u8; size.saturating_sub(off).min(CHUNK) as usize];
    f.read_exact_at(&mut buf, off)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(blake3::hash(&buf).to_hex().to_string())
}

/// Builds the manifest of a file or directory (blocking).
pub fn build(path: &Path, name: Option<String>) -> Result<Stored> {
    let path = path.canonicalize().with_context(|| format!("{}", path.display()))?;
    let root = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    // The files first, then their chunks hashed on all cores (a dataset is many small files
    // or a few large ones: chunks, not files, are what gets spread).
    let mut found = vec![];
    let mut stack = vec![path.clone()];
    while let Some(p) = stack.pop() {
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.is_dir() {
            for e in std::fs::read_dir(&p)? {
                stack.push(e?.path());
            }
        } else if meta.is_file() {
            found.push((p, meta.len(), file_mode(&meta)));
        }
    }
    let work: Vec<(usize, u64)> = found
        .iter()
        .enumerate()
        .flat_map(|(fi, (_, size, _))| (0..size.div_ceil(CHUNK).max(1)).map(move |ci| (fi, ci)))
        .collect();
    let hashes = parallel(work.len(), |i| {
        let (fi, ci) = work[i];
        hash_chunk(&found[fi].0, found[fi].1, ci)
    });
    let mut files: Vec<FileEntry> = vec![];
    let mut hashes = hashes.into_iter();
    for (p, size, mode) in &found {
        let chunks = hashes
            .by_ref()
            .take(size.div_ceil(CHUNK).max(1) as usize)
            .collect::<Result<Vec<_>>>()?;
        files.push(FileEntry {
            path: p.strip_prefix(&root)?.to_string_lossy().replace('\\', "/"),
            size: *size,
            mode: *mode,
            chunks,
        });
    }
    if files.is_empty() {
        bail!("{}: nothing to share", path.display());
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = Manifest {
        name: name.unwrap_or_else(|| path.file_name().unwrap_or_default().to_string_lossy().into_owned()),
        chunk_size: CHUNK,
        total: files.iter().map(|f| f.size).sum(),
        files,
    };
    if !crate::proto::clean_text(&manifest.name) {
        bail!("the name is too long (128 bytes at most) or has control characters: give one with --name");
    }
    let id = Manifest::id(&serde_json::to_vec(&manifest)?);
    Ok(Stored { id, manifest, root })
}

pub fn share(store: &Store, path: &Path, name: Option<String>) -> Result<Stored> {
    let s = build(path, name)?;
    store.add(s.clone())?;
    info!("sharing {} ({}, {} bytes)", s.id, s.manifest.name, s.manifest.total);
    Ok(s)
}

// ---------------------------------------------------------------------------------------------
// Serving

/// Proves the network key to the server of `nonce`.
fn auth_tag(key: &[u8; 32], nonce: &[u8; 32]) -> [u8; 32] {
    *blake3::keyed_hash(&blake3::derive_key("meshvpn share auth v1", key), nonce).as_bytes()
}

/// The keys of a share connection over a LAN, from both nodes' own keys and both nonces: only
/// the two know them (another member, who has the network key too, doesn't).
struct LanKeys([u8; 32]);

impl LanKeys {
    /// None: no record of `peer` (whose own key goes into them).
    fn new(
        node: &Node,
        peer: &crate::keys::NodeId,
        net_key: &[u8; 32],
        server: &[u8; 32],
        client: &[u8; 32],
    ) -> Option<LanKeys> {
        let mut context = net_key.to_vec();
        context.extend_from_slice(server);
        context.extend_from_slice(client);
        node.share_link_key(peer, &context).map(LanKeys)
    }

    fn of(&self, what: &str) -> [u8; 32] {
        *blake3::keyed_hash(&self.0, what.as_bytes()).as_bytes()
    }

    fn answers(&self) -> Mac {
        Mac {
            key: self.of("answers"),
            n: 0,
        }
    }

    fn requests(&self) -> Mac {
        Mac {
            key: self.of("requests"),
            n: 0,
        }
    }
}

/// Tags on what one side of a connection sends: each over its number on the connection, its
/// length and its bytes, so nothing can be forged, changed, replayed or reordered on the path.
#[derive(Clone)]
pub(crate) struct Mac {
    key: [u8; 32],
    n: u64,
}

impl Mac {
    /// The tag of the next answer: `len` (its length, or `MISSING`) and its bytes.
    pub(crate) fn tag(&mut self, len: u64, data: &[u8]) -> [u8; 16] {
        let mut h = blake3::Hasher::new_keyed(&self.key);
        h.update(&self.n.to_be_bytes()).update(&len.to_be_bytes()).update(data);
        self.n += 1;
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    fn check(&mut self, len: u64, data: &[u8], tag: &[u8; 16]) -> Result<()> {
        let want = self.tag(len, data);
        // (all bytes compared, however early one differs)
        if want.iter().zip(tag).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0 {
            bail!("a message without the other node's tag");
        }
        Ok(())
    }
}

/// The kernel's TLS on a share connection over a LAN: records of AES-GCM (TLS 1.3), keys of
/// both nodes' own keys and both nonces, no handshake of TLS's own. The kernel encrypts what
/// `sendfile` sends too (and a NIC that can, does it).
#[cfg(target_os = "linux")]
mod ktls {
    use std::os::fd::AsRawFd;

    /// struct tls12_crypto_info_aes_gcm_128 (linux/tls.h)
    #[repr(C)]
    struct Info {
        version: u16,
        cipher: u16,
        iv: [u8; 8],
        key: [u8; 16],
        salt: [u8; 4],
        rec_seq: [u8; 8],
    }

    pub(super) const TO_CLIENT: &str = "server to client";
    pub(super) const TO_SERVER: &str = "client to server";

    /// The kernel's TLS on the socket, keys not set yet (bytes pass as they are until then).
    /// False: none here (no `tls` module).
    pub(super) fn attach(s: &tokio::net::TcpStream) -> bool {
        // SAFETY: a valid descriptor and a buffer of the length given.
        unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_ULP,
                b"tls".as_ptr().cast(),
                3,
            ) == 0
        }
    }

    /// Attached, and the receiving side keyed.
    pub(super) fn start(s: &tokio::net::TcpStream, rx: &[u8; 32]) -> std::io::Result<()> {
        if !attach(s) {
            return Err(std::io::Error::last_os_error());
        }
        set(s, false, rx)
    }

    /// One direction's key (`tx`: what we send): records from the next byte on.
    pub(super) fn set(s: &tokio::net::TcpStream, tx: bool, k: &[u8; 32]) -> std::io::Result<()> {
        let info = Info {
            version: 0x0304, // TLS 1.3
            cipher: 51,      // AES-GCM-128
            key: k[..16].try_into().unwrap(),
            salt: k[16..20].try_into().unwrap(),
            iv: k[20..28].try_into().unwrap(),
            rec_seq: [0; 8],
        };
        let dir = if tx { 1 } else { 2 }; // TLS_TX, TLS_RX
        // SAFETY: a valid descriptor and the struct the kernel expects, of its size.
        let r = unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::SOL_TLS,
                dir,
                (&info as *const Info).cast(),
                std::mem::size_of::<Info>() as libc::socklen_t,
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if !tx {
            // Our records have no padding: decrypted straight into the reader's buffer (no
            // copy of its own; kernel 6.0 and later, else as before).
            let yes: libc::c_int = 1;
            // SAFETY: as above, an int.
            unsafe {
                libc::setsockopt(
                    s.as_raw_fd(),
                    libc::SOL_TLS,
                    4, // TLS_RX_EXPECT_NO_PAD
                    (&yes as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
        }
        Ok(())
    }
}

/// Every answer goes out within this long (a client that doesn't read holds nothing longer).
const WRITE_WITHIN: Duration = Duration::from_secs(60);

/// One answer: its length (or `MISSING`), its bytes and, with `mac`, the tag.
async fn answer(w: &mut tokio::net::tcp::OwnedWriteHalf, mac: &mut Option<Mac>, data: Option<&[u8]>) -> Result<()> {
    let len = data.map_or(MISSING, |d| d.len() as u64);
    let data = data.unwrap_or(&[]);
    let tag = mac.as_mut().map(|m| m.tag(len, data));
    let send = async {
        w.write_all(&len.to_be_bytes()).await?;
        w.write_all(data).await?;
        if let Some(t) = tag {
            w.write_all(&t).await?;
        }
        Ok::<_, std::io::Error>(())
    };
    tokio::time::timeout(WRITE_WITHIN, send)
        .await
        .map_err(|_| anyhow!("the client doesn't read"))??;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Req {
    /// The first line of every connection: which node the client is, signed over the server's
    /// id and nonce and the rest of this line (`said`). The network key alone opens nothing - a banned node still has one, and so does
    /// whoever holds an invite that was used long ago.
    ///
    /// `nonce` (the client's) and `mac`: every answer, and every request after the hello,
    /// carries a tag (`Mac`, `LanKeys`). The client asks for it on a LAN path, where nothing
    /// else vouches for them; without it only `Sink` is served there.
    Hello {
        id: crate::keys::NodeId,
        sig: String,
        nonce: String,
        #[serde(default)]
        mac: bool,
        /// The client can encrypt in the kernel (TLS records, `ktls`): the server answers the
        /// hello with "tls" when it can too, and from then on both directions are encrypted
        /// and authenticated, with a key of both nodes' own keys - no tags then.
        #[serde(default)]
        tls: bool,
    },
    Manifest {
        id: String,
    },
    Chunk {
        id: String,
        file: usize,
        index: usize,
    },
    /// Whole files of one chunk each, in one answer (0.34.19).
    Files {
        id: String,
        files: Vec<usize>,
    },
    /// Throughput test: data follows until the sender closes; the answer is how much arrived.
    Sink,
    /// A volume's file list version (`crate::volume`), on the node that keeps it.
    /// `user`: for which user of the asking node (None: the node itself, for its mount).
    VolHead {
        vol: String,
        #[serde(default)]
        user: Option<String>,
    },
    VolManifest {
        vol: String,
        #[serde(default)]
        user: Option<String>,
    },
    /// How a node of the volume stands: its version of the file list, whom it takes it from,
    /// whether it keeps it now (JSON, `crate::volume::State`).
    VolState {
        vol: String,
        #[serde(default)]
        user: Option<String>,
    },
    /// From the node that keeps a volume's file list: there is a new version (fetch it now).
    VolNudge {
        vol: String,
    },
    /// Bytes of a volume's chunk this node keeps (never more than one chunk).
    VolRead {
        vol: String,
        #[serde(default)]
        user: Option<String>,
        id: String,
        chunk: u32,
        off: u64,
        len: u32,
    },
    /// A chunk copied in: `len` bytes follow the line.
    VolPut {
        vol: String,
        #[serde(default)]
        user: Option<String>,
        id: String,
        chunk: u32,
        hash: String,
        len: u32,
    },
    /// Files copied in, removed: `len` bytes of JSON follow the line.
    VolCommit {
        vol: String,
        #[serde(default)]
        user: Option<String>,
        len: u32,
    },
}

/// What the hello's signature covers besides the server's id and nonce.
fn said(nonce: &[u8; 32], mac: bool, tls: bool) -> Vec<u8> {
    let mut m = nonce.to_vec();
    m.extend_from_slice(&[mac as u8, tls as u8]);
    m
}

/// How long each side waits for the other's part of the greeting.
const GREETING: Duration = Duration::from_secs(10);
/// A connection without a request for this long is closed.
const IDLE: Duration = Duration::from_secs(300);

/// One request line. Requests are short: a longer line is not one.
async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>> {
    let mut line = vec![];
    if (&mut *r).take(4096).read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        bail!("request too long or cut off");
    }
    Ok(Some(line))
}

/// The tag that follows a request line or its body, with `mac`.
async fn check_tag<R: tokio::io::AsyncRead + Unpin>(r: &mut R, mac: &mut Option<Mac>, data: &[u8]) -> Result<()> {
    if let Some(m) = mac {
        let mut tag = [0u8; 16];
        tokio::time::timeout(GREETING, r.read_exact(&mut tag)).await??;
        m.check(data.len() as u64, data, &tag)?;
    }
    Ok(())
}

/// The `len` bytes that follow a request line.
#[cfg(target_os = "linux")]
async fn read_body<R: tokio::io::AsyncRead + Unpin>(r: &mut R, mac: &mut Option<Mac>, len: u32) -> Result<Vec<u8>> {
    let mut data = vec![0u8; len as usize];
    tokio::time::timeout(Duration::from_secs(60), r.read_exact(&mut data)).await??;
    check_tag(r, mac, &data).await?;
    Ok(data)
}

fn listen(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let s = tokio::net::TcpSocket::new_v4()?;
    s.set_reuseaddr(true)?;
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    s.set_reuseport(true)?;
    s.bind(addr)?;
    s.listen(128)
}

pub async fn serve(node: Arc<Node>) {
    // Every network of this machine has a server on this port: the first one's on all addresses,
    // a further one's on its own (the more specific address gets its connections).
    let listener = match listen(node.share_listen()) {
        Ok(l) => l,
        Err(e) => {
            warn!("sharing: cannot listen on port {PORT}: {e}");
            return;
        }
    };
    loop {
        // An error is mostly "too many open files", and that passes.
        let Ok((stream, addr)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let node = node.clone();
        let Some(greeting) = Greeting::new(addr.ip()) else {
            continue; // (closed)
        };
        tokio::spawn(async move {
            if let Err(e) = serve_conn(&node, stream, greeting).await {
                debug!("share connection from {addr}: {e:#}");
            }
        });
    }
}

/// A connection that has not said who it is yet: not more than a few from one address, and
/// not more than `GREETINGS` in all (each holds a descriptor).
struct Greeting(std::net::IpAddr);

const GREETINGS: usize = 512;
const GREETINGS_EACH: usize = 64;
static GREETING_NOW: std::sync::LazyLock<Mutex<HashMap<std::net::IpAddr, usize>>> =
    std::sync::LazyLock::new(Mutex::default);

impl Greeting {
    fn new(ip: std::net::IpAddr) -> Option<Greeting> {
        let ip = ip.to_canonical();
        let mut now = GREETING_NOW.lock().unwrap();
        // (loopback: every node behind the userspace stack)
        let each = if ip.is_loopback() { GREETINGS } else { GREETINGS_EACH };
        if now.values().sum::<usize>() >= GREETINGS || now.get(&ip).is_some_and(|n| *n >= each) {
            return None;
        }
        *now.entry(ip).or_default() += 1;
        Some(Greeting(ip))
    }
}

impl Drop for Greeting {
    fn drop(&mut self) {
        let mut now = GREETING_NOW.lock().unwrap();
        if let Some(n) = now.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                now.remove(&self.0);
            }
        }
    }
}

async fn serve_conn(node: &Arc<Node>, mut s: TcpStream, greeting: Greeting) -> Result<()> {
    s.set_nodelay(true).ok();
    let mut nonce = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
    s.write_all(&nonce).await?;
    let mut tag = [0u8; 32];
    tokio::time::timeout(GREETING, s.read_exact(&mut tag)).await??;
    let Some((version, key)) = node
        .network_key_versions()
        .into_iter()
        .find(|(_, k)| auth_tag(k, &nonce) == tag)
    else {
        bail!("not a member of this network");
    };
    // Through the mesh (its address, or the userspace stack from loopback): the tunnel vouches
    // for both sides. Over a LAN, the tags do.
    let tunnel = s
        .peer_addr()
        .is_ok_and(|a| crate::node::is_overlay(a.ip()) || a.ip().is_loopback());
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let hello = tokio::time::timeout(GREETING, read_line(&mut r))
        .await??
        .ok_or_else(|| anyhow!("closed before the hello"))?;
    let mut mac = None;
    let mut requests = None;
    #[allow(unused_mut)]
    let mut tls = false;
    let peer = match serde_json::from_slice::<Req>(&hello)? {
        Req::Hello {
            id,
            sig,
            nonce: theirs,
            mac: tags,
            tls: want_tls,
        } => {
            let theirs = crate::keys::Key32::from_hex(&theirs)?;
            if !node.share_admits(&id, version, &nonce, &said(&theirs.0, tags, want_tls), &sig) {
                bail!("{id} is not admitted to this network (or older than 0.34.39)");
            }
            let lan = if tags {
                let k = LanKeys::new(node, &id, &key, &nonce, &theirs.0)
                    .ok_or_else(|| anyhow!("{id} is not known here yet"))?;
                mac = Some(k.answers());
                Some(k)
            } else {
                None
            };
            // The kernel's TLS (its receiving side before the answer: the client's next bytes
            // are records), else the tags.
            #[cfg(target_os = "linux")]
            if let Some(k) = &lan
                && want_tls
                && !tunnel
                && ktls::start(w.as_ref(), &k.of(ktls::TO_SERVER)).is_ok()
            {
                answer(&mut w, &mut mac, Some(b"tls")).await?;
                ktls::set(w.as_ref(), true, &k.of(ktls::TO_CLIENT))?;
                mac = None;
                tls = true;
            }
            if !tls {
                answer(&mut w, &mut mac, Some(&[])).await?;
                requests = lan.map(|k| k.requests());
            }
            id
        }
        _ => bail!("no hello (a node older than 0.33.1?)"),
    };
    drop(greeting);
    let vouched = tunnel || mac.is_some() || tls;
    #[cfg(target_os = "linux")]
    let who = |user: Option<String>| crate::volume::Who { node: peer, user };
    while let Some(line) = tokio::time::timeout(IDLE, read_line(&mut r)).await?? {
        check_tag(&mut r, &mut requests, &line).await?;
        let req = serde_json::from_slice::<Req>(&line)?;
        // (a measurement gives nothing away; it sends no tags, so whoever sits on the path
        // could go on with its connection)
        if !vouched && !matches!(req, Req::Sink) {
            bail!("requests over a LAN need tags");
        }
        if !node.share_member(&peer, version) {
            bail!("{peer} is no longer admitted to this network");
        }
        // Held until the answer is out: a client that doesn't read holds no more memory than its
        // own few (its limit first: one node doesn't take the places of all).
        let _held = match &req {
            Req::Manifest { .. } | Req::Chunk { .. } | Req::Files { .. } => {
                Some((peer_reads(peer).acquire_owned().await, SERVE_READS.acquire().await))
            }
            _ => None,
        };
        let data: Option<Vec<u8>> = match req {
            Req::Hello { .. } => bail!("a second hello"),
            Req::Sink => {
                let mut buf = vec![0u8; 1 << 20];
                let mut got = 0u64;
                // A measurement takes seconds: what goes on for longer is something else.
                let end = tokio::time::Instant::now() + Duration::from_secs(60);
                loop {
                    match tokio::time::timeout_at(end, r.read(&mut buf)).await?? {
                        0 => break,
                        n => got += n as u64,
                    }
                }
                w.write_all(&got.to_be_bytes()).await?;
                return Ok(());
            }
            Req::Manifest { id } => node.shares.get(&id).map(|s| serde_json::to_vec(&s.manifest).unwrap()),
            #[cfg(target_os = "linux")]
            Req::VolHead { vol, user } => node.volumes.head(&vol, &who(user)),
            #[cfg(target_os = "linux")]
            Req::VolManifest { vol, user } => {
                // From the one copy every node is sent (none of its own per request).
                let bytes = node.volumes.manifest_bytes(&vol, &who(user));
                answer(&mut w, &mut mac, bytes.as_deref().map(Vec::as_slice)).await?;
                continue;
            }
            #[cfg(target_os = "linux")]
            Req::VolState { vol, user } => node.volumes.state(&vol, &who(user)),
            #[cfg(target_os = "linux")]
            Req::VolNudge { vol } => {
                node.volumes.nudged(node, &vol, peer);
                Some(vec![])
            }
            #[cfg(target_os = "linux")]
            Req::VolRead {
                vol,
                user,
                id,
                chunk,
                off,
                len,
            } => {
                // A few at once, and a few per node: slow readers don't hold up the others.
                static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
                let _mine = peer_reads(peer).acquire_owned().await;
                let _permit = READS.acquire().await;
                let (n, who) = (node.clone(), who(user));
                // Answered from the file straight onto the socket (on a thread: the disk may
                // be slow), through a descriptor of its own; nothing else writes meanwhile.
                // SAFETY: dup of a descriptor we own; the result is checked and then owned.
                let sock = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(w.as_ref())) };
                if sock < 0 {
                    bail!("dup: {}", std::io::Error::last_os_error());
                }
                let sock = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(sock) };
                let m = mac.take();
                let (sent, m) = tokio::task::spawn_blocking(move || {
                    n.volumes.send_local(&sock, &vol, &who, &id, chunk, off, len, m)
                })
                .await?;
                mac = m;
                if sent? {
                    continue;
                }
                None
            }
            #[cfg(target_os = "linux")]
            Req::VolPut {
                vol,
                user,
                id,
                chunk,
                hash,
                len,
            } => {
                if len as u64 > 64 << 20 {
                    bail!("chunk too large");
                }
                // Whether it would be taken, before reading it.
                let check = {
                    let (n, who, vol, id) = (node.clone(), who(user.clone()), vol.clone(), id.clone());
                    tokio::task::spawn_blocking(move || n.volumes.put_check(&vol, &who, &id, chunk, len)).await?
                };
                if let Err(e) = check {
                    debug!("volume chunk refused: {e:#}");
                    answer(&mut w, &mut mac, None).await?;
                    return Ok(()); // (its bytes are not read: the connection ends)
                }
                let data = read_body(&mut r, &mut requests, len).await?;
                let (n, who) = (node.clone(), who(user));
                match tokio::task::spawn_blocking(move || n.volumes.put(&vol, &who, &id, chunk, &hash, &data)).await? {
                    Ok(()) => Some(vec![]),
                    Err(e) => {
                        debug!("volume chunk refused: {e:#}");
                        None
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Req::VolCommit { vol, user, len } => {
                if len > 64 << 20 {
                    bail!("commit too large");
                }
                // Refused before it is read (its bytes are not read: the connection ends).
                if let Err(e) = node.volumes.commit_check(&vol, &who(user.clone())) {
                    let a = serde_json::json!({
                        "error": format!("{e:#}"),
                        "retry": e.downcast_ref::<crate::volume::NotLead>().is_some(),
                    });
                    answer(&mut w, &mut mac, Some(a.to_string().as_bytes())).await?;
                    return Ok(());
                }
                let data = read_body(&mut r, &mut requests, len).await?;
                let answer = match serde_json::from_slice(&data) {
                    Ok(c) => match node.volumes.commit(&vol, &who(user), c).await {
                        Ok(v) => serde_json::json!({ "version": v }),
                        Err(e) => serde_json::json!({
                            "error": format!("{e:#}"),
                            // Not the lead (just now): the sender asks again.
                            "retry": e.downcast_ref::<crate::volume::NotLead>().is_some(),
                        }),
                    },
                    Err(e) => serde_json::json!({ "error": e.to_string() }),
                };
                Some(answer.to_string().into_bytes())
            }
            #[cfg(not(target_os = "linux"))]
            Req::VolHead { .. }
            | Req::VolManifest { .. }
            | Req::VolState { .. }
            | Req::VolNudge { .. }
            | Req::VolRead { .. } => None,
            #[cfg(not(target_os = "linux"))]
            Req::VolPut { .. } | Req::VolCommit { .. } => bail!("no volumes here"),
            Req::Chunk { id, file, index } => match node.shares.get(&id) {
                Some(s) => tokio::task::spawn_blocking(move || read_chunk(&s, file, index))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            },
            // Many small files in one answer: each as its length (or `MISSING`) and its bytes.
            Req::Files { id, files } => match node.shares.get(&id) {
                Some(s) => {
                    let sizes: Option<u64> = files
                        .iter()
                        .map(|&f| s.manifest.files.get(f).filter(|e| e.chunks.len() == 1).map(|e| e.size))
                        .sum();
                    if files.len() > BATCH_FILES || sizes.is_none_or(|b| b > BATCH_BYTES) {
                        bail!("batch too large");
                    }
                    tokio::task::spawn_blocking(move || {
                        let mut out = Vec::with_capacity(sizes.unwrap_or(0) as usize + 8 * files.len());
                        for f in files {
                            match read_chunk(&s, f, 0) {
                                Some(d) => {
                                    out.extend_from_slice(&(d.len() as u64).to_be_bytes());
                                    out.extend_from_slice(&d);
                                }
                                None => out.extend_from_slice(&MISSING.to_be_bytes()),
                            }
                        }
                        out
                    })
                    .await
                    .ok()
                }
                None => None,
            },
        };
        answer(&mut w, &mut mac, data.as_deref()).await?;
    }
    Ok(())
}

/// Chunk `index` of shared file `file`, if it is still what was shared.
fn read_chunk(s: &Stored, file: usize, index: usize) -> Option<Vec<u8>> {
    let f = s.manifest.files.get(file)?;
    let want = f.chunks.get(index)?;
    let cs = s.manifest.chunk_size;
    let off = index as u64 * cs;
    let mut buf = vec![0u8; (f.size.saturating_sub(off)).min(cs) as usize];
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let h = o.open(s.file(file)).ok()?;
    // A regular file only (not a device a directory link leads to).
    if !h.metadata().ok()?.is_file() {
        return None;
    }
    h.read_exact_at(&mut buf, off).ok()?;
    // Only what was shared: a file changed (or swapped for a link to another one) since then
    // gives nothing.
    (blake3::hash(&buf).to_hex().as_str() == want).then_some(buf)
}

/// The reads one node may have going here at once.
fn peer_reads(peer: crate::keys::NodeId) -> Arc<tokio::sync::Semaphore> {
    static ALL: std::sync::LazyLock<Mutex<HashMap<crate::keys::NodeId, Arc<tokio::sync::Semaphore>>>> =
        std::sync::LazyLock::new(Mutex::default);
    let mut all = ALL.lock().unwrap();
    if all.len() > 1024 {
        all.retain(|_, s| Arc::strong_count(s) > 1);
    }
    all.entry(peer)
        .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(16)))
        .clone()
}

// ---------------------------------------------------------------------------------------------
// Fetching

/// A node that has the object, and how to reach its chunk server.
#[derive(Clone, Debug)]
pub struct Holder {
    pub id: crate::keys::NodeId,
    pub name: String,
    pub mesh_ip: Ipv4Addr,
    /// Verified LAN address (faster, used when known).
    pub lan_ip: Option<Ipv4Addr>,
}

struct Conn {
    lines: tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    w: tokio::net::tcp::OwnedWriteHalf,
    /// The answers carry tags (a LAN path without the kernel's TLS), and the requests.
    mac: Option<Mac>,
    requests: Option<Mac>,
}

/// A request and the bytes that follow it, with their tags.
async fn send(c: &mut Conn, req: &Req, body: Option<&[u8]>) -> Result<()> {
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    if let Some(m) = &mut c.requests {
        let tag = m.tag(line.len() as u64, &line);
        line.extend_from_slice(&tag);
    }
    if let Some(b) = body {
        line.extend_from_slice(b);
        if let Some(m) = &mut c.requests {
            line.extend_from_slice(&m.tag(b.len() as u64, b));
        }
    }
    c.w.write_all(&line).await?;
    Ok(())
}

async fn dial(node: &Node, h: &Holder) -> Result<TcpStream> {
    Ok(match (h.lan_ip, node.socks_addr()) {
        (Some(ip), _) => TcpStream::connect(SocketAddr::from((ip, PORT))).await?,
        (None, Some(socks)) => crate::link::socks5_connect(&socks, &format!("{}:{PORT}", h.mesh_ip)).await?,
        (None, None) => TcpStream::connect(SocketAddr::from((h.mesh_ip, PORT))).await?,
    })
}

/// The client's side of the greeting: a tag of the network key over the server's nonce, then
/// which node this is, signed for `server` alone. With `tags` (a LAN path) the connection is
/// encrypted in the kernel from then on, or (where either has no kernel TLS) requests and
/// answers carry tags.
async fn greet(node: &Node, stream: TcpStream, tags: bool, server: &crate::keys::NodeId) -> Result<Conn> {
    stream.set_nodelay(true).ok();
    let (r, mut w) = stream.into_split();
    let mut r = BufReader::new(r);
    let mut nonce = [0u8; 32];
    tokio::time::timeout(GREETING, r.read_exact(&mut nonce)).await??;
    let key = node
        .network_keys()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no network key"))?;
    w.write_all(&auth_tag(&key, &nonce)).await?;
    let mut mine = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut mine);
    let lan = if tags {
        let k = LanKeys::new(node, server, &key, &nonce, &mine);
        Some(k.ok_or_else(|| anyhow!("{server} is not known here yet"))?)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let tls = lan.is_some() && ktls::attach(w.as_ref());
    #[cfg(not(target_os = "linux"))]
    let tls = false;
    let (id, sig) = node.share_proof(server, &nonce, &said(&mine, tags, tls));
    let hello = Req::Hello {
        id,
        sig,
        nonce: crate::keys::Key32(mine).hex(),
        mac: tags,
        tls,
    };
    let mut c = Conn {
        lines: r,
        w,
        mac: lan.as_ref().map(LanKeys::answers),
        requests: None,
    };
    let answer = match tokio::time::timeout(GREETING, request(&mut c, &hello)).await {
        Ok(Ok(Some(a))) => a,
        _ => bail!("refused (a meshvpn older than 0.34.39 there? Update it)"),
    };
    let Some(lan) = lan else { return Ok(c) };
    #[cfg(target_os = "linux")]
    if tls && answer == b"tls" {
        // (the server sends nothing more before our next request)
        if !c.lines.buffer().is_empty() {
            bail!("bytes after the hello's answer");
        }
        ktls::set(c.w.as_ref(), false, &lan.of(ktls::TO_CLIENT))?;
        ktls::set(c.w.as_ref(), true, &lan.of(ktls::TO_SERVER))?;
        c.mac = None;
        return Ok(c);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = answer;
    c.requests = Some(lan.requests());
    Ok(c)
}

async fn connect(node: &Node, h: &Holder) -> Result<Conn> {
    // Tags on a LAN path; through the mesh the tunnel vouches for both sides.
    let stream = tokio::time::timeout(GREETING, dial(node, h))
        .await
        .map_err(|_| anyhow!("no answer"))??;
    greet(node, stream, h.lan_ip.is_some(), &h.id).await
}

/// An answer starts within this long, and never pauses for longer than `STALLED`: else the next
/// holder is asked.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);
const STALLED: Duration = Duration::from_secs(30);

/// Answers are this large at most (the file lists of volumes: `ANSWER_MAX_LIST`).
const ANSWER_MAX: u64 = 128 << 20;
#[cfg(target_os = "linux")]
const ANSWER_MAX_LIST: u64 = 640 << 20;

/// The answer after `out` (`max` bytes at most), its tag checked; false: there is none.
async fn read_answer(c: &mut Conn, out: &mut Vec<u8>, max: u64) -> Result<bool> {
    let len = tokio::time::timeout(ANSWER_WITHIN, c.lines.read_u64())
        .await
        .map_err(|_| anyhow!("no answer"))??;
    if len != MISSING && len > max {
        bail!("oversized answer");
    }
    let start = out.len();
    if len != MISSING {
        out.reserve(len as usize);
        let mut rest = (&mut c.lines).take(len);
        while rest.limit() > 0 {
            match tokio::time::timeout(STALLED, rest.read_buf(out)).await {
                Ok(Ok(n)) if n > 0 => {}
                r => {
                    out.truncate(start);
                    match r {
                        Ok(Ok(_)) => bail!("the answer ended early"),
                        Ok(Err(e)) => return Err(e.into()),
                        Err(_) => bail!("the answer stopped halfway"),
                    }
                }
            }
        }
    }
    if let Some(m) = &mut c.mac {
        let mut tag = [0u8; 16];
        c.lines.read_exact(&mut tag).await?;
        if let Err(e) = m.check(len, &out[start..], &tag) {
            out.truncate(start);
            return Err(e);
        }
    }
    Ok(len != MISSING)
}

/// The answer to `req` after `out`, without a buffer of its own: `len` bytes exactly; false:
/// there is none.
#[cfg(target_os = "linux")]
async fn request_into(c: &mut Conn, req: &Req, out: &mut Vec<u8>, len: u32) -> Result<bool> {
    send(c, req, None).await?;
    let start = out.len();
    let got = read_answer(c, out, len as u64).await?;
    if got && out.len() - start != len as usize {
        out.truncate(start);
        bail!("an answer of another length");
    }
    Ok(got)
}

async fn request_max(c: &mut Conn, req: &Req, max: u64) -> Result<Option<Vec<u8>>> {
    send(c, req, None).await?;
    let mut buf = vec![];
    Ok(read_answer(c, &mut buf, max).await?.then_some(buf))
}

async fn request(c: &mut Conn, req: &Req) -> Result<Option<Vec<u8>>> {
    request_max(c, req, ANSWER_MAX).await
}

/// Connections to other nodes' chunk servers for the volumes, kept open between reads.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct Pool {
    conns: Mutex<HashMap<crate::keys::NodeId, Vec<Conn>>>,
    /// Nodes that could not be reached, and when: not tried again for a few seconds.
    failed: Mutex<HashMap<crate::keys::NodeId, Instant>>,
}

#[cfg(target_os = "linux")]
impl Pool {
    pub fn new() -> Self {
        Self::default()
    }

    /// An idle connection to `peer`, or a new one.
    async fn conn(&self, node: &Node, peer: crate::keys::NodeId) -> Result<Conn> {
        if self
            .failed
            .lock()
            .unwrap()
            .get(&peer)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            bail!("not reachable just now");
        }
        let idle = self.conns.lock().unwrap().get_mut(&peer).and_then(|v| v.pop());
        if let Some(c) = idle {
            return Ok(c);
        }
        let h = node.holder_of(&peer).ok_or_else(|| anyhow!("offline"))?;
        match tokio::time::timeout(Duration::from_secs(5), connect(node, &h)).await {
            Ok(Ok(c)) => Ok(c),
            r => {
                self.failed.lock().unwrap().insert(peer, Instant::now());
                match r {
                    Ok(Err(e)) => bail!("cannot connect to {}: {e:#}", h.name),
                    _ => bail!("cannot connect to {}", h.name),
                }
            }
        }
    }

    /// A connection that answered goes back (one that failed is dropped: the next request
    /// opens a new one).
    fn give_back(&self, peer: crate::keys::NodeId, c: Conn) {
        let mut conns = self.conns.lock().unwrap();
        let idle = conns.entry(peer).or_default();
        if idle.len() < 32 {
            idle.push(c);
        }
    }

    async fn ask(&self, node: &Node, peer: crate::keys::NodeId, req: &Req) -> Result<Option<Vec<u8>>> {
        self.ask_max(node, peer, req, ANSWER_MAX).await
    }

    async fn ask_max(&self, node: &Node, peer: crate::keys::NodeId, req: &Req, max: u64) -> Result<Option<Vec<u8>>> {
        let mut c = self.conn(node, peer).await?;
        let answer = request_max(&mut c, req, max).await?;
        self.give_back(peer, c);
        Ok(answer)
    }

    async fn ask_with(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        req: &Req,
        body: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        if self
            .failed
            .lock()
            .unwrap()
            .get(&peer)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            bail!("not reachable just now");
        }
        let h = node.holder_of(&peer).ok_or_else(|| anyhow!("offline"))?;
        let mut c = tokio::time::timeout(Duration::from_secs(5), connect(node, &h))
            .await
            .map_err(|_| anyhow!("cannot connect to {}", h.name))??;
        send(&mut c, req, Some(body)).await?;
        let mut buf = vec![];
        let got = read_answer(&mut c, &mut buf, ANSWER_MAX).await?;
        self.give_back(peer, c);
        Ok(got.then_some(buf))
    }

    /// Bytes of a chunk `peer` keeps, after `out`; false: it doesn't have them (for `user`).
    #[allow(clippy::too_many_arguments)]
    pub async fn volume_read_into(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        vol: &str,
        user: Option<&str>,
        id: &str,
        chunk: u32,
        off: u64,
        len: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let req = Req::VolRead {
            vol: vol.into(),
            user: user.map(String::from),
            id: id.into(),
            chunk,
            off,
            len,
        };
        let mut c = self.conn(node, peer).await?;
        let got = request_into(&mut c, &req, out, len).await?;
        self.give_back(peer, c);
        Ok(got)
    }

    pub async fn volume_state(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        vol: &str,
        user: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let req = Req::VolState {
            vol: vol.into(),
            user: user.map(String::from),
        };
        self.ask(node, peer, &req).await
    }

    pub async fn volume_nudge(&self, node: &Node, peer: crate::keys::NodeId, vol: &str) -> Result<Option<Vec<u8>>> {
        self.ask(node, peer, &Req::VolNudge { vol: vol.into() }).await
    }

    pub async fn volume_manifest(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        vol: &str,
        user: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let req = Req::VolManifest {
            vol: vol.into(),
            user: user.map(String::from),
        };
        self.ask_max(node, peer, &req, ANSWER_MAX_LIST).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn volume_put(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        vol: &str,
        user: Option<&str>,
        id: &str,
        chunk: u32,
        hash: &str,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let req = Req::VolPut {
            vol: vol.into(),
            user: user.map(String::from),
            id: id.into(),
            chunk,
            hash: hash.into(),
            len: data.len() as u32,
        };
        self.ask_with(node, peer, &req, data).await
    }

    pub async fn volume_commit(
        &self,
        node: &Node,
        peer: crate::keys::NodeId,
        vol: &str,
        user: Option<&str>,
        body: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let req = Req::VolCommit {
            vol: vol.into(),
            user: user.map(String::from),
            len: body.len() as u32,
        };
        self.ask_with(node, peer, &req, body).await
    }
}

/// Throughput over a LAN path, Mbit/s: `streams` connections straight to node `server` at `ip` (not through the
/// mesh, as NCCL and fetch use it), sending for `secs` seconds.
pub async fn lan_throughput(
    node: &Arc<Node>,
    server: crate::keys::NodeId,
    ip: Ipv4Addr,
    streams: usize,
    secs: f64,
) -> Option<f32> {
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..streams {
        set.spawn(sink_stream(node.clone(), server, ip, secs));
    }
    let mut ok: Vec<(u64, f64)> = vec![];
    while let Some(r) = set.join_next().await {
        ok.extend(r.ok().flatten());
    }
    if ok.is_empty() {
        return None;
    }
    let bytes: u64 = ok.iter().map(|r| r.0).sum();
    let secs = ok.iter().map(|r| r.1).fold(0.0, f64::max);
    Some((bytes as f64 * 8.0 / secs / 1e6) as f32)
}

/// One connection of `lan_throughput`: (bytes the other side got, seconds).
async fn sink_stream(node: Arc<Node>, server: crate::keys::NodeId, ip: Ipv4Addr, secs: f64) -> Option<(u64, f64)> {
    let dial = TcpStream::connect(SocketAddr::from((ip, PORT)));
    let s = tokio::time::timeout(Duration::from_secs(2), dial).await.ok()?.ok()?;
    // (no tags: a measurement of the bare path, it ends the connection)
    let mut c = greet(&node, s, false, &server).await.ok()?;
    c.w.write_all(b"\"sink\"\n").await.ok()?;
    let buf = vec![0u8; 1 << 20];
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < secs {
        c.w.write_all(&buf).await.ok()?;
    }
    c.w.shutdown().await.ok()?;
    // Older nodes don't know the test: they just close.
    let got = tokio::time::timeout(Duration::from_secs(10), c.lines.read_u64())
        .await
        .ok()?
        .ok()?;
    Some((got, start.elapsed().as_secs_f64()))
}

/// One of the fetch's workers: its connection, and the holder it takes chunks from.
struct Worker {
    node: Arc<Node>,
    id: String,
    holders: Vec<Holder>,
    manifest: Arc<Manifest>,
    dest: PathBuf,
    report: Arc<Mutex<FetchReport>>,
    progress: Arc<Progress>,
    no_batch: Arc<Vec<std::sync::atomic::AtomicU8>>,
    hi: usize,
    conn: Option<(usize, Conn)>,
}

impl Worker {
    /// A whole file of one chunk, small enough for a batch.
    fn small(&self, (fi, ci): (usize, usize)) -> bool {
        let f = &self.manifest.files[fi];
        ci == 0 && f.chunks.len() == 1 && f.size <= SMALL_FILE
    }

    /// Whether the current holder takes batches (two failed ones: it doesn't).
    fn batches(&self) -> bool {
        self.no_batch[self.hi].load(std::sync::atomic::Ordering::Relaxed) < 2
    }

    async fn ensure_conn(&mut self) -> bool {
        if self.conn.as_ref().is_none_or(|(i, _)| *i != self.hi) {
            self.conn = connect(&self.node, &self.holders[self.hi])
                .await
                .ok()
                .map(|c| (self.hi, c));
        }
        self.conn.is_some()
    }

    fn count(&self, bytes: u64) {
        self.progress.done.fetch_add(bytes, Ordering::Relaxed);
        let mut r = self.report.lock().unwrap();
        r.bytes += bytes;
        *r.from.entry(self.holders[self.hi].name.clone()).or_default() += bytes;
    }

    /// Small files in one request. Returns those still to fetch.
    async fn batch(&mut self, job: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let got = if self.ensure_conn().await {
            let req = Req::Files {
                id: self.id.clone(),
                files: job.iter().map(|j| j.0).collect(),
            };
            request(&mut self.conn.as_mut().unwrap().1, &req).await
        } else {
            Err(anyhow!("cannot connect"))
        };
        let data = match got {
            Ok(Some(d)) => d,
            Ok(None) => return job.to_vec(),
            Err(_) => {
                // An older server ends the connection at a request it doesn't know.
                self.conn = None;
                self.no_batch[self.hi].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return job.to_vec();
            }
        };
        // Checked and written on a thread: hashing and the disk.
        let (manifest, dest, job2) = (self.manifest.clone(), self.dest.clone(), job.to_vec());
        let done = tokio::task::spawn_blocking(move || {
            let mut rest = vec![];
            let mut bytes = 0u64;
            let mut at = 0usize;
            for (fi, ci) in job2 {
                let f = &manifest.files[fi];
                let len = data
                    .get(at..at + 8)
                    .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
                    .unwrap_or(MISSING);
                let body = (len != MISSING)
                    .then(|| data.get(at + 8..(at + 8).saturating_add(len as usize)))
                    .flatten();
                at = match body {
                    Some(_) => at + 8 + len as usize,
                    None if len == MISSING && at + 8 <= data.len() => at + 8,
                    None => data.len() + 1, // (cut short: the rest one by one)
                };
                let ok = body.is_some_and(|b| {
                    blake3::hash(b).to_hex().as_str() == f.chunks[0]
                        && std::fs::OpenOptions::new()
                            .write(true)
                            .custom_flags(NOFOLLOW)
                            .open(dest.join(&f.path))
                            .and_then(|h| h.write_all_at(b, 0))
                            .is_ok()
                });
                if ok {
                    bytes += len;
                } else {
                    rest.push((fi, ci));
                }
            }
            (rest, bytes)
        })
        .await;
        match done {
            Ok((rest, bytes)) => {
                self.count(bytes);
                rest
            }
            Err(_) => job.to_vec(),
        }
    }

    /// One chunk, from whichever holder has it. False: none does.
    async fn single(&mut self, fi: usize, ci: usize) -> bool {
        let manifest = self.manifest.clone();
        let f = &manifest.files[fi];
        for _attempt in 0..self.holders.len() * 2 {
            let got = if self.ensure_conn().await {
                let req = Req::Chunk {
                    id: self.id.clone(),
                    file: fi,
                    index: ci,
                };
                request(&mut self.conn.as_mut().unwrap().1, &req).await
            } else {
                Err(anyhow!("cannot connect"))
            };
            if let Ok(Some(data)) = got {
                let want = f.chunks[ci].clone();
                let path = self.dest.join(&f.path);
                let off = ci as u64 * self.manifest.chunk_size;
                let len = data.len() as u64;
                let wrote = tokio::task::spawn_blocking(move || {
                    if blake3::hash(&data).to_hex().as_str() != want {
                        return Err(std::io::Error::other("wrong data"));
                    }
                    std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(NOFOLLOW)
                        .open(path)?
                        .write_all_at(&data, off)
                })
                .await;
                if matches!(wrote, Ok(Ok(()))) {
                    self.count(len);
                    return true;
                }
            }
            self.conn = None;
            self.hi = (self.hi + 1) % self.holders.len();
        }
        false
    }
}

#[derive(Serialize, Default, Clone)]
pub struct FetchReport {
    pub id: String,
    pub name: String,
    pub dest: String,
    pub bytes: u64,
    /// Bytes that were already there and verified (resumed or unchanged).
    pub reused_bytes: u64,
    pub seconds: f64,
    pub mbit_per_s: f64,
    /// Bytes per source node.
    pub from: HashMap<String, u64>,
}

/// Downloads object `id` into `dest` from `holders`, then serves it too.
pub async fn fetch(
    node: Arc<Node>,
    id: &str,
    dest: &Path,
    owner: Option<u32>,
    holders: Vec<Holder>,
) -> Result<FetchReport> {
    #[cfg(windows)]
    let _ = owner; // files belong to whoever runs the fetch
    if holders.is_empty() {
        bail!("object {id} not found on any online node (see meshvpn objects)");
    }
    let started = Instant::now();
    let progress = Arc::new(Progress {
        id: id.to_string(),
        dest: std::path::absolute(dest).unwrap_or_else(|_| dest.to_path_buf()),
        name: Mutex::new(String::new()),
        started,
        preparing: true.into(),
        files: AtomicU64::new(0),
        total: AtomicU64::new(0),
        done: AtomicU64::new(0),
        reused: AtomicU64::new(0),
    });
    node.shares
        .fetching
        .lock()
        .unwrap()
        .insert(progress.dest.clone(), progress.clone());
    let _running = Running(&node.shares, progress.dest.clone());
    // The manifest, from the first holder that has it; it must hash to the id.
    let mut manifest = None;
    let mut why = String::new();
    for h in &holders {
        let mut c = match connect(&node, h).await {
            Ok(c) => c,
            Err(e) => {
                why = format!(" ({}: {e:#})", h.name);
                continue;
            }
        };
        if let Ok(Some(m)) = request(&mut c, &Req::Manifest { id: id.into() }).await
            && Manifest::id(&m) == id
            && let Ok(m) = serde_json::from_slice::<Manifest>(&m)
        {
            manifest = Some(m);
            break;
        }
    }
    let manifest = manifest.ok_or_else(|| anyhow!("could not get the manifest of {id} from any holder{why}"))?;
    *progress.name.lock().unwrap() = manifest.name.clone();
    progress.files.store(manifest.files.len() as u64, Ordering::Relaxed);
    manifest.validate()?;
    #[cfg(unix)]
    safe_destination(dest, owner)?;
    let dest_new = !dest.exists();
    std::fs::create_dir_all(dest)?;
    let dest = dest.canonicalize()?;

    // Prepare files; chunks that are already there and correct are kept (resume). Directories
    // one by one (checked once each), files and the resume check on all cores: a dataset can be
    // a hundred thousand files, and a resumed one a lot of data to read again.
    let man = manifest.clone();
    let root = dest.clone();
    // (chunks to fetch, bytes already there, directories and files made)
    type Prepared = (VecDeque<(usize, usize)>, u64, Vec<PathBuf>);
    let (todo, reused, mut created) = tokio::task::spawn_blocking(move || -> Result<Prepared> {
        let mut created = vec![];
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        let mut paths = Vec::with_capacity(man.files.len());
        for f in &man.files {
            let path = root.join(&f.path);
            let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
            if !dirs.contains(&dir) {
                inside(&root, &f.path, &mut created)?;
                dirs.insert(dir);
            }
            paths.push(path);
        }
        // Each file: (made by this fetch, bytes it had).
        let opened = parallel(man.files.len(), |fi| -> Result<(bool, u64)> {
            let (f, path) = (&man.files[fi], &paths[fi]);
            // Files that weren't there before are this fetch's (and so the user's, `owner`).
            let new = std::fs::symlink_metadata(path).is_err();
            let mut opts = std::fs::OpenOptions::new();
            let file = opts
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .custom_flags(NOFOLLOW);
            let file = crate::sys::private(file).open(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                bail!("{} is not a regular file", path.display());
            }
            file.set_len(f.size)?;
            Ok((new, meta.len()))
        });
        let mut had = vec![0u64; man.files.len()];
        for (fi, o) in opened.into_iter().enumerate() {
            let (new, len) = o?;
            if new {
                created.push(paths[fi].clone());
            }
            had[fi] = len;
        }
        // Chunks that may be there already, checked on all cores.
        let cs = man.chunk_size;
        let all: Vec<(usize, usize)> = man
            .files
            .iter()
            .enumerate()
            .flat_map(|(fi, f)| (0..f.chunks.len()).map(move |ci| (fi, ci)))
            .collect();
        let kept = parallel(all.len(), |i| -> u64 {
            let (fi, ci) = all[i];
            let f = &man.files[fi];
            let off = ci as u64 * cs;
            let len = f.size.saturating_sub(off).min(cs);
            if off + len > had[fi] || had[fi] == 0 {
                return u64::MAX;
            }
            let mut buf = vec![0u8; len as usize];
            let ok = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(NOFOLLOW)
                .open(&paths[fi])
                .and_then(|h| h.read_exact_at(&mut buf, off))
                .is_ok()
                && blake3::hash(&buf).to_hex().as_str() == f.chunks[ci];
            if ok { len } else { u64::MAX }
        });
        let mut todo = VecDeque::new();
        let mut reused = 0;
        for (i, k) in kept.into_iter().enumerate() {
            match k {
                u64::MAX => todo.push_back(all[i]),
                n => reused += n,
            }
        }
        Ok((todo, reused, created))
    })
    .await??;
    if dest_new {
        created.push(dest.clone());
    }

    let total_chunks = todo.len();
    let to_fetch: u64 = todo
        .iter()
        .map(|&(fi, ci)| {
            let f = &manifest.files[fi];
            f.size
                .saturating_sub(ci as u64 * manifest.chunk_size)
                .min(manifest.chunk_size)
        })
        .sum();
    progress.total.store(to_fetch, Ordering::Relaxed);
    progress.reused.store(reused, Ordering::Relaxed);
    progress.preparing.store(false, Ordering::Relaxed);
    let queue = Arc::new(Mutex::new(todo));
    let report = Arc::new(Mutex::new(FetchReport::default()));
    let failed = Arc::new(Mutex::new(None::<String>));
    let manifest = Arc::new(manifest);
    // Holders that turned out not to know batches (older versions): single requests to them.
    let no_batch: Arc<Vec<std::sync::atomic::AtomicU8>> =
        Arc::new(holders.iter().map(|_| std::sync::atomic::AtomicU8::new(0)).collect());
    let mut tasks = vec![];
    for w in 0..WORKERS.min(total_chunks.max(1)) {
        let mut wk = Worker {
            node: node.clone(),
            id: id.to_string(),
            holders: holders.clone(),
            manifest: manifest.clone(),
            dest: dest.clone(),
            report: report.clone(),
            progress: progress.clone(),
            no_batch: no_batch.clone(),
            // Spread the workers over the holders; on errors move on to the next one.
            hi: w % holders.len(),
            conn: None,
        };
        let (queue, failed) = (queue.clone(), failed.clone());
        tasks.push(tokio::spawn(async move {
            loop {
                let job = {
                    let mut q = queue.lock().unwrap();
                    let Some(first) = q.pop_front() else {
                        return;
                    };
                    let mut job = vec![first];
                    if wk.batches() && wk.small(first) {
                        let mut bytes = wk.manifest.files[first.0].size;
                        while job.len() < BATCH_FILES {
                            match q.front() {
                                Some(&n) if wk.small(n) && bytes + wk.manifest.files[n.0].size <= BATCH_BYTES => {
                                    bytes += wk.manifest.files[n.0].size;
                                    job.push(n);
                                    q.pop_front();
                                }
                                _ => break,
                            }
                        }
                    }
                    job
                };
                // What a batch didn't bring (or all of it, from a server without batches):
                // one by one, with the usual retries over the holders.
                let rest = if job.len() > 1 { wk.batch(&job).await } else { job };
                for (fi, ci) in rest {
                    if !wk.single(fi, ci).await {
                        *failed.lock().unwrap() = Some(format!(
                            "chunk {ci} of {} not available from any holder",
                            wk.manifest.files[fi].path
                        ));
                        return;
                    }
                }
            }
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
    if let Some(e) = failed.lock().unwrap().take() {
        bail!("{e} - run the same fetch again to resume");
    }

    // Done: set modes and owner, and serve it from now on.
    for f in &manifest.files {
        let path = dest.join(&f.path);
        // Never setuid/setgid/sticky or writable by others, whatever the sender says; through the
        // file itself, so a symlink swapped in meanwhile isn't followed.
        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW)
            .open(&path)
        {
            #[cfg(unix)]
            let _ = file.set_permissions(std::fs::Permissions::from_mode(safe_mode(f.mode)));
            #[cfg(unix)]
            if let Some(uid) = owner
                && created.contains(&path)
            {
                let _ = std::os::unix::fs::fchown(&file, Some(uid), Some(gid_of(uid)));
            }
            #[cfg(windows)]
            let _ = file;
        }
    }
    // The directories this fetch made (not ones that were there: `sudo meshvpn fetch` into
    // /usr/local must not give /usr/local away).
    #[cfg(unix)]
    if let Some(uid) = owner {
        for d in created
            .iter()
            .filter(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()))
        {
            let _ = std::os::unix::fs::lchown(d, Some(uid), Some(gid_of(uid)));
        }
    }
    let stored = Stored {
        id: id.to_string(),
        manifest: (*manifest).clone(),
        root: dest.clone(),
    };
    node.shares.add(stored)?;
    node.objects_changed();
    let mut r = report.lock().unwrap().clone();
    r.id = id.into();
    r.name = manifest.name.clone();
    r.dest = dest.display().to_string();
    r.reused_bytes = reused;
    r.seconds = started.elapsed().as_secs_f64();
    r.mbit_per_s = r.bytes as f64 * 8.0 / r.seconds.max(1e-6) / 1e6;
    info!("fetched {} ({}) in {:.1}s", id, manifest.name, r.seconds);
    Ok(r)
}

/// The file mode applied to fetched files: permission bits only, not writable by group/others.
pub(crate) fn safe_mode(mode: u32) -> u32 {
    mode & 0o755
}

/// `root/rel` with its parent directories created (added to `created`), refusing to leave
/// `root` (a canonical path) through symlinks already in the tree.
pub(crate) fn inside(root: &Path, rel: &str, created: &mut Vec<PathBuf>) -> Result<PathBuf> {
    let path = root.join(rel);
    let dir = path.parent().ok_or_else(|| anyhow!("bad path {rel}"))?;
    let mut missing = vec![];
    let mut d = Some(dir);
    while let Some(cur) = d.filter(|c| c.starts_with(root) && *c != root) {
        if std::fs::symlink_metadata(cur).is_ok() {
            break;
        }
        missing.push(cur.to_path_buf());
        d = cur.parent();
    }
    std::fs::create_dir_all(dir)?;
    created.extend(missing);
    if !dir.canonicalize()?.starts_with(root) {
        bail!("{rel} leads outside {}", root.display());
    }
    Ok(path)
}

/// Root writes the files: only below directories nobody else can change (no links, none
/// writable by others unless sticky like /tmp, none of another user's than `owner`), so no
/// one can swap a part of the way for a link while it writes.
#[cfg(unix)]
pub(crate) fn safe_destination(dest: &Path, owner: Option<u32>) -> Result<()> {
    // Without root (rootless install) the files are written with the user's own rights, as
    // `cp` would: nothing to guard, and the user's own or a shared scratch directory is fine.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    safe_destination_as_root(dest, owner)
}

#[cfg(unix)]
fn safe_destination_as_root(dest: &Path, owner: Option<u32>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let abs = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        std::env::current_dir()?.join(dest)
    };
    let mut p = Some(abs.as_path());
    while let Some(cur) = p {
        if let Ok(m) = std::fs::symlink_metadata(cur) {
            if m.file_type().is_symlink() && cur.parent().is_some() {
                // A link the system made (e.g. /var/run) is fine if root's, in root's directory.
                let parent_root = cur
                    .parent()
                    .and_then(|d| std::fs::metadata(d).ok())
                    .is_some_and(|d| d.uid() == 0);
                if m.uid() != 0 || !parent_root {
                    bail!("{} is a link: fetch into the directory it points to", cur.display());
                }
            }
            let m = std::fs::metadata(cur)?;
            let theirs = m.uid() != 0 && Some(m.uid()) != owner;
            let open = m.mode() & 0o002 != 0 && m.mode() & 0o1000 == 0;
            if m.is_dir() && (theirs || open) {
                bail!(
                    "{} can be changed by others: fetch into a directory only you (or root) can write",
                    cur.display()
                );
            }
        }
        p = cur.parent();
    }
    Ok(())
}

/// The primary group of `uid`.
#[cfg(unix)]
pub(crate) fn gid_of(uid: u32) -> u32 {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() { pw.pw_gid } else { uid }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_keeps_order() {
        let v = parallel(1000, |i| i * 2);
        assert_eq!(v, (0..1000).map(|i| i * 2).collect::<Vec<_>>());
        assert!(parallel(0, |i| i).is_empty());
    }

    /// Root never writes below a directory others can change; without root (rootless install)
    /// fetch writes with the user's own rights, so the user's own or a shared directory is fine.
    #[cfg(unix)]
    #[test]
    fn fetch_destinations() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("meshvpn-dest-{}", std::process::id()));
        let open = base.join("scratch");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = safe_destination_as_root(&open.join("data"), None).unwrap_err();
        assert!(err.to_string().contains("can be changed by others"), "{err}");
        if unsafe { libc::geteuid() } != 0 {
            safe_destination(&open.join("data"), None).unwrap();
            safe_destination(&base.join("mine"), None).unwrap();
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Greetings over loopback with tags (as over a LAN without the kernel's TLS).
    #[tokio::test]
    async fn greetings_are_for_one_server_and_end_with_a_ban() {
        let nodes = crate::node::test_net(&["server", "client", "other"]);
        let (server, client, other) = (&nodes[0], &nodes[1], &nodes[2]);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let s = server.clone();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    {
                        let hello = Greeting::new(c.peer_addr().unwrap().ip()).unwrap();
                        serve_conn(&s, c, hello).await
                    }
                });
            }
        });
        let dial = || async { TcpStream::connect(addr).await.unwrap() };
        let ask = Req::Manifest { id: "none".into() };
        for tags in [true, false] {
            let mut c = greet(client, dial().await, tags, &server.id()).await.unwrap();
            assert_eq!(c.requests.is_some(), tags);
            for _ in 0..3 {
                assert!(request(&mut c, &ask).await.unwrap().is_none());
            }
            // A greeting for another node opens nothing here (it was passed on).
            assert!(greet(client, dial().await, tags, &other.id()).await.is_err());
        }
        // A request that isn't the client's: refused.
        let mut c = greet(client, dial().await, true, &server.id()).await.unwrap();
        c.requests.as_mut().unwrap().key[0] ^= 1;
        assert!(request(&mut c, &ask).await.is_err());
        // One the client sent, a second time.
        let mut c = greet(client, dial().await, true, &server.id()).await.unwrap();
        assert!(request(&mut c, &ask).await.is_ok());
        c.requests.as_mut().unwrap().n -= 1;
        assert!(request(&mut c, &ask).await.is_err());
        // A ban ends the connections that are open.
        let mut c = greet(client, dial().await, true, &server.id()).await.unwrap();
        assert!(request(&mut c, &ask).await.is_ok());
        server.ban("client").unwrap();
        assert!(request(&mut c, &ask).await.is_err());
        assert!(greet(client, dial().await, true, &server.id()).await.is_err());
    }

    /// Records both ways with the keys as set; a wrong key is refused (where the kernel has TLS).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn kernel_tls_carries_both_ways_and_refuses_a_wrong_key() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (b, _) = l.accept().await.unwrap();
        if !ktls::attach(&a) {
            eprintln!("no kernel TLS here: skipped");
            return;
        }
        let (k1, k2) = ([1u8; 32], [2u8; 32]);
        ktls::set(&a, true, &k1).unwrap();
        ktls::set(&a, false, &k2).unwrap();
        ktls::start(&b, &k1).unwrap();
        ktls::set(&b, true, &k2).unwrap();
        let (mut a, mut b) = (a, b);
        let big: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        a.write_all(&big).await.unwrap();
        let mut got = vec![0u8; big.len()];
        b.read_exact(&mut got).await.unwrap();
        assert_eq!(got, big);
        b.write_all(b"back").await.unwrap();
        let mut back = [0u8; 4];
        a.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"back");

        // The receiver with another key: an error, not the bytes.
        let c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        let (d, _) = l.accept().await.unwrap();
        assert!(ktls::attach(&c));
        ktls::set(&c, true, &k1).unwrap();
        ktls::start(&d, &k2).unwrap();
        let (mut c, mut d) = (c, d);
        c.write_all(b"secret").await.unwrap();
        let mut buf = [0u8; 6];
        assert!(d.read_exact(&mut buf).await.is_err());
    }

    #[test]
    fn fetched_files_stay_inside_and_tame() {
        assert_eq!(safe_mode(0o4755), 0o755);
        assert_eq!(safe_mode(0o2777), 0o755);
        assert_eq!(safe_mode(0o644), 0o644);
        let dir = std::env::temp_dir().join(format!("meshvpn-inside-{}", std::process::id()));
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let mut made = vec![];
        assert!(inside(&root, "a/b/c.txt", &mut made).is_ok());
        assert_eq!(made.len(), 2, "a and a/b were made: {made:?}");
        // A symlink planted in the destination doesn't lead out of it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, root.join("out")).unwrap();
            assert!(inside(&root, "out/x.txt", &mut vec![]).is_err());
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn manifests_have_names_records_may_carry() {
        let m = |name: &str| Manifest {
            name: name.into(),
            chunk_size: CHUNK,
            total: 0,
            files: vec![],
        };
        assert!(m("model v2 (final)").validate().is_ok());
        assert!(m("line\nbreak").validate().is_err());
        assert!(m("\x1b[31mred").validate().is_err());
        assert!(m(&"x".repeat(129)).validate().is_err());
    }
}
