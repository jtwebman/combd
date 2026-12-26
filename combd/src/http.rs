//! The HTTP/1.1 front for the races against workerd, celld, Bun, and Node.
//!
//! One event loop per thread (epoll on Linux, kqueue on macOS). Each loop is a
//! small BEAM-style scheduler: a request takes a warm cell from the loop's pool
//! and runs one slice (about 50 us) at a time. Between slices the loop checks
//! for I/O and gives every other request its turn, so a CPU-heavy request
//! can't hold the core. `COMBD_THREADS` sets the loop count (default: cores).
//!
//! `GET /api/users/42` becomes the cell request `api GET /api/users/42`, and the
//! cell's answer `200 {...}` becomes the status line and body.
//!
//! Durable Objects: `/do/<name>/<path>` goes to the object `<name>`.
//! - **One owner.** Each object lives on exactly one loop, picked by a hash of
//!   its name. A request that arrives on another loop is forwarded there, and
//!   the answer comes back the same way.
//! - **One request at a time,** in a warm cell with its own SQLite file (under
//!   `COMBD_DATA`). Each request is a transaction. A crash rolls it back and
//!   drops the cell; the next request gets a fresh one, which loads from
//!   storage.
//! - **The output gate, as a group commit.** Commits don't fsync. A pool of
//!   threads fsyncs each object's WAL file, at most one at a time per object,
//!   and an answer is held until an fsync has covered its commit (or, for a
//!   read, every commit before it). One fsync releases everything that
//!   committed while the last one ran, and many objects sync at once.
//! - **Alarms.** A cell sets one with `alarm_set`; it commits with the request.
//!   The owner runs `ALARM` when it's due. A failed alarm is retried with
//!   backoff, up to `ALARM_TRIES` times.
//! - **Eviction.** Objects idle for `COMBD_IDLE_MS`, or past `COMBD_MAX_OBJECTS`
//!   per loop, leave memory. They come back from storage when needed.
//! - **TLS, when it's ours to end** (single mode): `COMBD_TLS_CERT` and
//!   `COMBD_TLS_KEY`, reloaded when the certificate changes;
//!   `COMBD_REDIRECT_PORT` sends plain HTTP to HTTPS. What a client may send
//!   and how long it may take: `Limits` (`COMBD_MAX_BODY`,
//!   `COMBD_MAX_HEADER_BYTES`, `COMBD_MAX_HEADERS`, `COMBD_MAX_WS_MESSAGE`,
//!   `COMBD_READ_TIMEOUT_MS`, `COMBD_KEEPALIVE_MS`, `COMBD_TLS_HANDSHAKE_MS`).
//! - **Limits.** At most `COMBD_MAX_CONNS` connections (200,000); past it a
//!   new one gets 503 and `retry-after`. The node's memory budget is
//!   `COMBD_MEMORY_BUDGET` (bytes, or 512M, 4G), else its container's limit,
//!   else the machine's RAM: past 80% it reclaims (idle sessions freeze, idle
//!   objects go after 10 s and warm cells after a second, not a minute),
//!   past 90% new connections and sockets are refused, until it's back
//!   under 85%.
//!
//! `GET /_combd/stats` shows what the node is doing.
//!
//! **Fleet mode (D2),** when `COMBD_S3` is set (see `fleet.rs`): many nodes
//! share one bucket, and the bucket decides who owns each object. Each loop
//! runs a decision core (`own.rs`) for its objects. The core says when to
//! run a request, seal its changes (changed SQLite pages), and restore an
//! object from the bucket. An answer leaves only after its changes are in the
//! bucket and a fresh read of the ownership record shows we still own the
//! object: the output gate for D2, instead of a local fsync. A request for an
//! object another node owns is forwarded there over the wire.
//! - Eviction hands an idle object back to the core; the next request claims
//!   it again (a new epoch) and restores it from the bucket.
//! - Alarms live in the object's SQLite, so they travel with its segments.
//!   An index in the bucket (`alarm/<id>/<due>-<key id>`, holding the name)
//!   lets the fleet find due alarms of objects that aren't running anywhere.
//!   Every state the object could be restored to has its alarm there: a key
//!   goes up before a seal that needs it, and goes only once a state without
//!   it is proven (`alarm_keys.rs`, `spec/Alarms.tla`). A stale key costs one
//!   wasted fire, which checks storage, and its answer lets the key go. Loop
//!   0 scans the index each second and fires due alarms as ordinary routed
//!   requests; a fire that finds nothing due does nothing.
//!   ponytail: every node scans the whole index. At scale each node scans
//!   only the objects that place onto it.

use crate::stream;
use crate::msg::{CellReq, Reply};
use crate::engine::Engine;
use crate::fleet::{DiskPeers, FleetCfg, Frame};
use crate::wire::{self, Wire};
use crate::own::{self, Act, Core, Effect};
use crate::app::{App, Hit, Router, Way};
use crate::edge;
use crate::fetch::Said;
use crate::host::{now_ms, WsOut};
use crate::alarm_keys::{self, AlarmKeys};
use crate::cells;
use crate::line::{self, Asked, Back, CallTo, DbAsk, Down, Up};
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token, Waker};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A loop's waker that writes its eventfd only if the loop isn't already
/// due to read its inbox. Under load, answers come faster than a loop takes
/// them, and each write was a system call (and a wakeup) for nothing.
pub struct LoopWaker {
    waker: Waker,
    pending: AtomicBool,
}

impl LoopWaker {
    pub fn wake(&self) -> std::io::Result<()> {
        if self.pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Ok(());
        }
        self.waker.wake()
    }
}

const LISTENER: Token = Token(usize::MAX);
const WAKER: Token = Token(usize::MAX - 1);
const REDIRECT: Token = Token(usize::MAX - 2);
const LOCAL: Token = Token(usize::MAX - 3);
/// The line to this loop's cells.
const LINE: Token = Token(usize::MAX - 4);
/// A full node stops listening for at least this long, and listens again
/// for at least this long, so it doesn't flap.
const REFUSE_MIN: Duration = Duration::from_secs(1);
/// A WebSocket's unsent bytes. A client that reads too slowly is closed past this.
const MAX_WS_WRITE: usize = 8 << 20;
/// A socket's messages queued at its object, before we stop reading it.
const MAX_WS_INFLIGHT: u32 = 64;
/// Slices per round of the run queue, shared between orgs when more than
/// one has work (fewer tasks than this: everyone runs every round).
pub(crate) const ROUND: usize = 64;

/// File names are a hash of the name (`store::path_for`), so this is only a
/// sanity cap: `<org>/<app>/<process>/<id>` fits with room to spare.
const MAX_NAME: usize = 512;
/// An alarm that keeps failing is tried this many times, then dropped.
pub(crate) const ALARM_TRIES: u32 = 6;
/// The first retry waits this long; each next one waits twice as long.
pub(crate) const ALARM_BACKOFF_MS: i64 = 500;
/// The loop wakes at least this often (alarms, eviction, stop).
pub(crate) const TICK: Duration = Duration::from_millis(100);

pub struct Config {
    pub threads: usize,
    /// Threads for CPU workers, beside the loops (`COMBD_CPU_THREADS`, half
    /// the cores by default, at least 1; 0: this node takes no CPU work).
    pub cpu_threads: usize,
    /// Cells' HTTP requests to the outside.
    pub fetch: Arc<crate::fetch::Fetcher>,
    pub data: PathBuf,
    /// Objects idle this long leave memory.
    pub idle: Duration,
    /// The most objects in memory, per loop.
    pub max_objects: usize,
    /// Objects restored from the bucket at once, per loop
    /// (`COMBD_RESTORES_AT_ONCE`, default 4): each holds its segments.
    pub restores_at_once: usize,
    /// Set it to stop the server.
    pub stop: Arc<AtomicBool>,
    /// Tests only: the data disk reads as nearly full (`disk_low`).
    #[cfg(test)]
    pub disk_low_forced: Arc<AtomicBool>,
    /// Tests only: set it to stop the cells, as if their process died
    /// (`keep_cells` starts them again).
    #[cfg(test)]
    pub cells_kill: Arc<AtomicBool>,
    /// Tests only: every fsync takes at least this long, to prove the output
    /// gate waits for it.
    pub sync_delay: Duration,
    /// Fleet mode (D2), or `None` for one node on its own disk (D1).
    pub fleet: Option<FleetCfg>,
    /// Postgres bindings (`pg.rs`), if any.
    pub pg: Option<crate::pg::PgCfg>,
    /// Event cells: requests in flight per instance before another one starts.
    pub ev_max: usize,
    /// The app's env vars, as WASI hands them out: `NAME=value` each.
    pub environ: Arc<Vec<Vec<u8>>>,
    /// Every node's public address, for clients picking the nearest
    /// (`COMBD_PUBLIC_URLS`: `0=http://a:8080,1=http://b:8080`).
    pub public: BTreeMap<u32, String>,
    /// Fleet mode: this node's catalog (pushes reach it over the wire).
    pub catalog: Option<Arc<crate::catnode::CatNode>>,
    /// Fleet mode: the master key's file (`COMBD_MASTER_KEY_FILE`), which
    /// opens the apps' secrets. Every node needs the same one.
    pub master_key: Option<PathBuf>,
    /// How much memory this node may use (`COMBD_MEMORY_BUDGET`, else the
    /// container's limit, else the machine's RAM): past 80% it reclaims,
    /// past 90% it refuses new work (`pressure`).
    pub memory_budget: Option<u64>,
    /// The most connections open at once (`COMBD_MAX_CONNS`); past it, 503.
    pub max_conns: u64,
    /// The most cells a loop has at work at once, running or waiting on a
    /// host call (`COMBD_MAX_AWAKE`). A sleeping session wakes only under it;
    /// past it, it waits its turn, asleep, and while that line is long the
    /// node takes no new connections. A node that's behind stays alive and
    /// answering, instead of waking everyone with work and running out of
    /// memory (2026-10-22: 40,000 viewers, killed for memory).
    pub max_awake: usize,
    /// TLS on the main port, ended here (`COMBD_TLS_CERT`, the chain, and
    /// `COMBD_TLS_KEY`, PEM files; reloaded when the certificate's file
    /// changes). `None`: plain HTTP, as behind a proxy.
    pub tls: Option<(PathBuf, PathBuf)>,
    /// Only clients with post-quantum key exchange (`COMBD_TLS_PQ=edge`).
    pub tls_pq: bool,
    /// A port that only redirects to HTTPS (`COMBD_REDIRECT_PORT`, 80).
    pub redirect_port: Option<u16>,
    pub limits: Limits,
    /// The cells in a process of their own (`COMBD_CELLS`, `child` unless
    /// it's `threads`), if the engine can be made there (`Engine::child`).
    /// Tests always use threads: their binary is the test runner.
    pub cells_child: bool,
    /// The cells' process locked down before it loads a module, as
    /// `combd_wall` does on Linux (`COMBD_LOCKDOWN`, on unless `off`).
    pub lockdown: bool,
    /// Fleet mode, with compiled modules: where this node's builds come
    /// from (the bucket, from builders). Fetched where deploys land, into
    /// the folder the engine loads them from.
    pub builds: Option<Arc<Builds>>,
}

#[cfg(feature = "aot-lite")]
pub type Builds = crate::builds::Builds;
/// Without the AOT tier there are no builds.
#[cfg(not(feature = "aot-lite"))]
pub enum Builds {}

/// What a client may send, and how long it may take (node-wide, from the
/// environment). Defaults are close to nginx's and HAProxy's.
#[derive(Clone, Debug)]
pub struct Limits {
    /// A request's body (`COMBD_MAX_BODY`, 1 MiB): past it, 413.
    pub max_body: usize,
    /// The request line and headers (`COMBD_MAX_HEADER_BYTES`, 16 KiB) and
    /// how many headers (`COMBD_MAX_HEADERS`, 64): past either, 431.
    pub max_header_bytes: usize,
    pub max_headers: usize,
    /// A WebSocket message (`COMBD_MAX_WS_MESSAGE`, 1 MiB): past it, 1009.
    pub max_ws_message: usize,
    /// A request, head and body, must arrive within this, and a new
    /// connection must start one within it (`COMBD_READ_TIMEOUT_MS`, 30 s):
    /// past it, 408 (slowloris).
    pub read_timeout: Duration,
    /// A kept connection with nothing to do (`COMBD_KEEPALIVE_MS`, 75 s).
    pub keepalive: Duration,
    /// A TLS handshake (`COMBD_TLS_HANDSHAKE_MS`, 10 s).
    pub tls_handshake: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { max_body: 1 << 20, max_header_bytes: 16 << 10, max_headers: 64, max_ws_message: 1 << 20, read_timeout: Duration::from_secs(30), keepalive: Duration::from_secs(75), tls_handshake: Duration::from_secs(10) }
    }
}

impl Limits {
    pub fn from_env() -> Limits {
        let d = Limits::default();
        let n = |k: &str, v: usize| std::env::var(k).ok().and_then(|x| x.parse::<usize>().ok()).filter(|&x| x > 0).unwrap_or(v);
        let ms = |k: &str, v: Duration| Duration::from_millis(n(k, v.as_millis() as usize) as u64);
        Limits {
            max_body: n("COMBD_MAX_BODY", d.max_body),
            max_header_bytes: n("COMBD_MAX_HEADER_BYTES", d.max_header_bytes),
            max_headers: n("COMBD_MAX_HEADERS", d.max_headers),
            max_ws_message: n("COMBD_MAX_WS_MESSAGE", d.max_ws_message),
            read_timeout: ms("COMBD_READ_TIMEOUT_MS", d.read_timeout),
            keepalive: ms("COMBD_KEEPALIVE_MS", d.keepalive),
            tls_handshake: ms("COMBD_TLS_HANDSHAKE_MS", d.tls_handshake),
        }
    }
}

/// The status line for a request we refuse before it runs.
fn refusal(code: u16) -> &'static [u8] {
    match code {
        408 => b"HTTP/1.1 408 Request Timeout\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        413 => b"HTTP/1.1 413 Content Too Large\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        431 => b"HTTP/1.1 431 Request Header Fields Too Large\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        _ => b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    }
}

/// What a node too busy for new work answers, before it closes.
const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// The memory a node may use: `COMBD_MEMORY_BUDGET` (bytes, or with K, M,
/// or G), else its container's limit (cgroup v2), else the machine's RAM.
fn memory_budget() -> Option<u64> {
    if let Ok(v) = std::env::var("COMBD_MEMORY_BUDGET") {
        let (n, mul) = match v.trim().to_ascii_uppercase() {
            s if s.ends_with('G') => (s[..s.len() - 1].to_string(), 1 << 30),
            s if s.ends_with('M') => (s[..s.len() - 1].to_string(), 1 << 20),
            s if s.ends_with('K') => (s[..s.len() - 1].to_string(), 1 << 10),
            s => (s, 1),
        };
        return n.trim().parse::<u64>().ok().map(|n| n * mul);
    }
    if let Some(n) = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok().and_then(|s| s.trim().parse::<u64>().ok()) {
        return Some(n);
    }
    let kb = std::fs::read_to_string("/proc/meminfo").ok()?.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(kb * 1024)
}

/// How hard a node is pressed for memory: 0 fine; 1 (80% of its budget)
/// reclaim, sooner than usual; 2 (90%) refuse new connections and sockets,
/// until it's back under 85%. A tenth kept back: connections already taken
/// still grow (their sessions open, and the kernel's buffers for each, a
/// third of a 1 GB node at 160,000 sockets), and at 95% a burst of new
/// ones ran a node out (RESULTS.md, "The click race").
fn pressure(used: u64, budget: u64, was: u64) -> u64 {
    lines(used, budget, was, (80, 90, 85))
}

/// 0, 1 past `reclaim`%, 2 past `refuse`% until back under `back`%.
fn lines(used: u64, budget: u64, was: u64, (reclaim, refuse, back): (u64, u64, u64)) -> u64 {
    let pct = used.saturating_mul(100) / budget.max(1);
    if pct >= refuse || (was == 2 && pct >= back) {
        2
    } else if pct >= reclaim {
        1
    } else {
        0
    }
}

/// The same lines for the whole machine, with a tenth of it kept free
/// (where the kernel starts to swap): on 1 GB, reclaim under ~225 MB
/// available, refuse under ~140 MB.
fn machine_pressure(total: u64, available: u64, was: u64) -> u64 {
    // Its own lines (85, 95, 90): what the kernel holds for connections is
    // in what it calls available already, and these were measured on the
    // droplets (the_machine_presses_before_it_swaps).
    lines(total.saturating_sub(available), total - total / 10, was, (85, 95, 90))
}

impl Config {
    pub fn from_env() -> Config {
        let num = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        Config {
            fetch: Arc::new(crate::fetch::Fetcher::from_env()),
            #[cfg(test)]
            disk_low_forced: Default::default(),
            #[cfg(test)]
            cells_kill: Default::default(),
            threads: num("COMBD_THREADS", std::thread::available_parallelism().map_or(1, |n| n.get())),
            cpu_threads: num("COMBD_CPU_THREADS", std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))),
            data: PathBuf::from(std::env::var("COMBD_DATA").unwrap_or_else(|_| "data".into())),
            idle: Duration::from_millis(num("COMBD_IDLE_MS", 60_000) as u64),
            max_objects: num("COMBD_MAX_OBJECTS", 10_000),
            restores_at_once: num("COMBD_RESTORES_AT_ONCE", 4).max(1),
            stop: Arc::default(),
            sync_delay: Duration::ZERO,
            fleet: FleetCfg::from_env(),
            pg: None,
            ev_max: num("COMBD_EV_MAX", 32).max(1),
            environ: Arc::default(),
            catalog: None,
            master_key: std::env::var("COMBD_MASTER_KEY_FILE").ok().map(PathBuf::from),
            memory_budget: memory_budget(),
            max_conns: num("COMBD_MAX_CONNS", 200_000) as u64,
            max_awake: num("COMBD_MAX_AWAKE", 1000).max(1),
            tls: std::env::var("COMBD_TLS_CERT").ok().zip(std::env::var("COMBD_TLS_KEY").ok()).map(|(c, k)| (PathBuf::from(c), PathBuf::from(k))),
            tls_pq: crate::tls::pq().edge,
            redirect_port: std::env::var("COMBD_REDIRECT_PORT").ok().and_then(|p| p.parse().ok()),
            builds: None,
            cells_child: !cfg!(test) && std::env::var("COMBD_CELLS").map_or(true, |v| v != "threads"),
            lockdown: std::env::var("COMBD_LOCKDOWN").map_or(true, |v| v != "off"),
            limits: Limits::from_env(),
            public: std::env::var("COMBD_PUBLIC_URLS").unwrap_or_default().split(',').filter_map(|kv| kv.split_once('=')).filter_map(|(n, u)| Some((n.trim().parse().ok()?, u.trim().to_string()))).collect(),
        }
    }
}

/// Counters for `/_combd/stats`, for the whole node (the cells keep their
/// own: `cells::Stats`).
#[derive(Default)]
struct Stats {
    /// Fleet mode: objects handed back to the core when idle, and alarms
    /// fired from the index (the cells count a node alone's).
    evictions: AtomicU64,
    alarms_fired: AtomicU64,
    forwarded: AtomicU64,
    /// Fleet mode: batches acknowledged by the peers (D3) or the bucket
    /// (D2), takeovers that fenced, and entries recovered from peers.
    peer_acks: AtomicU64,
    bucket_acks: AtomicU64,
    fences: AtomicU64,
    tail_entries: AtomicU64,
    uploads: AtomicU64,
    lease_reads: AtomicU64,
    fence_waits: AtomicU64,
    gc_deleted: AtomicU64,
    /// Objects handed to another node (placement).
    moves: AtomicU64,
    reseats: AtomicU64,
    /// WebSockets open, and messages in from them.
    sockets_open: AtomicU64,
    ws_messages: AtomicU64,
    /// Handshakes another loop accepted and handed to the object's loop.
    ws_handoffs: AtomicU64,
    /// Connections open, refused (over `max_conns`, or memory pressure), and
    /// ones `accept` failed on (out of files).
    conns_open: AtomicU64,
    conns_refused: AtomicU64,
    /// TLS handshakes done, and those with post-quantum key exchange.
    tls_handshakes: AtomicU64,
    tls_pq: AtomicU64,
    accept_failed: AtomicU64,
    /// 1 while the node is full and not listening (refused at TCP).
    tcp_refusing: AtomicU64,
    /// 1 while the data folder's disk has less free than a tenth of it or
    /// 2 GB, whichever is less: no new objects (a client naming a new one
    /// per request filled a disk).
    disk_low: AtomicU64,
    /// Memory: what the node uses, what the machine has left, and the
    /// pressure (`pressure`).
    memory_used: AtomicU64,
    machine_available: AtomicU64,
    pressure: AtomicU64,
    /// WebSocket frames sent, and the flushes that sent them (several
    /// frames for a socket go in one).
    ws_frames: AtomicU64,
    ws_flushes: AtomicU64,
    /// Times the cells' process died and was started again (their own
    /// counts start over then).
    cells_restarts: AtomicU64,
}

/// What the loops share.
pub(crate) struct Shared {
    /// Postgres pools, one per binding (`pg.rs`).
    pg: Option<Arc<crate::pg::Pools>>,
    pub(crate) cfg: Config,
    peers: Vec<(Sender<Msg>, Arc<LoopWaker>)>,
    stats: Stats,
    pub(crate) fleet: Option<FleetShared>,
    /// TLS as loaded, and when its certificate's file last changed.
    tls: Mutex<Option<(Arc<rustls::ServerConfig>, std::time::SystemTime)>>,
    /// The listening socket, while the node takes connections (`None`
    /// while it's full); `listen_gen` counts changes, and every loop
    /// follows (`follow_listener`).
    public: Mutex<Option<std::net::TcpListener>>,
    listen_gen: AtomicU64,
    port: u16,
    /// Loops behind: as many sessions waiting to wake as may be at work.
    behind: AtomicUsize,
    /// Objects this node said yes to taking (`take`), and when: only these
    /// may be claimed (`CLAIM`).
    expecting: Mutex<HashMap<String, Instant>>,
}

/// How long a cell runs before others get a turn: a slice, and the host
/// calls it makes that are done at once.
pub(crate) const SLICE_TIME: Duration = Duration::from_micros(100);

/// Fleet mode: what the loops share.
pub(crate) struct FleetShared {
    pub(crate) cfg: FleetCfg,
    /// This process's boot number, in its heartbeats.
    boot: u64,
    /// Bucket work, done by a pool of threads.
    jobs: Mutex<Sender<Job>>,
    /// The wire to other nodes (mTLS).
    wire: Wire,
    /// This node's peer store (D3), on its own thread.
    peer_store: Mutex<Sender<(own::PeerCall, PeerBack)>>,
    next_id: AtomicU64,
    start: Instant,
    /// When each node was last heard from (its heartbeats).
    heard: Arc<Mutex<HashMap<own::Node, (u64, Instant)>>>,
    /// When loop 0 should look in the alarm index next (ms): the soonest
    /// alarm its last scan saw, or any loop here indexed since, or a retry.
    next_alarm: AtomicI64,
    /// Where pool messages from other nodes go.
    pools: Arc<std::sync::OnceLock<Arc<crate::pg::Pools>>>,
}

enum Job {
    Call { op: own::OpId, call: own::Call, back: usize },
    /// Fetch an object's segments, and its alarm index entries.
    Fetch { obj: own::Obj, act: Act, segs: Vec<String>, image: Option<String>, back: usize },
    /// Write an object's image (write-once), for the next owner to start
    /// from. No answer: without it, the next one reads the long way.
    Image { obj: own::Obj, act: Act, key: String, entry: Vec<u8>, back: usize },
    /// Put or delete one of an object's alarm index keys.
    Index { name: String, op: alarm_keys::Op, back: usize },
    /// The due alarms in the index.
    AlarmScan { back: usize },
}

/// Where a peer store answer goes: back over the wire (connection, frame
/// id), or to a loop on this node (loop, id).
enum PeerBack {
    Wire(usize, u64),
    Loop(usize, u64),
}

/// Loop 0 scans the alarm index when its soonest alarm is due (at most once
/// a second), at once when a peer goes quiet, and at least this often. A
/// LIST is a billed write on R2 and S3: a scan every second on every node,
/// with no alarms at all, was most of the fleet's bucket bill (2026-10-26).
const ALARM_SCAN: Duration = Duration::from_secs(30);

/// A forwarded request with no reply in time gets a 503 (the peer may be
/// frozen), so the client can retry. "In time" is measured per peer, as TCP
/// does it: smoothed round trip + 4x its variation, within these bounds, so a
/// peer across the world gets more time than one in the same rack. The
/// floor leaves room for the owner's own work: a fresh object's start is a
/// few bucket calls first, and a bucket can be an ocean away. (A dead owner
/// is found by its silence, not by this.)
/// (Longer in the tests, as `s3::CONNECT` is.)
const FORWARD_MIN: Duration = Duration::from_secs(if cfg!(test) { 30 } else { 5 });
const FORWARD_MAX: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 30 });
const FORWARD_FIRST: Duration = FORWARD_MIN;

/// Bucket I/O is slow and parallel; these threads do it.
const BUCKET_THREADS: usize = 32;
/// How many times a request may be forwarded between nodes: entry, a
/// spread object's home, its owner (or a move's new node). Counted on the
/// wire (`HOP_SHIFT`), so no path between nodes can loop.
const MAX_HOPS: u8 = 3;
/// A forward's hops so far ride in its frame id's top byte (ids are a
/// counter, far below 2^56, and come back as they went in the reply). A
/// node that doesn't count sends 0 there: one hop, as it meant.
const HOP_SHIFT: u32 = 56;
/// Times a request that never ran is routed again before the client hears 503.
const MAX_NOT_RUN: u8 = 3;
/// While connections pour in, memory is measured every this many.
const ACCEPT_MEASURE: u32 = 64;
/// The longest a loop takes connections in one go before it does the rest
/// of its work (and comes back for more at once). Without it, connections
/// arriving faster than it turned them away kept it in `accept`: it served
/// nobody, and never got to stop listening when full (seen as a slow
/// close() stretched one refusal to a second).
const ACCEPT_SLICE: Duration = Duration::from_millis(5);
/// How long an idle object stays while memory is short (`idle_limit`).
pub(crate) const SQUEEZED_IDLE: Duration = Duration::from_secs(10);
/// The most an event-cell instance may have in flight (open tickets).
pub(crate) const MAX_EV_TICKETS: usize = 10_000;
/// Placement: an object moves only if one node sent it at least this many
/// requests in a window (and two thirds of them), two windows running.
const PLACE_MIN: u32 = 20;
/// The most objects a node takes from others in a window.
const MOVES_IN: u32 = 16;
/// The name a placement offer goes by (`Loop::place`, `Loop::take`).
const TAKE: &str = "_combd/take";
/// The name a "claim it now" goes by, once a move is done (`Effect::Handed`).
const CLAIM: &str = "_combd/claim";
/// The name a "stop what I sent you" goes by (`Loop::stop`): the frame id
/// it had, and its object.
const STOP: &str = "_combd/stop";
/// A claim counts only for an object this node said yes to taking, this
/// long ago at most: a peer can't make it claim whatever it names.
const EXPECT: Duration = Duration::from_secs(300);

/// Which connection a request answers: (slot, generation).
type Who = (usize, u64);

/// Where a request came from, so its answer can go back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// A connection on this loop.
    Local(Who),
    /// A connection on another loop.
    Remote(usize, Who),
    /// An alarm firing (due at `at`), on its `tries`-th retry.
    Alarm { at: i64, tries: u32 },
    /// Fleet mode: a request the decision core started.
    Fleet(own::ReqId),
    /// Fleet mode: a request another node forwarded (connection, frame id,
    /// and the node, once known: placement counts by it).
    Wire(usize, u64, Option<own::Node>),
    /// A WebSocket event: its connection, socket id, and whether it's the
    /// handshake (`WSOPEN`, answered with 101 to accept).
    Socket(Who, u64, bool),
    /// An event cell's callback (on instance N): its answers go by `respond`.
    Ev,
    /// A `call` from another process: the caller's loop, the call's id, and
    /// whether it stops when its time is up (`stop_on_timeout`).
    Call(usize, u64, bool),
    /// A `send`: nobody hears the answer.
    Discard,
    /// An object's beat (`tick_every`): nobody hears the answer either.
    Tick,
    /// What the cells see of a request from a connection, a socket, another
    /// loop or node, or a `call`: the node keeps where it came from.
    Token(u64),
}

/// Requests to stop (`Loop::stop`), by where they came from: a `call`'s
/// loop and id, or a forward's connection and frame id (`true`).
type Stops = HashSet<(bool, usize, u64)>;

impl Origin {
    fn among(&self, all: &Stops) -> bool {
        match *self {
            Origin::Call(l, id, _) => all.contains(&(false, l, id)),
            // (Its node may have been learned since: it doesn't count.)
            Origin::Wire(conn, id, _) => all.contains(&(true, conn, id)),
            _ => false,
        }
    }
}

/// Who a `call`'s answer is for.
enum Asker {
    Cell(CallTo),
    /// An object's durable send (`jobs.rs`), by its id.
    Job(String, u64),
    /// An app's schedules, told to start (`cron.rs`).
    Cron(usize),
    /// A source's object, asked if it's there; and its feed, a message's
    /// answer (`source.rs`).
    Beat(String),
    Source(Arc<crate::source::Feed>, u64),
}

/// The most of a consumer's answer its queue gets.
const ANSWER_MAX: usize = 256 << 10;

/// Between loops.
enum Msg {
    /// Run this request on an object you own.
    Run { origin: Origin, obj: String, req: CellReq },
    /// Here is the answer for one of your connections.
    Reply { who: Who, reply: Reply },
    /// Fleet mode: a bucket call's result.
    Bucket { op: own::OpId, res: own::Res },
    /// Fleet mode: an object's segments, for a restore, and its alarm index entries.
    Fetched { obj: own::Obj, act: Act, data: Result<Vec<Vec<u8>>, String>, index: Vec<String>, image: Option<String> },
    /// An object's image is written.
    Imaged { obj: own::Obj, act: Act, key: String },
    /// Fleet mode: an alarm index call came back.
    Indexed { name: String, op: alarm_keys::Op, ok: bool },
    /// Fleet mode: due alarms from the index: (name, due).
    /// And the soonest alarm still to come, if any.
    AlarmsDue { due: Vec<(String, i64)>, next: Option<i64> },
    /// Fleet mode: another node forwarded us a request.
    WireIn { conn: usize, id: u64, name: String, req: CellReq, from: Option<own::Node> },
    /// Fleet mode: a heartbeat from `node`.
    Heard { node: own::Node },
    /// Fleet mode: the answer to a request we forwarded.
    WireReply { id: u64, reply: Reply },
    /// Fleet mode: the answer to a peer call (`None`: lost).
    PeerReply { id: u64, res: Option<own::PeerRes> },
    /// A WebSocket handshake for an object you own: take the connection.
    Adopt { s: TcpStream, rbuf: Vec<u8>, tls: Option<Box<crate::tls::Tls>>, name: String, path: String, key: String, head: String },
    /// Fleet mode: another node's object sends on a socket we hold.
    WsPush { name: String, sock: u64, op: u8, payload: Vec<u8> },
    /// Fleet mode: a push of ours couldn't reach the socket's node.
    WsLost { name: String, sock: u64 },
    /// A database call is done (the node's: a lease becomes a handle), for
    /// cells started as `inst`.
    DbDone { to: CallTo, done: DbDone, inst: u64 },
    /// A streaming fetch of cells started as `inst` goes on.
    FetchSaid { token: u64, said: Said, inst: u64 },
    /// The cells started again (start `inst`): this loop's new line to them.
    Cells { line: mio::net::UnixStream, inst: u64 },
    /// The answer to a `call` this loop made.
    CallDone { id: u64, reply: Reply },
    /// End what came from these (`Loop::stop`).
    Stop(Stops),
    /// A source of this loop's has something to hand on.
    Source(String),
}

/// What a database call came back with.
enum DbDone {
    Answer(Vec<u8>),
    /// A connection was leased, or why not.
    Pinned(Result<crate::pg::Lease, String>),
}

/// Fleet mode: a request the decision core knows about.
struct FReq {
    origin: Origin,
    name: String,
    cell_req: CellReq,
    hops: u8,
    act: Act,
    /// The answer, held until the core says it's proven, and the WebSocket
    /// sends that wait with it.
    resp: Option<Reply>,
    ws: Vec<WsOut>,
    /// Times it was routed again after "never ran".
    retries: u8,
    /// The object's last commit when it ran: its answer proves that state
    /// (the alarm index lets older keys go then).
    seq: Option<u64>,
    /// Its caller wants it stopped: if it hasn't begun, it never does.
    stopped: bool,
}

struct Conn {
    s: TcpStream,
    /// Bumped each time this slot gets a new connection, so an answer for a
    /// closed connection never reaches the next one in the same slot.
    gen: u64,
    rbuf: Vec<u8>,
    wbuf: Vec<u8>,
    wpos: usize,
    writing: bool,
    close_after: bool,
    /// A request from this connection is running or waiting; the next one waits.
    busy: bool,
    /// Set once the connection asked to be a WebSocket.
    ws: Option<WsConn>,
    /// TLS, ended here: the socket's bytes go through it (`read_all`, `flush`).
    tls: Option<Box<crate::tls::Tls>>,
    /// On the redirect port: every request gets a 301 to HTTPS.
    redirect: bool,
    /// When it was taken, or last answered: its idle time runs from here.
    at: Instant,
    /// The first byte of the request being read, if one is.
    reading: Option<Instant>,
    /// It has had an answer (so it's kept alive, not new).
    served: bool,
    /// The peer stopped sending (it closed, or broke the connection).
    peer_done: bool,
    /// Closing: we've sent all we owe and stopped sending, and read and
    /// drop what still comes, since when (`settle`).
    linger: Option<Instant>,
    /// WebSocket frames are waiting in `wbuf` to go out with the loop's next
    /// flush (`Loop::unsent` has it).
    unsent: bool,
    /// Its request's token, while the cells have it.
    token: Option<u64>,
    /// Its request's bodies are streams.
    flow: Option<Box<Flow>>,
    /// The socket may have more to read, and no event will say so.
    unread: bool,
    /// Closing in the middle of a request: what still comes is the rest of
    /// it, never to be read as another one.
    deaf: bool,
    /// Who's at the other end.
    peer: Option<std::net::IpAddr>,
    /// How the request at work was asked (its answer goes out by it).
    asked: edge::Asked,
    /// Its request is a CPU worker's, or has fetches that stream: a client
    /// that's done sending has hung up, where others are taken to still
    /// listen. A job for nobody would hold a core, and a fetch a server.
    hears: bool,
}

/// A request whose bodies are streams, at its connection.
struct Flow {
    body: BodyIn,
    /// Room at the cells for more of the request's body.
    tx: stream::Tx,
    /// How much of it has come, and the most it may be.
    came: u64,
    max: u64,
    /// The cells were told it's whole.
    ended: bool,
    /// The answer has begun; and how its bytes go.
    started: bool,
    how: Framing,
    /// Of the answer's bytes, those the cells haven't been told went out.
    out: usize,
    /// When a byte last moved, either way.
    at: Instant,
}

enum BodyIn {
    Left(u64),
    Chunked(stream::Chunked),
}

#[derive(Clone, Copy, PartialEq)]
enum Framing {
    Chunked,
    /// To an HTTP/1.0 client: until the connection closes.
    Close,
    /// HEAD, 204, 304: there's no body.
    Nothing,
}

/// A streamed request's head.
struct StreamReq {
    proc: usize,
    req: CellReq,
    body: BodyIn,
    max: u64,
    /// HTTP/1.0; HEAD; `connection: close`; `expect: 100-continue`.
    old: bool,
    head: bool,
    close: bool,
    expect: bool,
}

/// What a streaming connection reads ahead of its cell.
const READ_AHEAD: usize = 64 << 10;

/// A WebSocket. It belongs to an object, but outlives it: an idle object
/// leaves memory (hibernates) while its sockets stay open, and the next
/// message brings it back.
struct WsConn {
    obj: String,
    id: u64,
    key: String,
    dec: crate::ws::Decoder,
    /// The handshake is done (the object answered 101).
    open: bool,
    /// We've sent a close, or it's gone: no more events for the object.
    gone: bool,
    /// Messages handed to the object and not done yet.
    inflight: u32,
}

/// Fleet mode: the node's part of an object it runs (the cells have the
/// object itself).
struct Owned {
    /// The activation it was restored for, its keys in the alarm index,
    /// and a seal held until the index has the alarm it carries.
    act: Act,
    keys: AlarmKeys,
    seal_wait: Option<(Act, Vec<u8>)>,
    /// An image taken at a seal, until the core says to put it. `asked` is
    /// its key, from when the cells were asked for it: the one they say
    /// could be any key of the bucket's, if a cell broke out.
    image: Option<(String, Vec<u8>)>,
    asked: Option<String>,
}

/// A parsed request.
enum Req {
    /// A WebSocket handshake for an object: name, path, `sec-websocket-key`,
    /// headers.
    Upgrade(String, String, String, String),
    /// A WebSocket handshake on a socket process's route: process, path,
    /// `sec-websocket-key`, headers. It starts a session.
    Session(usize, String, String, String),
    /// A worker process's request.
    Cell(usize, CellReq),
    Stream(Box<StreamReq>),
    Object(String, CellReq),
    Stats,
    /// A manifest's routes don't match.
    NotFound,
    /// No route, but the app has static files: them, the path (no query),
    /// `accept-encoding`.
    Static(Arc<crate::statics::Static>, String, String),
    /// The fleet's nodes and their public addresses (for clients choosing
    /// the nearest), and a ping to time a round trip.
    Nodes,
    Ping,
    /// A new object id.
    NewId,
}

/// A UUIDv7 (RFC 9562): 48 bits of Unix ms, then random bits. It sorts by
/// creation time, so ids are handy in logs and listings; bucket keys hash it
/// (`own::obj_id`), so new objects still spread across the bucket instead of
/// piling onto one key range. ponytail: no ordering within one ms.
pub fn uuid_v7() -> String {
    let ms = now_ms() as u64 & 0xffff_ffff_ffff;
    let mut r = [0u8; 10];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut r));
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    b[6..].copy_from_slice(&r);
    b[6] = 0x70 | (b[6] & 0x0f); // version 7
    b[8] = 0x80 | (b[8] & 0x3f); // variant 10
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Any well-formed UUID, lowercased.
fn parse_uuid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let ok = b.len() == 36
        && b.iter().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() });
    ok.then(|| s.to_ascii_lowercase())
}

/// The loop that owns an object.
pub(crate) fn owner(name: &str, threads: usize) -> usize {
    // A session lives on the loop that holds its socket, and its id says which.
    if let Some(sock) = session_sock(name) {
        return ((sock >> 28) & 0xff) as usize % threads;
    }
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    (h % threads as u64) as usize
}

/// A session's socket id, from its name (`<org>/<app>/<process>/~<socket>`).
pub(crate) fn session_sock(name: &str) -> Option<u64> {
    name.rsplit('/').next()?.strip_prefix('~')?.parse().ok()
}

/// One program, the old fixed routes, no manifest.
pub fn serve<E: Engine>(eng: &E, wasm: &[u8], port: u16) {
    let cfg = Config::from_env();
    let app = App::single(wasm, cfg.ev_max);
    let mut link = start_cells(eng, &cfg);
    link.check(&app).unwrap_or_else(|e| panic!("{e}"));
    let ends = std::mem::take(&mut link.ends);
    serve_linked(&Live::new(app), port, cfg, Some(&link), ends);
}

/// The app in `dir`: its manifest, resolved for the local `dev` environment,
/// and its modules. `env`: as that environment of its manifest. Any mistake
/// and nothing starts.
pub fn serve_app<E: Engine>(eng: &E, dir: &std::path::Path, env: Option<&str>, port: u16) {
    serve_apps_in(eng, &[("local".into(), dir.to_path_buf())], env, false, port)
}

/// The same for `combd dev`, which only interprets: a module that's compiled
/// in production runs too, and the log says how.
pub fn dev_app(dir: &std::path::Path, env: Option<&str>, port: u16) {
    serve_apps_in(&crate::interp::Interp { max_pages: 16384 }, &[("local".into(), dir.to_path_buf())], env, true, port)
}

/// Every app under `root`, laid out as `<org>/<app>/` (the org is the
/// tenant: in a fleet it comes from who deployed, here from the folder).
pub fn serve_apps<E: Engine>(eng: &E, root: &std::path::Path, port: u16) {
    let mut apps = vec![];
    let dirs = |d: &std::path::Path| -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(d).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        v.sort();
        v
    };
    for org in dirs(root) {
        for app in dirs(&org) {
            apps.push((org.file_name().unwrap().to_string_lossy().into_owned(), app));
        }
    }
    serve_apps_in(eng, &apps, None, false, port)
}

fn serve_apps_in<E: Engine>(eng: &E, apps: &[(String, std::path::PathBuf)], env: Option<&str>, dev: bool, port: u16) {
    match load_apps_dirs(apps, env, dev) {
        Ok((app, pg)) => {
            let cfg = Config { pg, ..Config::from_env() };
            let mut link = start_cells(eng, &cfg);
            if let Err(e) = link.check(&app) {
                eprintln!("combd     {e}");
                std::process::exit(1);
            }
            let ends = std::mem::take(&mut link.ends);
            serve_linked(&Live::new(app), port, cfg, Some(&link), ends);
        }
        Err(e) => {
            // Any mistake in any app, and nothing starts.
            eprintln!("combd     {e}");
            std::process::exit(1);
        }
    }
}

/// A node serving the apps deployed to its fleet: the catalog says which
/// version of each is live (and its vars), and whenever this node's copy of
/// the catalog moves, it swaps in what changed. Deploys come in through
/// `deploy_bundle` (the admin API), on any node.
pub fn serve_fleet_apps<E: Engine>(eng: &E, port: u16, mut cfg: Config, admin: Option<crate::admin::AdminCfg>) -> Result<(), String> {
    let fc = cfg.fleet.as_ref().ok_or("fleet mode needs a bucket (COMBD_S3)")?;
    let s3 = fc.s3.clone();
    std::fs::create_dir_all(&cfg.data).map_err(|e| e.to_string())?;
    // The storage test first (it makes the bucket too): never serve on one
    // that can't do compare-and-swap.
    s3.check_once(&cfg.data).map_err(|e| format!("the bucket at {} failed the storage test: {e}", s3.host))?;
    let peers: Vec<own::Node> = fc.peers.keys().copied().filter(|&n| n != fc.node).collect();
    let cat = crate::catnode::CatNode::start(Arc::new(s3.clone()), cfg.data.join("catalog.snap"), peers);
    cfg.catalog = Some(cat.clone());
    if !cat.ready(Duration::from_secs(60)) {
        return Err("the catalog didn't catch up within 60 s: is the bucket reachable?".into());
    }
    let master = cfg.master_key.as_deref().map(crate::secrets::Key::load).transpose()?;
    let master = master.as_ref();
    let cache = cfg.data.join("apps");
    let mut known = crate::deploy::Known::new();
    let (state, mut gen) = cat.now();
    let builds = cfg.builds.clone();
    let builds = builds.as_deref();
    // The cells first: they check what's deployed before it goes live.
    let mut link = start_cells(eng, &cfg);
    let ends = std::mem::take(&mut link.ends);
    let link = &link;
    let (first, mut building) = sync_apps(link, builds, &s3, &cache, &mut known, &App::empty(), &state, master)?;
    let live = Live::new(first.unwrap_or_else(App::empty));
    let scratch = cfg.data.join("scratch");
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    std::thread::scope(|sc| {
        let (live, stop) = (&live, cfg.stop.clone());
        if let Some(admin) = admin {
            let (s3, stop, cat, public) = (&s3, cfg.stop.clone(), cat.clone(), cfg.public.clone());
            let scratch = scratch.clone();
            sc.spawn(move || {
                let api = NodeApi { link, builds, public, live, s3, cat, scratch, master, pending: Default::default() };
                if let Err(e) = crate::admin::serve(admin, &api, &stop) {
                    eprintln!("combd     the admin API stopped: {e}");
                }
            });
        }
        let (s3, cat) = (s3.clone(), cat.clone());
        sc.spawn(move || {
            let mut last = Instant::now();
            while !stop.load(Relaxed) {
                // Woken by the catalog when its copy moves (a push, or the
                // slow look at the bucket in case one was missed).
                // Or, while a deploy waits on builds, every 15 s.
                let (state, g) = cat.wait(gen, Duration::from_secs(1));
                if g == gen && !(building && last.elapsed() >= Duration::from_secs(15)) {
                    continue;
                }
                (gen, last) = (g, Instant::now());
                match sync_apps(link, builds, &s3, &cache, &mut known, &live.now(), &state, master) {
                    Ok((next, b)) => {
                        building = b;
                        if let Some(next) = next {
                            live.swap(next);
                        }
                    }
                    Err(e) => eprintln!("combd     deploys: {e} (still serving what's loaded)"),
                }
            }
        });
        serve_linked(live, port, cfg, Some(link), ends);
    });
    Ok(())
}

/// The admin API's work on a node of a fleet.
struct NodeApi<'a> {
    /// The cells: they check a deploy.
    link: &'a cells::Link,
    builds: Option<&'a Builds>,
    /// Every node's public address (`COMBD_PUBLIC_URLS`), to gather stats.
    public: BTreeMap<u32, String>,
    live: &'a Live,
    s3: &'a crate::s3::S3,
    cat: Arc<crate::catnode::CatNode>,
    scratch: std::path::PathBuf,
    master: Option<&'a crate::secrets::Key>,
    /// Deploys waiting for their builds: org, app, the bundle, its version,
    /// the compiled modules, since when, and why it failed if it did.
    /// ponytail: in this node's memory: if it restarts, they're dropped (deploy again).
    pending: std::sync::Mutex<Vec<Pending>>,
}

struct Pending {
    org: String,
    app: String,
    bundle: Vec<u8>,
    version: String,
    compiled: Vec<Vec<u8>>,
    since: Instant,
    failed: Option<String>,
}

/// How long a deploy may wait for its builds.
const BUILD_WAIT: Duration = Duration::from_secs(60 * 60);

impl NodeApi<'_> {
    /// The live version's manifest, if one is live.
    fn manifest(&self, state: &crate::catalog::State, org: &str, app: &str) -> Result<Option<crate::manifest::Manifest>, String> {
        let Some(v) = crate::deploy::live(state, org, app) else { return Ok(None) };
        let dir = self.scratch.join(format!("m-{org}-{app}-{v}"));
        crate::deploy::unpack(&crate::deploy::get_version(self.s3, org, app, &v)?, &dir)?;
        let m = crate::manifest::load_env(&dir, crate::manifest::env_of(app));
        let _ = std::fs::remove_dir_all(&dir);
        m
    }
}

impl crate::admin::Api for NodeApi<'_> {
    fn deploy(&self, org: &str, app: &str, bundle: &[u8]) -> Result<serde_json::Value, String> {
        match deploy_bundle(self.link, self.builds, self.live, &self.cat, self.s3, &self.scratch, self.master, org, app, bundle)? {
            Deployed::Live(v) => Ok(serde_json::json!({ "version": v })),
            Deployed::Building(v, compiled) => {
                let mut p = self.pending.lock().unwrap();
                p.retain(|x| (x.org.as_str(), x.app.as_str()) != (org, app));
                p.push(Pending { org: org.into(), app: app.into(), bundle: bundle.to_vec(), version: v.clone(), compiled, since: Instant::now(), failed: None });
                Ok(serde_json::json!({ "version": v, "building": true }))
            }
        }
    }

    /// Deploys waiting for builds: each tried again; live once it's built.
    fn tick(&self) {
        let waiting: Vec<(String, String, Vec<u8>, Instant)> = self.pending.lock().unwrap().iter().filter(|p| p.failed.is_none()).map(|p| (p.org.clone(), p.app.clone(), p.bundle.clone(), p.since)).collect();
        for (org, app, bundle, since) in waiting {
            let r = deploy_bundle(self.link, self.builds, self.live, &self.cat, self.s3, &self.scratch, self.master, &org, &app, &bundle);
            let mut p = self.pending.lock().unwrap();
            let Some(i) = p.iter().position(|x| x.org == org && x.app == app) else { continue };
            match r {
                Ok(Deployed::Live(_)) => {
                    p.remove(i);
                }
                Ok(Deployed::Building(..)) if since.elapsed() > BUILD_WAIT => p[i].failed = Some(format!("not built in {} minutes", BUILD_WAIT.as_secs() / 60)),
                Ok(Deployed::Building(..)) => {}
                Err(e) => p[i].failed = Some(e),
            }
        }
    }

    #[cfg(feature = "aot-lite")]
    fn build_next(&self, id: &str, pin: &str) -> Result<serde_json::Value, String> {
        let job = crate::builds::next(self.s3, id, pin)?;
        Ok(serde_json::json!({ "job": job.map(|(cpu, m, wasm)| serde_json::json!({ "cpu": cpu, "module": m, "wasm": wasm.iter().map(|b| format!("{b:02x}")).collect::<String>() })) }))
    }

    #[cfg(feature = "aot-lite")]
    fn build_done(&self, d: &serde_json::Value) -> Result<serde_json::Value, String> {
        let s = |k: &str| d[k].as_str().unwrap_or("");
        let so = (d["error"].is_null()).then(|| crate::builds::unhex(s("so")).filter(|so| !so.is_empty()).ok_or("want \"so\" (hex) and \"sig\", or \"error\"")).transpose()?;
        let r = match &so {
            Some(so) => Ok((so.as_slice(), s("sig"))),
            None => Err(s("error")),
        };
        crate::builds::done(self.s3, s("pin"), s("cpu"), s("module"), r).map(|()| serde_json::json!({ "ok": true }))
    }

    fn deploys(&self) -> Result<serde_json::Value, String> {
        let p = self.pending.lock().unwrap();
        let list: Vec<serde_json::Value> = p
            .iter()
            .map(|x| serde_json::json!({ "app": format!("{}/{}", x.org, x.app), "version": x.version, "waiting_s": x.since.elapsed().as_secs(), "failed": x.failed, "builds": compiled_status(self.s3, &x.compiled) }))
            .collect();
        Ok(serde_json::json!({ "pending": list, "builders": builders(self.s3) }))
    }

    fn current(&self, org: &str, app: &str) -> Result<Option<String>, String> {
        Ok(crate::deploy::live(&self.cat.now().0, org, app))
    }

    /// Every node's stats, asked at once (3 s each at most): a node that
    /// doesn't answer says why, and the rest still come.
    fn nodes(&self) -> Result<serde_json::Value, String> {
        if self.public.is_empty() {
            return Err("no nodes to ask: set COMBD_PUBLIC_URLS".into());
        }
        let got: Vec<serde_json::Value> = std::thread::scope(|sc| {
            let asks: Vec<_> = self.public.iter().map(|(&n, url)| (n, url.clone(), sc.spawn(move || crate::admin::get_json(&format!("{}/_combd/stats", url.trim_end_matches('/')))))).collect();
            asks.into_iter()
                .map(|(n, url, t)| match t.join().unwrap_or_else(|_| Err("panicked".into())) {
                    Ok(stats) => serde_json::json!({ "node": n, "url": url, "stats": stats }),
                    Err(e) => serde_json::json!({ "node": n, "url": url, "error": e }),
                })
                .collect()
        });
        Ok(serde_json::json!({ "nodes": got }))
    }

    /// An earlier version, checked again (vars may have changed since).
    fn rollback(&self, org: &str, app: &str, version: &str) -> Result<(), String> {
        let b = crate::deploy::get_version(self.s3, org, app, version)?;
        match deploy_bundle(self.link, self.builds, self.live, &self.cat, self.s3, &self.scratch, self.master, org, app, &b)? {
            Deployed::Live(_) => Ok(()),
            Deployed::Building(..) => Err("that version's builds are gone: deploy it again".into()),
        }
    }

    fn remove(&self, org: &str, app: &str) -> Result<(), String> {
        // `blog#vars` as an app would be blog's vars, gone.
        idents(org, app)?;
        self.cat.submit(&format!("{org}/{app}"), vec![]).map(|_| ())
    }

    /// Set (or, with `null`, unset) vars. With a version live, each is
    /// checked against its declared type, so a bad value never reaches it.
    fn set_vars(&self, org: &str, app: &str, set: std::collections::BTreeMap<String, serde_json::Value>) -> Result<(), String> {
        idents(org, app)?;
        let state = self.cat.now().0;
        let manifest = self.manifest(&state, org, app)?;
        // ponytail: two vars changes at once on two nodes: the later one
        // wins whole (each writes the full set). Merge in the core if needed.
        let mut vars = crate::deploy::vars(&state, org, app);
        for (k, v) in set {
            if v.is_null() {
                vars.remove(&k);
                continue;
            }
            let v = match &manifest {
                Some(m) => m.var_value(&k, v)?,
                None => v,
            };
            vars.insert(k, v);
        }
        self.cat.submit(&format!("{org}/{app}#vars"), serde_json::to_vec(&vars).unwrap()).map(|_| ())
    }

    /// Set (or, with `None`, delete) a secret, sealed before it's written.
    /// With a version live, it must be declared and valid for its type, and
    /// one it requires can't be deleted.
    fn set_secret(&self, org: &str, app: &str, name: &str, value: Option<&[u8]>) -> Result<(), String> {
        use crate::secrets::{key_entry, new_key, open_key, seal, secret_entry, valid_name, MAX_VALUE};
        idents(org, app)?;
        if !valid_name(name) {
            return Err("secret names are a-z, 0-9, -, _ and ., up to 128".into());
        }
        let master = self.master.ok_or("this node has no master key (COMBD_MASTER_KEY_FILE), so it can't take secrets")?;
        let value = value.map(|v| std::str::from_utf8(v).map_err(|_| "a secret is text (UTF-8)")).transpose()?;
        if value.is_some_and(|v| v.len() > MAX_VALUE) {
            return Err(format!("a secret is at most {MAX_VALUE} bytes"));
        }
        let state = self.cat.now().0;
        if let Some(m) = self.manifest(&state, org, app)? {
            m.secret_value(name, value)?;
        }
        let Some(value) = value else { return self.cat.submit(&secret_entry(org, app, name), vec![]).map(|_| ()) };
        let key = match open_key(master, &state, org, app)? {
            Some(k) => k,
            None => {
                let (k, sealed) = new_key(master, org, app);
                match self.cat.submit(&key_entry(org, app), sealed) {
                    Ok(_) => k,
                    // Another node made it first: use theirs.
                    Err(_) => open_key(master, &self.cat.now().0, org, app)?.ok_or("couldn't make the app's data key: try again")?,
                }
            }
        };
        self.cat.submit(&secret_entry(org, app, name), seal(&key, org, app, name, value)).map(|_| ())
    }
}

/// What changed in the catalog since `known`, as a new app (`None`:
/// nothing), and whether a change waits on builds (try again soon: the
/// catalog won't say when they're done).
fn sync_apps(link: &cells::Link, builds: Option<&Builds>, s3: &crate::s3::S3, cache: &std::path::Path, known: &mut crate::deploy::Known, now: &App, state: &crate::catalog::State, master: Option<&crate::secrets::Key>) -> Result<(Option<App>, bool), String> {
    let (changes, gone) = crate::deploy::changes(state, s3, cache, known, master)?;
    if changes.is_empty() && gone.is_empty() {
        return Ok((None, false));
    }
    // Take down what's gone, then each change on its own: one app that
    // won't load is skipped (and tried again next time), not the rest.
    let mut next = now.with_apps(&[], &gone)?;
    link.check(&next)?;
    for g in &gone {
        known.remove(g);
    }
    let (mut errs, mut applied) = (vec![], !gone.is_empty());
    for c in &changes {
        let one = c.env.as_ref().map_err(|e| e.clone()).and_then(|env| load_one(&c.dir, &c.app, env)).and_then(|(m, r)| {
            // Ask for every compiled module's build at once, for every kind
            // of node (a new combd needs them all; loading stops at the first).
            let compiled = compiled_wasms(&m, &c.dir)?;
            let _ = compiled_built(s3, &compiled);
            fetch_builds(builds, &compiled)?;
            let a = crate::app::AppDir { org: &c.org, dir: &c.dir, resolved: &r, app: &m.app, domains: &m.domains };
            let n = next.with_apps(&[a], &[])?;
            link.check(&n).map(|()| n)
        });
        match one {
            Ok(n) => {
                next = n;
                applied = true;
                known.insert((c.org.clone(), c.app.clone()), (c.version.clone(), c.raw.clone()));
            }
            Err(e) => errs.push(format!("{}/{}: {e}", c.org, c.app)),
        }
    }
    if !errs.is_empty() {
        eprintln!("combd     deploys skipped for now: {}", errs.join("; "));
    }
    let building = errs.iter().any(|e| e.contains(crate::engine::BEING_BUILT));
    Ok((applied.then_some(next), building))
}

/// Before a node moves to this binary (`combd-update`): is every compiled
/// module the fleet runs built for it? Missing builds are asked for, so a
/// builder starts on them while the node waits its turn. The apps come from
/// the node's own copy of the catalog (`catalog.snap` in `data`), unpacked
/// in a scratch folder (this runs as root, beside the node's own files).
/// No copy (a new node): nothing to wait for.
#[cfg(feature = "aot-lite")]
pub fn builds_ready(s3: &crate::s3::S3, data: &std::path::Path) -> Result<bool, String> {
    let Some(state) = std::fs::read(data.join("catalog.snap")).ok().and_then(|b| crate::catalog::decode_snap(&b)) else { return Ok(true) };
    let scratch = std::env::temp_dir().join(format!("combd-builds-ready-{}", std::process::id()));
    let wasms = (|| {
        let (changes, _) = crate::deploy::changes(&state, s3, &scratch, &crate::deploy::Known::new(), None)?;
        let mut wasms = vec![];
        for c in &changes {
            let m = crate::manifest::load_env(&c.dir, crate::manifest::env_of(&c.app))?.ok_or(format!("{}/{}: no manifest", c.org, c.app))?;
            wasms.extend(compiled_wasms(&m, &c.dir)?);
        }
        Ok::<_, String>(wasms)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    crate::builds::built_for(s3, &crate::builds::pin_id(combd_aot::PIN), crate::builds::cpu(), &wasms?)
}

/// The bytes of an app's compiled modules.
fn compiled_wasms(m: &crate::manifest::Manifest, dir: &std::path::Path) -> Result<Vec<Vec<u8>>, String> {
    m.modules.iter().filter(|(_, k)| **k == crate::engine::Kind::Compiled).map(|(n, _)| std::fs::read(crate::manifest::module_path(dir, n)).map_err(|e| format!("modules/{n}.wasm: {e}"))).collect()
}

/// App `app`'s manifest in `dir` (`shop@staging`: as that environment),
/// resolved with `env`.
fn load_one(dir: &std::path::Path, app: &str, env: &crate::manifest::EnvValues) -> Result<(crate::manifest::Manifest, crate::manifest::Resolved), String> {
    let m = crate::manifest::load_env(dir, crate::manifest::env_of(app))?.ok_or("no manifest")?;
    if m.app != app {
        return Err(format!("its manifest says it's {:?}, not {app:?}", m.app));
    }
    let r = m.resolve(env)?;
    Ok((m, r))
}

/// Every admin write checks the names it was given, not only deploys: they
/// go into catalog and bucket keys.
fn idents(org: &str, app: &str) -> Result<(), String> {
    if crate::manifest::ident(org) && crate::manifest::app_ident(app) { Ok(()) } else { Err("org and app: lowercase letters, digits, - and _ (and for an environment, app@env)".into()) }
}

/// Deploy `bundle` as `<org>/<app>`: everything is checked first (it loads,
/// its vars resolve), the version goes up, and then the catalog takes it:
/// its write checks the domains again, against the log's head, so two
/// deploys on two nodes can never both claim one. Every node picks it up.
#[allow(clippy::too_many_arguments)]
pub fn deploy_bundle(link: &cells::Link, builds: Option<&Builds>, live: &Live, cat: &crate::catnode::CatNode, s3: &crate::s3::S3, scratch: &std::path::Path, master: Option<&crate::secrets::Key>, org: &str, app: &str, bundle: &[u8]) -> Result<Deployed, String> {
    idents(org, app)?;
    let v = crate::deploy::version_of(bundle);
    let dir = scratch.join(format!("{org}-{app}-{v}"));
    crate::deploy::unpack(bundle, &dir)?;
    // `Ok(None)`: its compiled modules aren't all built yet.
    let checked = (|| {
        let (m, r) = load_one(&dir, app, &crate::deploy::env(&cat.now().0, master, org, app)?)?;
        // A compiled module goes live once it's built for every kind of node.
        let compiled = compiled_wasms(&m, &dir)?;
        if !compiled.is_empty() && !compiled_built(s3, &compiled)? {
            return Ok((None, compiled));
        }
        let a = crate::app::AppDir { org, dir: &dir, resolved: &r, app: &m.app, domains: &m.domains };
        match fetch_builds(builds, &compiled).and_then(|()| live.now().with_apps(&[a], &[])).and_then(|next| link.check(&next)) {
            Ok(_) => Ok((Some(m.domains.clone()), compiled)),
            Err(e) if e.contains(crate::engine::BEING_BUILT) => Ok((None, compiled)),
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_dir_all(&dir);
    let (domains, compiled) = checked.map_err(|e| format!("{org}/{app}: {e}"))?;
    crate::deploy::put_version(s3, org, app, bundle)?;
    let Some(domains) = domains else { return Ok(Deployed::Building(v, compiled)) };
    cat.submit(&format!("{org}/{app}"), crate::deploy::live_value(&v, &domains)).map_err(|e| format!("{org}/{app}: {e}"))?;
    Ok(Deployed::Live(v))
}

/// What a deploy did: it's live, or it waits for its compiled modules'
/// builds (their bytes, to watch them).
pub enum Deployed {
    Live(String),
    Building(String, Vec<Vec<u8>>),
}

/// Built for every kind of node in the fleet (each one missing is asked for).
#[cfg(feature = "aot-lite")]
fn compiled_built(s3: &crate::s3::S3, wasms: &[Vec<u8>]) -> Result<bool, String> {
    crate::builds::all_built(s3, wasms)
}

/// This node's builds of `wasms`, fetched from the bucket and checked, into
/// the folder its engine loads them from: the engine never reads the
/// bucket. One not built yet: the deploy waits (`BEING_BUILT`).
#[cfg(feature = "aot-lite")]
fn fetch_builds(builds: Option<&Builds>, wasms: &[Vec<u8>]) -> Result<(), String> {
    let Some(b) = builds else { return Ok(()) };
    // Built in (or in COMBD_AOT_DIR): no build to fetch.
    for w in wasms.iter().filter(|w| Engine::load(&crate::aot::Aot, w).is_err()) {
        if let crate::builds::Fetch::Building = b.fetch(w)? {
            return Err(format!("module {} {}", crate::builds::module_id(w), crate::engine::BEING_BUILT));
        }
    }
    Ok(())
}

#[cfg(not(feature = "aot-lite"))]
fn fetch_builds(_: Option<&Builds>, _: &[Vec<u8>]) -> Result<(), String> {
    Ok(())
}

/// Without the AOT tier: as built as it'll get (and the load says why not).
#[cfg(not(feature = "aot-lite"))]
fn compiled_built(_: &crate::s3::S3, _: &[Vec<u8>]) -> Result<bool, String> {
    Ok(true)
}

#[cfg(feature = "aot-lite")]
fn compiled_status(s3: &crate::s3::S3, wasms: &[Vec<u8>]) -> Vec<serde_json::Value> {
    crate::builds::status(s3, wasms)
}

#[cfg(not(feature = "aot-lite"))]
fn compiled_status(_: &crate::s3::S3, _: &[Vec<u8>]) -> Vec<serde_json::Value> {
    vec![]
}

#[cfg(feature = "aot-lite")]
fn builders(s3: &crate::s3::S3) -> Vec<serde_json::Value> {
    crate::builds::builders(s3)
}

#[cfg(not(feature = "aot-lite"))]
fn builders(_: &crate::s3::S3) -> Vec<serde_json::Value> {
    vec![]
}

#[cfg(test)]
/// Deploy the app in `dir` (org `org`) onto a running node: checked and
/// loaded in full first, so a bad version never goes live and the old one
/// keeps serving.
pub fn deploy_dir<E: Engine>(eng: &E, live: &Live, org: &str, dir: &std::path::Path) -> Result<(), String> {
    let at = format!("{org}/{}", dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let m = crate::manifest::load(dir).map_err(|e| format!("{at}: {e}"))?.ok_or(format!("{at}: no manifest"))?;
    let r = m.resolve(&crate::manifest::load_dev(dir).map_err(|e| format!("{at}: {e}"))?).map_err(|e| format!("{at}: {e}"))?;
    let a = crate::app::AppDir { org, dir, resolved: &r, app: &m.app, domains: &m.domains };
    let next = live.now().with_apps(&[a], &[])?;
    crate::cells::check(eng, &crate::cells::Progs::new(), &next)?;
    live.swap(next);
    Ok(())
}

#[cfg(test)]
/// One app in `dir` (org `local`), ready to serve.
pub fn load_app<E: Engine>(eng: &E, dir: &std::path::Path) -> Result<(App, Option<crate::pg::PgCfg>), String> {
    load_apps(eng, &[("local".into(), dir.to_path_buf())])
}

/// Apps (org, folder), each from its manifest resolved for the local `dev`
/// environment: their processes and modules, and their pools (named
/// `<org>/<app>/<pool>`).
/// Checked here, as the cells would (`cells::check`).
#[cfg(test)]
pub fn load_apps<E: Engine>(eng: &E, apps: &[(String, std::path::PathBuf)]) -> Result<(App, Option<crate::pg::PgCfg>), String> {
    let (app, pg) = load_apps_dirs(apps, None, false)?;
    crate::cells::check(eng, &crate::cells::Progs::new(), &app)?;
    Ok((app, pg))
}

/// ... unchecked: the cells check them (`cells::Link::check`).
/// `dev`: every module interpreted, whatever it says (only for `dev_app`).
pub(crate) fn load_apps_dirs(apps: &[(String, std::path::PathBuf)], env: Option<&str>, dev: bool) -> Result<(App, Option<crate::pg::PgCfg>), String> {
    let mut loaded = vec![];
    for (org, dir) in apps {
        let at = format!("{org}/{}", dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        let m = crate::manifest::load_env(dir, env).map_err(|e| format!("{at}: {e}"))?.ok_or(format!("{at}: no manifest (combd.toml, combd.yaml, or combd.json)"))?;
        let mut r = m.resolve(&crate::manifest::load_dev(dir).map_err(|e| format!("{at}: {e}"))?).map_err(|e| format!("{at}: the dev environment:\n  {e}"))?;
        for (name, k) in r.modules.iter_mut().filter(|(_, k)| dev && **k == crate::engine::Kind::Compiled) {
            println!("combd     modules/{name}.wasm runs interpreted here, and compiled when it's deployed");
            *k = crate::engine::Kind::Interpreted;
        }
        loaded.push((org.clone(), dir.clone(), m, r));
    }
    let list: Vec<crate::app::AppDir> = loaded.iter().map(|(org, dir, m, r)| crate::app::AppDir { org, dir, resolved: r, app: &m.app, domains: &m.domains }).collect();
    let app = App::from_apps(&list)?;
    let pools: Vec<crate::pg::PoolCfg> = loaded.iter().flat_map(|(org, _, m, r)| crate::pg::PgCfg::from_manifest(r, &format!("{org}/{}", m.app)).map(|c| c.pools).unwrap_or_default()).collect();
    Ok((app, (!pools.is_empty()).then_some(crate::pg::PgCfg { pools })))
}

/// What a node serves right now. A deploy `swap`s in a new `App` (made with
/// `App::with_apps`); each loop picks it up between rounds (within a tick).
pub struct Live {
    now: Mutex<Arc<App>>,
    pub(crate) gen: AtomicU64,
}

impl Live {
    pub fn new(app: App) -> Live {
        Live { now: Mutex::new(Arc::new(app)), gen: AtomicU64::new(0) }
    }

    pub fn now(&self) -> Arc<App> {
        self.now.lock().unwrap().clone()
    }

    pub fn swap(&self, app: App) {
        *self.now.lock().unwrap() = Arc::new(app);
        self.gen.fetch_add(1, Relaxed);
    }
}

/// Serve `app`, fixed: nothing swaps it.
#[cfg(test)]
pub fn serve_with<E: Engine>(eng: &E, app: App, port: u16, cfg: Config) {
    let mut link = start_cells(eng, &cfg);
    link.check(&app).unwrap_or_else(|e| panic!("{e}"));
    let ends = std::mem::take(&mut link.ends);
    serve_linked(&Live::new(app), port, cfg, Some(&link), ends);
}

/// Serve what's `live`, with cells of its own.
#[cfg(test)]
pub fn serve_live<E: Engine>(eng: &E, live: &Live, port: u16, cfg: Config) {
    let mut link = start_cells(eng, &cfg);
    let ends = std::mem::take(&mut link.ends);
    serve_linked(live, port, cfg, Some(&link), ends);
}

/// Start the node's cells (`cells::start`): in a process of their own
/// unless `COMBD_CELLS=threads` (always on threads in tests), told what they
/// need of `cfg`. Once the node serves, `keep_cells` starts them again
/// whenever they die.
fn start_cells<E: Engine>(eng: &E, cfg: &Config) -> cells::Link {
    std::fs::create_dir_all(&cfg.data).unwrap_or_else(|e| panic!("create the data directory {}: {e}", cfg.data.display()));
    let objects = crate::store::objects_dir(&cfg.data).unwrap_or_else(|e| panic!("the objects' folder in {}: {e}", cfg.data.display()));
    let set = cells::Settings { data: objects, threads: cfg.threads, idle: cfg.idle, max_awake: cfg.max_awake, max_objects: cfg.max_objects, cpu_threads: cfg.cpu_threads, environ: cfg.environ.clone(), node: cfg.fleet.as_ref().map(|f| f.node) };
    let start = line::Start { build: if cfg.cells_child { cells::build_id() } else { String::new() }, engine: eng.child(), aot_dir: std::env::var_os("COMBD_AOT_DIR").map(PathBuf::from), set, sync_delay: cfg.sync_delay, lock: cfg.lockdown };
    cells::start(start, cfg.cells_child).unwrap_or_else(|e| panic!("the cells: {e}"))
}

/// Why the line failed: `None` if the cells are just gone (their end
/// closed), else what's odd about it.
fn gone_or(e: &std::io::Error, doing: &str) -> Option<String> {
    (!matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset)).then(|| format!("{doing}: {e}"))
}

/// Keep the cells running: when they die (or a loop finds their line
/// broken, and stops them), start them again, and hand each loop its new
/// line (`Loop::cells_up`). The node keeps its connections, sockets, and
/// what it owns in the fleet; what the cells had in hand got 503
/// (`Loop::cells_down`). Cells that die again soon after they start wait a
/// little longer each time, up to 30 s, so a crash at start doesn't spin.
fn keep_cells(link: &cells::Link, sh: &Shared) {
    let quit = &sh.cfg.stop;
    let (mut wait, mut started) = (Duration::ZERO, Instant::now());
    loop {
        let Some(why) = link.wait(quit) else { return };
        sh.stats.cells_restarts.fetch_add(1, Relaxed);
        wait = if started.elapsed() < Duration::from_secs(30) { (wait * 2).clamp(Duration::from_millis(100), Duration::from_secs(30)) } else { Duration::ZERO };
        eprintln!("combd     the cells' process ended ({why}): starting it again in {wait:?}");
        loop {
            let until = Instant::now() + wait;
            while Instant::now() < until {
                if quit.load(Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            match link.again() {
                Ok((ends, inst)) => {
                    for ((tx, waker), line) in sh.peers.iter().zip(ends) {
                        let _ = tx.send(Msg::Cells { line, inst });
                        let _ = waker.wake();
                    }
                    break;
                }
                Err(e) => {
                    eprintln!("combd     the cells didn't start: {e}");
                    wait = (wait * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
                }
            }
        }
        started = Instant::now();
    }
}

/// Serve what's `live`, on `port`, each loop with its line to the cells
/// (`ends`, from `start_cells`), which `link` keeps running (none: whoever
/// holds the other ends does, as `fuzz-ipc`).
pub(crate) fn serve_linked(live: &Live, port: u16, mut cfg: Config, link: Option<&cells::Link>, ends: Vec<mio::net::UnixStream>) {
    let app = live.now();
    std::fs::create_dir_all(&cfg.data).unwrap_or_else(|e| panic!("create the data directory {}: {e}", cfg.data.display()));
    // Every connection is a file: the limit goes to its ceiling, and the
    // connections stay under three quarters of it (objects' storage files,
    // the wire, and the bucket need the rest), so a full node answers 503
    // instead of running out.
    if let Some(fds) = combd_mem::raise_fd_limit() {
        cfg.max_conns = cfg.max_conns.min(fds * 3 / 4);
        println!("combd     {fds} files open at most: up to {} connections", cfg.max_conns);
    }
    let listener = listen(ANY, port).unwrap_or_else(|e| panic!("listen on :{port}: {e}"));
    // This machine itself, always: its checks get in while the node is full.
    let local = listen(LOOPBACK, port).unwrap_or_else(|e| panic!("listen on 127.0.0.1:{port}: {e}"));
    let redirect = cfg.redirect_port.map(|p| listen(ANY, p).unwrap_or_else(|e| panic!("listen on :{p}: {e}")));
    let tls = cfg.tls.as_ref().map(|(cert, key)| load_tls(cert, key, cfg.tls_pq).unwrap_or_else(|e| panic!("TLS: {e}")));
    let how = if tls.is_some() { "HTTPS" } else { "HTTP" };
    let also = cfg.redirect_port.map_or(String::new(), |p| format!(" (and :{p}, to HTTPS)"));
    println!("combd     listening on :{port} ({how}){also} with {} event loop(s), data in {}", cfg.threads, cfg.data.display());
    let mut polls = vec![];
    let mut peers = vec![];
    let mut inboxes = vec![];
    for _ in 0..cfg.threads {
        let poll = Poll::new().expect("poll");
        let waker = Arc::new(LoopWaker { waker: Waker::new(poll.registry(), WAKER).expect("waker"), pending: AtomicBool::new(false) });
        let (tx, rx) = channel();
        polls.push(poll);
        peers.push((tx, waker));
        inboxes.push(rx);
    }
    let node_ends = ends;
    let fleet = cfg.fleet.take().map(|fc| start_fleet(fc, &peers, cfg.threads, &cfg.data, cfg.catalog.clone()));
    // Always a set of pools (maybe empty): a deploy can add to it. In a
    // fleet with a catalog, each pool is one for the whole fleet.
    let pool_fleet = fleet.as_ref().zip(cfg.catalog.clone()).map(|(f, cat)| crate::pg::PoolFleet { me: f.cfg.node, wire: f.wire.clone(), cat, heard: f.heard.clone(), lease_ms: f.cfg.lease_ms, egress: crate::pg::Egress::from_env() });
    let pools = Arc::new(crate::pg::Pools::start(&cfg.pg.clone().unwrap_or_default(), pool_fleet, cfg.stop.clone()));
    if let Some(f) = &fleet {
        let _ = f.pools.set(pools.clone());
    }
    let pg = Some(pools);
    let sh = Shared {
        pg,
        cfg,
        peers,
        stats: Stats::default(),
        fleet,
        tls: Mutex::new(tls),
        public: Mutex::new(Some(listener)),
        listen_gen: AtomicU64::new(0),
        port,
        behind: AtomicUsize::new(0),
        expecting: Mutex::new(HashMap::new()),
    };
    let sh = &sh;
    std::thread::scope(|sc| {
        if let Some(link) = link {
            sc.spawn(move || keep_cells(link, sh));
            #[cfg(test)]
            sc.spawn(move || {
                while !sh.cfg.stop.load(Relaxed) {
                    if sh.cfg.cells_kill.swap(false, Relaxed) {
                        link.kill(link.inst());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
        for (me, ((poll, inbox), node_end)) in polls.into_iter().zip(inboxes).zip(node_ends).enumerate() {
            let l = sh.public.lock().unwrap().as_ref().unwrap().try_clone().expect("clone listener");
            let local = local.try_clone().expect("clone listener");
            let r = redirect.as_ref().map(|r| r.try_clone().expect("clone listener"));
            let app = app.clone();
            std::thread::Builder::new().name(format!("loop-{me}")).spawn_scoped(sc, move || {
                let mut lp = Loop {
                    app: app.clone(),
                    live,
                    // None yet: the first turn sends the cells all of it.
                    app_gen: u64::MAX,
                    crons: HashMap::new(),
                    crons_seen: None,
                    sources: HashMap::new(),
                    sources_gen: u64::MAX,
                    sources_seen: Instant::now(),
                    cells_progs: 0,
                    sh,
                    me,
                    inbox,
                    poll,
                    conns: vec![],
                    free: vec![],
                    next_gen: 0,
                    core: sh.fleet.as_ref().map(|f| {
                        let mut fleet: Vec<own::Node> = f.cfg.peers.keys().copied().chain([f.cfg.node]).collect();
                        fleet.sort();
                        fleet.dedup();
                        Core::with_lease(f.cfg.node, own::Bugs::default(), f.cfg.lease_ms).replicate(fleet, f.cfg.replicas).uploads(f.cfg.upload_ms, f.cfg.upload_bytes).read_lease(if f.cfg.read_lease { f.cfg.lease_ms / 2 } else { 0 })
                    }),
                    freqs: HashMap::new(),
                    owned: HashMap::new(),
                    restore_index: HashMap::new(),
                    anchored: Default::default(),
                    next_req: 0,
                    names: HashMap::new(),
                    wire_out: HashMap::new(),
                    peer_out: HashMap::new(),
                    rtt: HashMap::new(),
                    alarm_fire: HashMap::new(),
                    last_scan: Instant::now(),
                    quiet: Vec::new(),
                    last_tick: Instant::now(),
                    local_socks: HashMap::new(),
                    last_tls_check: Instant::now(),
                    last_conn_check: Instant::now(),
                    unsent: vec![],
                    last_accept_warning: Instant::now(),
                    next_sock: 0,
                    boot: {
                        let mut b = [0u8; 8];
                        let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
                        u64::from_le_bytes(b) ^ now_ms() as u64
                    },
                    traffic: HashMap::new(),
                    picks: HashMap::new(),
                    asks: HashMap::new(),
                    last_place: Instant::now(),
                    taken: 0,
                    restoring: 0,
                    restores: VecDeque::new(),
                    pg_handles: HashMap::new(),
                    fetching: HashMap::new(),
                    fetches: HashMap::new(),
                    next_handle: 0,
                    calls: HashMap::new(),
                    next_call: 0,
                    tokens: HashMap::new(),
                    next_token: 0,
                    public: None,
                    listen_gen: 0,
                    listen_changed: Instant::now(),
                    cells_behind: false,
                    health: (0, false),
                    stats_waiting: vec![],
                    last_sweep: Instant::now(),
                    line: Some(line::End::new(node_end, line::MAX_UP)),
                    line_writable: false,
                    link,
                    inst: 0,
                    drops: vec![],
                };
                if let Err(e) = lp.run(TcpListener::from_std(l), TcpListener::from_std(local), r.map(TcpListener::from_std)) {
                    eprintln!("event loop stopped: {e}");
                }
            }).expect("loop thread");
        }
    });
}

/// One event loop: the node's side (connections, routing, the fleet, the
/// bucket), and its cells (`CellLoop`), which it hands work to over the
/// line (`line.rs`).
struct Loop<'a> {
    /// The app as of the last round; `live` has the newest.
    app: Arc<App>,
    live: &'a Live,
    app_gen: u64,
    /// The apps' schedules (their process, `cron::PROC`) told to start: when
    /// to say it again, `None` once one took it. Loop 0's.
    crons: HashMap<usize, Option<Instant>>,
    crons_seen: Option<Instant>,
    /// The apps' sources (`source.rs`), by their object, if this loop would
    /// run it; as of which app; and when they were last looked at.
    sources: HashMap<String, crate::source::Source>,
    sources_gen: u64,
    sources_seen: Instant,
    sh: &'a Shared,
    me: usize,
    inbox: Receiver<Msg>,
    poll: Poll,
    conns: Vec<Option<Conn>>,
    free: Vec<usize>,
    next_gen: u64,
    /// This loop's copy of the listening socket (`Shared::public`), the
    /// change it follows, and (loop 0) when listening last changed.
    public: Option<TcpListener>,
    listen_gen: u64,
    listen_changed: Instant,
    cells_behind: bool,
    // Fleet mode only.
    core: Option<Core>,
    owned: HashMap<String, Owned>,
    /// Restores the cells are doing: what the bucket listed of each one's
    /// alarm keys.
    restore_index: HashMap<(String, Act), (Vec<String>, Option<String>)>,
    /// Objects the cells say hold a database session or have a beat
    /// (`Up::Anchor`); and, the cells', what they've said.
    anchored: std::collections::HashSet<String>,
    freqs: HashMap<own::ReqId, FReq>,
    next_req: own::ReqId,
    /// Object ids back to names.
    names: HashMap<own::Obj, String>,
    /// Requests we forwarded: frame id -> where the answer goes, the node, when
    /// it was sent, and when it gives up.
    /// Forwards waiting for the owner: (origin, owner, sent, limit, object).
    wire_out: HashMap<u64, (Origin, own::Node, Instant, Duration, String)>,
    /// Peer calls out: frame id -> the core's op, the node, when sent, and
    /// when it gives up.
    peer_out: HashMap<u64, (own::OpId, own::Node, Instant, Duration)>,
    /// Each peer's round trip: (smoothed, variation), in seconds.
    rtt: HashMap<own::Node, (f64, f64)>,
    /// Alarms loop 0 fired from the index: name -> (due, tries, not again before).
    alarm_fire: HashMap<String, (i64, u32, i64)>,
    last_scan: Instant,
    /// Peers not heard from for a lease, at loop 0's last tick.
    quiet: Vec<own::Node>,
    last_tick: Instant,
    /// WebSocket connections this loop holds: socket id -> connection. They
    /// stay while their object is out of memory, or runs on another node.
    local_socks: HashMap<u64, Who>,
    /// When loop 0 last looked at the certificate's file, and this loop at
    /// its connections' timeouts.
    last_tls_check: Instant,
    last_conn_check: Instant,
    /// Connections with WebSocket frames written but not sent yet: they go
    /// out together, before the loop next waits.
    unsent: Vec<usize>,
    last_accept_warning: Instant,
    next_sock: u64,
    /// Random bits for socket ids, so a restart never reuses one.
    boot: u64,
    /// Placement (`place`): per object run here, its requests by the node
    /// they came in through, this window; last window's pick per object;
    /// offers out (wire id -> the object and the node); when this window
    /// began; and (`take`) how many objects we said yes to in it.
    traffic: HashMap<String, BTreeMap<own::Node, u32>>,
    picks: HashMap<String, own::Node>,
    asks: HashMap<u64, (String, own::Node)>,
    last_place: Instant,
    taken: u32,
    /// Restores out (`Config::restores_at_once`), and those waiting.
    restoring: usize,
    restores: VecDeque<Job>,
    /// The node's: leased connections, by handle.
    pg_handles: HashMap<u64, crate::pg::Lease>,
    /// The cells' fetches at work, by who waits for each.
    fetching: HashMap<CallTo, crate::fetch::Held>,
    /// Those that stream, by their id.
    fetches: HashMap<u64, crate::fetch::Held>,
    next_handle: u64,
    /// `call`s out: id -> who waits, when it gives up, and whether that
    /// stops the CPU worker's job it asked for (`stop_on_timeout`).
    calls: HashMap<u64, (Asker, Instant, bool)>,
    next_call: u64,
    /// The node's: where each request it handed the cells came from.
    tokens: HashMap<u64, Origin>,
    next_token: u64,
    /// The health the cells were last told (`Down::Health`).
    health: (u64, bool),
    /// Stats pages waiting for the cells' counts.
    stats_waiting: Vec<Who>,
    /// How many of the app's programs the cells have (`Down::Deploy`).
    cells_progs: usize,
    /// When the node last swept (`sweep_node`).
    last_sweep: Instant,
    /// The line to this loop's cells (none while they start again), and
    /// whether it waits to be writable.
    line: Option<line::End>,
    line_writable: bool,
    /// What keeps the cells running, and which start of them the line is
    /// to (`cells::Link::inst`).
    link: Option<&'a cells::Link>,
    inst: u64,
    /// Objects let go while the cells were down: their files go once
    /// they're back.
    drops: Vec<String>,
}

/// Fleet mode: check the bucket, then start the bucket pool and the wire.
/// Never two nodes with one id: they'd fight over everything it owns. So
/// before a node serves, it asks every peer when it last heard this id, and
/// from which process (`boot`). Heard lately from another process: someone
/// else has the id, or this node's last process only just died. Wait for it
/// to go quiet (a restart takes up to a lease longer); still heard after
/// three leases, it's a live duplicate: don't start. A peer that hasn't
/// answered hasn't said the id is free: it's free once half of them say so,
/// or nobody has said a thing for a lease (they're down, or starting too).
/// ponytail: the check's own short-lived wire stays (one thread, idle).
pub fn node_id_free(fc: &FleetCfg, boot: u64) -> Result<(), String> {
    let peers: Vec<own::Node> = fc.peers.keys().copied().filter(|&n| n != fc.node).collect();
    if peers.is_empty() {
        return Ok(());
    }
    struct Ask(Mutex<Sender<(u64, Reply)>>);
    impl wire::Sink for Ask {
        fn forward(&self, _: usize, _: u64, _: String, _: CellReq, _: Option<own::Node>) {}
        fn reply(&self, _: usize, id: u64, reply: Reply) {
            let _ = self.0.lock().unwrap().send((id, reply));
        }
        fn peer(&self, _: usize, _: u64, _: own::PeerCall) {}
        fn peer_reply(&self, _: usize, _: u64, _: Option<own::PeerRes>) {}
        fn ws_push(&self, _: String, _: u64, _: u8, _: Vec<u8>) {}
        fn ws_lost(&self, _: String, _: u64) {}
        fn catalog(&self, _: u64, _: Vec<u8>) {}
        fn heartbeat(&self, _: own::Node, _: u64) {}
        fn pool(&self, _: Vec<u8>) {}
    }
    let tls = match (&fc.wire_certs, fc.insecure) {
        (Some(dir), _) => Some(wire::load_tls(dir, fc.node)?),
        (None, true) => None,
        (None, false) => return Err("the wire needs certificates (COMBD_WIRE_CERTS) or COMBD_WIRE_INSECURE=1".into()),
    };
    let (tx, rx) = channel();
    let w = wire::start(0, fc.peers.clone(), tls, Ask(Mutex::new(tx))).map_err(|e| format!("the wire: {e}"))?;
    let t = Instant::now();
    let mut asked: HashMap<u64, own::Node> = HashMap::new();
    // Each peer's last word: until when the id is another's (`None`: free).
    // It holds until then, though the peer says no more.
    let mut said: HashMap<own::Node, Option<Instant>> = HashMap::new();
    let lease = Duration::from_millis(fc.lease_ms);
    loop {
        for &p in &peers {
            // (An id of its own each time: the wire answers each once.)
            let id = rand_u64();
            asked.insert(id, p);
            w.send(p, Frame::Forward { id, name: "_combd/node".into(), req: fc.node.to_string().into() }, 0);
        }
        let deadline = Instant::now() + Duration::from_millis((fc.lease_ms / 3).max(200));
        while let Ok((id, Reply { status: 200, body, .. })) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let ago = v["ms"].as_u64().filter(|&ms| ms < fc.lease_ms && v["boot"].as_u64().is_some_and(|b| b != boot));
            let Some(&p) = asked.get(&id) else { continue };
            said.insert(p, ago.map(|ms| Instant::now() + lease - Duration::from_millis(ms)));
        }
        let busy = said.values().flatten().any(|&until| until > Instant::now());
        if !busy && (said.len() * 2 >= peers.len() || t.elapsed() >= lease) {
            return Ok(());
        }
        if t.elapsed() > lease * 3 {
            return Err(format!("node id {} is already in use by a running node: give this one another COMBD_NODE", fc.node));
        }
        if busy {
            std::thread::sleep(lease / 3);
        }
    }
}

fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    u64::from_le_bytes(b)
}

fn start_fleet(fc: FleetCfg, loops: &[(Sender<Msg>, Arc<LoopWaker>)], threads: usize, data: &std::path::Path, catalog: Option<Arc<crate::catnode::CatNode>>) -> FleetShared {
    // The startup storage test: never serve on a bucket that can't do CAS.
    if let Err(e) = fc.s3.check_once(data) {
        eprintln!("combd     the bucket at {} failed the storage test: {e}", fc.s3.host);
        crate::fleet::stop_node();
    }
    println!("combd     node {} in a fleet, bucket {} passed the storage test", fc.node, fc.s3.host);
    let boot = wire::boot_number(rand_u64());
    if let Err(e) = node_id_free(&fc, boot) {
        eprintln!("combd     {e}");
        crate::fleet::stop_node();
    }
    let (tx, rx) = channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..BUCKET_THREADS {
        let (rx, loops, s3) = (rx.clone(), loops.to_vec(), fc.s3.clone());
        std::thread::Builder::new().name("bucket".into()).spawn(move || loop {
            let Ok(job) = rx.lock().unwrap().recv() else { return };
            let (back, msg) = match job {
                Job::Call { op, call, back } => (back, Msg::Bucket { op, res: crate::fleet::run_call(&s3, &call) }),
                Job::Fetch { obj, act, segs, image, back } => {
                    // Without its alarm keys it can't delete a stale one, which
                    // would fire every second while the object stays here.
                    let (data, index) = match s3.list(&alarm_keys::prefix(obj)) {
                        Ok(index) => (crate::fleet::fetch(&s3, &segs), index),
                        Err(e) => (Err(format!("its alarm keys: {e}")), vec![]),
                    };
                    (back, Msg::Fetched { obj, act, data, index, image })
                }
                Job::Image { obj, act, key, entry, back } => match s3.put(&key, &own::frame(&[entry]), &crate::s3::Cond::IfAbsent) {
                    Ok(Ok(_)) => (back, Msg::Imaged { obj, act, key }),
                    Ok(Err(_)) => {
                        eprintln!("{key}: an image is there already");
                        continue;
                    }
                    Err(e) => {
                        eprintln!("{key}: image not written: {e}");
                        continue;
                    }
                },
                Job::Index { name, op, back } => {
                    let ok = match &op {
                        alarm_keys::Op::Put(k) => s3.put(k, name.as_bytes(), &crate::s3::Cond::Any).is_ok(),
                        alarm_keys::Op::Delete(k) => s3.delete(k).is_ok(),
                    };
                    (back, Msg::Indexed { name, op, ok })
                }
                Job::AlarmScan { back } => {
                    let now = now_ms();
                    let all: Vec<(String, i64)> = s3.list("alarm/").unwrap_or_default().into_iter().filter_map(|k| Some((alarm_keys::due(&k)?, k)).map(|(at, k)| (k, at))).collect();
                    let next = all.iter().map(|&(_, at)| at).filter(|&at| at > now).min();
                    let due = all
                        .into_iter()
                        .filter(|&(_, at)| at <= now)
                        .filter_map(|(k, at)| Some((String::from_utf8(s3.get(&k).ok()??.0).ok()?, at)))
                        .collect();
                    (back, Msg::AlarmsDue { due, next })
                }
            };
            let (tx, waker) = &loops[back];
            let _ = tx.send(msg);
            let _ = waker.wake();
        }).expect("bucket thread");
    }
    // The wire: mTLS between nodes, unless plain TCP is asked for.
    let tls = match &fc.wire_certs {
        Some(dir) => match wire::load_tls(dir, fc.node) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("combd     can't load the wire certificates from {}: {e}", dir.display());
                crate::fleet::stop_node();
            }
        },
        None if fc.insecure => {
            eprintln!("combd     WARNING: the wire is plain TCP (COMBD_WIRE_INSECURE=1)");
            None
        }
        None => {
            eprintln!("combd     set COMBD_WIRE_CERTS (see `combd wire-certs`), or COMBD_WIRE_INSECURE=1 for plain TCP");
            crate::fleet::stop_node();
        }
    };
    // The peer store first: the wire hands it calls as soon as it's up. If
    // this node has run before (its lease is in the bucket; if we can't
    // tell, assume so) but its store is gone, the disk was lost: the store
    // comes back wiped (see `own::PeerStore`). Write the lease now, before
    // serving anything, so a node that served always has one.
    let lease = fc.s3.get(&own::lease_key(fc.node));
    let ran_before = !matches!(lease, Ok(None));
    let cur = match &lease {
        Ok(Some((b, _))) => std::str::from_utf8(b).ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
        _ => 0,
    };
    if let Err(e) = fc.s3.put(&own::lease_key(fc.node), (cur + 1).to_string().as_bytes(), &crate::s3::Cond::Any) {
        eprintln!("combd     can't write this node's lease: {e}");
        crate::fleet::stop_node();
    }
    let mut disk = DiskPeers::open(&data.join("peers"), ran_before).unwrap_or_else(|e| {
        eprintln!("combd     can't open the peer store: {e}");
        crate::fleet::stop_node();
    });
    // Read leases: half a lease, so a takeover waits at most that much more.
    disk.promise(fc.lease_ms / 2);
    let (ptx, prx) = channel();
    let heard: Arc<Mutex<HashMap<own::Node, (u64, Instant)>>> = Arc::default();
    let wire_cell: Arc<std::sync::OnceLock<Wire>> = Arc::default();
    let pools: Arc<std::sync::OnceLock<Arc<crate::pg::Pools>>> = Arc::default();
    let sink = LoopSink { loops: loops.to_vec(), threads, peer_store: ptx.clone(), catalog: catalog.clone(), heard: heard.clone(), wire: wire_cell.clone(), pools: pools.clone() };
    let wire = wire::start(fc.wire_port, fc.peers.clone(), tls, sink).expect("start the wire");
    // The catalog started first (deploys are read before serving); now it
    // can push.
    if let Some(c) = &catalog {
        let _ = c.wire.set(wire.clone());
    }
    let _ = wire_cell.set(wire.clone());
    // Heartbeats go from loop 0's own tick (`heartbeat`), not a thread of
    // their own: if the event loops stop or stall, so do the heartbeats, and
    // the other nodes take over. (A thread of its own kept a stopped node
    // "alive" forever.)
    // A store that lost its disk came back now, by the bucket's clock (the
    // lease just written): a record written later than that began an epoch
    // it saw whole. Two seconds to spare, for a bucket whose servers' clocks
    // differ a little; closer than that, it can't speak for the epoch (its
    // owner reseats).
    let back = if disk.store.wiped { fc.s3.get_modified(&own::lease_key(fc.node)).ok().flatten().and_then(|(_, m)| m) } else { None };
    let (w, ls, s3) = (wire.clone(), loops.to_vec(), fc.s3.clone());
    let learn = move |obj| match s3.get(&own::own_key(obj)) {
        Ok(Some((b, _))) => match own::Val::decode(&own::own_key(obj), &b) {
            Some(own::Val::Rec(r)) => match back {
                Some(back) => own::born_of(obj, r.epoch, |k| match s3.get_modified(k) {
                    Ok(Some((_, m))) => Ok(Some(m.is_some_and(|m| m > back + 2))),
                    Ok(None) => Ok(None),
                    Err(_) => Err(()),
                })
                .map(|born| (r.epoch, born)),
                None => Some((r.epoch, r.epoch)),
            },
            _ => None,
        },
        Ok(None) => Some((0, 0)),
        Err(_) => None,
    };
    crate::fleet::serve_peers(disk, prx, learn, move |back, res| match back {
        // No answer (the bucket was out of reach): the caller times out.
        PeerBack::Wire(conn, id) => {
            if let Some(res) = res {
                w.reply(conn, Frame::PeerReply { id, res });
            }
        }
        PeerBack::Loop(lp, id) => {
            let (tx, waker) = &ls[lp];
            let _ = tx.send(Msg::PeerReply { id, res });
            let _ = waker.wake();
        }
    });
    if fc.replicas > 0 {
        println!("combd     D3: {} peers per object", fc.replicas);
    }
    FleetShared {
        cfg: fc,
        boot,
        jobs: Mutex::new(tx),
        wire,
        peer_store: Mutex::new(ptx),
        next_id: AtomicU64::new(1),
        start: Instant::now(),
        heard,
        next_alarm: AtomicI64::new(i64::MAX),
        pools,
    }
}

impl Loop<'_> {
    fn run(&mut self, mut listener: TcpListener, mut local: TcpListener, mut redirect: Option<TcpListener>) -> std::io::Result<()> {
        let mut events = Events::with_capacity(1024);
        self.poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;
        self.public = Some(listener);
        self.poll.registry().register(&mut local, LOCAL, Interest::READABLE)?;
        if let Some(r) = redirect.as_mut() {
            self.poll.registry().register(r, REDIRECT, Interest::READABLE)?;
        }
        self.ensure_pools();
        if let Some(line) = self.line.as_mut() {
            self.poll.registry().register(&mut line.s, LINE, Interest::READABLE)?;
        }
        let mut touched: Vec<usize> = vec![];
        // Listeners whose last accept stopped at its slice: more may be waiting.
        let mut more: Vec<Token> = vec![];
        while !self.sh.cfg.stop.load(Relaxed) {
            self.flush_unsent()?;
            self.pick_up_app();
            self.flush_line()?;
            let timeout = if more.is_empty() { TICK } else { Duration::ZERO };
            // A signal (SIGCONT after a freeze, say) interrupts the wait: just
            // wait again. Treating it as an error stopped the loop for good.
            match self.poll.poll(&mut events, Some(timeout)) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                r => r?,
            }
            touched.clear();
            let again = std::mem::take(&mut more);
            for (token, ev) in again.into_iter().map(|t| (t, None)).chain(events.iter().map(|ev| (ev.token(), Some(ev)))) {
                let stopped = match token {
                    LISTENER => match self.public.take() {
                        Some(mut l) => {
                            let r = self.accept(&mut l, false);
                            self.public = Some(l);
                            r?
                        }
                        None => false,
                    },
                    LOCAL => self.accept(&mut local, false)?,
                    REDIRECT => self.accept(redirect.as_mut().unwrap(), true)?,
                    _ => false,
                };
                if stopped && !more.contains(&token) {
                    more.push(token);
                }
                match token {
                    LISTENER | LOCAL | REDIRECT => {}
                    LINE => self.read_line(ev.is_some_and(|e| e.is_read_closed()))?,
                    WAKER => {
                        // Before the inbox, so a message sent while it's read
                        // wakes the loop again (and an Acquire: what was sent
                        // before the waker's flag was set is seen).
                        self.sh.peers[self.me].1.pending.swap(false, std::sync::atomic::Ordering::AcqRel);
                        self.read_inbox()?
                    }
                    Token(id) => {
                        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { continue };
                        if c.linger.is_some() {
                            c.peer_done |= drop_reads(&mut c.s);
                        } else if c.flow.is_some() {
                            c.unread |= ev.is_some_and(|e| e.is_readable());
                        } else if ev.is_some_and(|e| e.is_readable()) && read_all(c, &self.sh.cfg.limits, &self.sh.stats) {
                            // The peer is done sending (or past a limit): answer
                            // what's buffered, then close.
                            c.close_after = true;
                        }
                        touched.push(id);
                    }
                }
            }
            // Start the next request on every connection that has one ready.
            for &id in &touched {
                self.flow_in(id);
                self.start_next(id)?;
                self.settle(id)?;
            }
            if self.core.is_some() {
                let late: Vec<u64> = self.wire_out.iter().filter(|(_, (_, _, t, limit, _))| t.elapsed() >= *limit).map(|(id, _)| *id).collect();
                for id in late {
                    // Its caller hears 503 now, so this is its time up too.
                    // ponytail: not where it came through a node between
                    // (`Wire`): that one doesn't know what the caller asked.
                    if let Some((Origin::Call(l, c, true), ..)) = self.wire_out.get(&id) {
                        self.stop(&Stops::from([(false, *l, *c)]));
                    }
                    let (origin, node, _, limit, name) = self.wire_out.remove(&id).unwrap();
                    eprintln!("object {name:?}: forwarded to node {node}, no answer in {limit:?}");
                    self.deliver(origin, Reply::new(503, "{\"error\":\"owner didn't answer\"}"))?;
                }
                let late: Vec<u64> = self.peer_out.iter().filter(|(_, (_, _, t, limit))| t.elapsed() >= *limit).map(|(id, _)| *id).collect();
                for id in late {
                    let (op, ..) = self.peer_out.remove(&id).unwrap();
                    self.core_on(own::Event::Reply { op, res: own::Res::Lost });
                }
                // Every loop ticks its core (to retry quiet peers); only
                // loop 0 sends the node's heartbeats.
                let renew = self.sh.fleet.as_ref().map_or(own::RENEW_MS, |f| f.cfg.lease_ms / 3);
                if self.last_tick.elapsed() >= Duration::from_millis(renew) {
                    self.last_tick = Instant::now();
                    if self.me == 0 {
                        self.heartbeat();
                        let quiet = self.quiet_peers();
                        let fresh = quiet.iter().any(|n| !self.quiet.contains(n));
                        self.quiet = quiet;
                        let next = &self.sh.fleet.as_ref().unwrap().next_alarm;
                        let due = now_ms() >= next.load(Relaxed) && self.last_scan.elapsed() >= Duration::from_secs(1);
                        if fresh || due || self.last_scan.elapsed() >= ALARM_SCAN {
                            self.last_scan = Instant::now();
                            // Anything indexed from here on lowers it again; anything
                            // indexed before is in the listing.
                            next.store(i64::MAX, Relaxed);
                            self.job(Job::AlarmScan { back: 0 });
                        }
                    }
                    self.core_on(own::Event::Tick);
                }
            }
            if self.last_sweep.elapsed() >= TICK {
                self.last_sweep = Instant::now();
                self.sh.cfg.fetch.sweep();
                self.sweep_node();
                if self.core.is_some() {
                    self.place_due();
                }
            }
            self.calls_due();
            self.cron_start();
            self.source_tick();
            self.flush_line()?;
        }
        Ok(())
    }

    /// Send the cells what's queued; what the socket doesn't take goes when
    /// it's writable again.
    fn flush_line(&mut self) -> std::io::Result<()> {
        let Some(line) = self.line.as_mut() else { return Ok(()) };
        if let Err(e) = line.flush() {
            return self.cells_down(gone_or(&e, "sending to them").as_deref());
        }
        if line.pending() != self.line_writable {
            self.line_writable = line.pending();
            let interest = if self.line_writable { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            self.poll.registry().reregister(&mut line.s, LINE, interest)?;
        }
        Ok(())
    }

    /// What the cells sent: first all of it, even from cells that just
    /// died. Gone, or broken (what doesn't decode, or more than they may
    /// send), they're stopped and started again (`cells_down`).
    fn read_line(&mut self, closed: bool) -> std::io::Result<()> {
        self.flush_line()?;
        let Some(line) = self.line.as_mut() else { return Ok(()) };
        let open = match line.fill(closed) {
            Ok(open) => open,
            Err(e) => return self.cells_down(gone_or(&e, "reading from them").as_deref()),
        };
        let whole = match line.take_whole() {
            Ok(w) => w,
            Err(e) => return self.cells_down(Some(&e.to_string())),
        };
        // An answer for a connection here goes from the line's bytes into
        // the connection's; the rest are decoded.
        for m in line::frames(&whole) {
            match Up::answer(m) {
                Some((token, status, body)) => match self.tokens.remove(&token) {
                    Some(Origin::Local(who)) => self.reply_local(who, status, body)?,
                    Some(origin) => self.deliver(origin, Reply::unpack_checked(status, body))?,
                    None => {}
                },
                None => match Up::decode(m) {
                    Some(up) => self.on_up(up)?,
                    None => return self.cells_down(Some("a message that doesn't decode")),
                },
            }
            if self.line.is_none() {
                return Ok(());
            }
        }
        if let Some(line) = self.line.as_mut() {
            line.recycle(whole);
        }
        if !open {
            return self.cells_down(None);
        }
        Ok(())
    }

    /// The node sends to the cells (or, while they start again, answers
    /// for them: `no_cells`).
    fn down(&mut self, m: Down) {
        match self.line.as_mut() {
            Some(line) => line.send(|b| m.encode(b)),
            None => self.no_cells(m),
        }
    }

    /// What was for the cells, while there are none: a request gets 503, a
    /// restore fails, a file to drop waits, the stats page has only the
    /// node's counts, and the rest (what they'd hold, or have as news) is
    /// nothing to cells that start empty.
    fn no_cells(&mut self, m: Down) {
        match m {
            Down::Run { origin: Origin::Token(t), .. } | Down::Worker { origin: Origin::Token(t), .. } => {
                if let Some(origin) = self.tokens.remove(&t) {
                    let _ = self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}"));
                }
            }
            Down::Restore { name, act, .. } => self.restored(name, act, None, None),
            Down::Drop { name } => self.drops.push(name),
            // The node's own counts, and none of theirs.
            Down::Stats => {
                for who in std::mem::take(&mut self.stats_waiting) {
                    let body = self.stats_page(&cells::Counts::default());
                    let _ = self.deliver(Origin::Local(who), Reply::new(200, body));
                }
            }
            _ => {}
        }
    }

    /// The cells are gone (their process died: `broken` is `None`), or this
    /// loop found them broken, and has them stopped. What they had in hand
    /// fails: each request gets 503, their database handles and `call`s
    /// are let go, a session (its state was theirs) closes its socket, and
    /// in a fleet the core gives up every object they held
    /// (`own::Event::Lost`), to claim it again from the bucket and the
    /// peers. Until `keep_cells` brings them back (`cells_up`), what needs
    /// them gets 503.
    fn cells_down(&mut self, broken: Option<&str>) -> std::io::Result<()> {
        let Some(mut line) = self.line.take() else { return Ok(()) };
        let _ = self.poll.registry().deregister(&mut line.s);
        drop(line);
        self.line_writable = false;
        if let Some(why) = broken {
            eprintln!("combd     loop {}: the cells are broken ({why}): stopping them", self.me);
        }
        if let Some(link) = self.link {
            link.kill(self.inst);
        }
        for (_, origin) in std::mem::take(&mut self.tokens) {
            self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}"))?;
        }
        self.no_cells(Down::Stats);
        // (A source's are the node's own: they're still answered.)
        self.calls.retain(|_, (to, ..)| matches!(to, Asker::Beat(_) | Asker::Source(..)));
        for (_, lease) in self.pg_handles.drain() {
            lease.release();
        }
        self.fetching.clear();
        self.fetches.clear();
        if std::mem::take(&mut self.cells_behind) {
            self.sh.behind.fetch_sub(1, Relaxed);
        }
        self.anchored.clear();
        let app = &self.app;
        let session = |name: &str| session_sock(name).is_some() && app.proc_of(name).is_some_and(|p| p.socket);
        let sessions: Vec<(String, u64)> = self.local_socks.iter().filter_map(|(&sock, &who)| self.conns.get(who.0)?.as_ref().filter(|c| c.gen == who.1)?.ws.as_ref().filter(|w| session(&w.obj)).map(|w| (w.obj.clone(), sock))).collect();
        for (name, sock) in sessions {
            self.ws_frame(&name, sock, 8, &crate::ws::encode(8, &crate::ws::RESTART.to_be_bytes()))?;
        }
        if self.core.is_some() {
            self.restore_index.clear();
            self.core_on(own::Event::Lost);
        }
        Ok(())
    }

    /// The cells are back (`keep_cells`), as start `inst`: this loop's new
    /// line to them. They start empty, so they get all of the app, the
    /// node's health, the sockets this loop holds (an object's own list says
    /// which are its), and the files to drop.
    fn cells_up(&mut self, s: mio::net::UnixStream, inst: u64) -> std::io::Result<()> {
        // The old line's end not seen yet: what's on it, then that.
        if self.line.is_some() {
            self.read_line(true)?;
            self.cells_down(None)?;
        }
        let mut line = line::End::new(s, line::MAX_UP);
        self.poll.registry().register(&mut line.s, LINE, Interest::READABLE)?;
        (self.line, self.inst) = (Some(line), inst);
        (self.app_gen, self.cells_progs) = (u64::MAX, 0);
        self.pick_up_app();
        self.down(Down::Health { pressure: self.health.0, disk_low: self.health.1 });
        let socks: Vec<u64> = self.local_socks.keys().copied().collect();
        for sock in socks {
            self.down(Down::SockOpen(sock));
        }
        for name in std::mem::take(&mut self.drops) {
            self.down(Down::Drop { name });
        }
        self.flush_line()
    }

    /// A deploy swapped in a new app: the node takes its routes and starts
    /// its apps' database pools, and the cells get what they need of it.
    fn pick_up_app(&mut self) {
        let gen = self.live.gen.load(Relaxed);
        if gen != self.app_gen {
            self.app_gen = gen;
            self.app = self.live.now();
            self.ensure_pools();
            // The cells get it before any request that needs it: the line
            // keeps its order.
            let d = self.app.for_cells(self.cells_progs);
            self.cells_progs = self.app.progs.len();
            self.down(Down::Deploy(d));
        }
    }

    /// The apps' pools: started here if they're new (idempotent).
    fn ensure_pools(&self) {
        if let Some(pools) = &self.sh.pg {
            pools.ensure(&self.app.pools());
        }
    }

    /// Take what's waiting on `listener`, for `ACCEPT_SLICE` at most:
    /// `true` if it stopped there, with more maybe waiting.
    fn accept(&mut self, listener: &mut TcpListener, redirect: bool) -> std::io::Result<bool> {
        let (mut taken, started) = (0u32, Instant::now());
        loop {
            if started.elapsed() >= ACCEPT_SLICE {
                return Ok(true);
            }
            match listener.accept() {
                Ok((mut s, from)) => {
                    // A burst: measure as it comes, not only on the sweep
                    // (~14,000 connections a second ran past it to the
                    // container's limit).
                    taken += 1;
                    if taken % ACCEPT_MEASURE == 0 {
                        self.measure();
                    }
                    // Full: say so, and close. The client tries again (or
                    // another node: DNS and load balancers pick another).
                    // Over TLS a plain 503 is only noise to the client, so
                    // just close. Busy or short of memory, but not out of
                    // files: never this machine itself, so its own checks
                    // can see how full it is.
                    let tls = self.sh.cfg.tls.is_some() && !redirect;
                    if (self.full() && !from.ip().is_loopback()) || self.sh.stats.conns_open.load(Relaxed) >= self.sh.cfg.max_conns {
                        self.sh.stats.conns_refused.fetch_add(1, Relaxed);
                        if !tls {
                            let _ = s.write_all(BUSY);
                        }
                        continue;
                    }
                    s.set_nodelay(true)?;
                    let tls = match self.sh.tls.lock().unwrap().as_ref().filter(|_| !redirect) {
                        Some((cfg, _)) => match crate::tls::Tls::new(cfg.clone()) {
                            Ok(t) => Some(Box::new(t)),
                            Err(e) => {
                                eprintln!("TLS: {e}");
                                continue;
                            }
                        },
                        None => None,
                    };
                    let id = self.add_conn(s, vec![])?;
                    let c = self.conns[id].as_mut().unwrap();
                    (c.tls, c.redirect) = (tls, redirect);
                    self.sh.stats.conns_open.fetch_add(1, Relaxed);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(false),
                // Out of files (EMFILE, ENFILE): it shouldn't be, under max_conns.
                Err(e) if matches!(e.raw_os_error(), Some(23 | 24)) => {
                    self.sh.stats.accept_failed.fetch_add(1, Relaxed);
                    if self.last_accept_warning.elapsed() >= Duration::from_secs(1) {
                        self.last_accept_warning = Instant::now();
                        eprintln!("combd     can't take a connection: {e}");
                    }
                    return Ok(false);
                }
                Err(_) => return Ok(false), // another loop took it, or a transient error
            }
        }
    }

    fn read_inbox(&mut self) -> std::io::Result<()> {
        while let Ok(m) = self.inbox.try_recv() {
            match m {
                Msg::Run { origin, obj, req } => self.submit(origin, obj, req),
                Msg::Adopt { s, rbuf, tls, name, path, key, head } => {
                    let id = self.add_conn(s, rbuf)?;
                    if let Some(c) = self.conns[id].as_mut() {
                        c.tls = tls;
                    }
                    self.upgrade(id, name, path, key, head);
                }
                Msg::WsPush { name, sock, op, payload } => self.ws_local(&name, sock, op, &payload)?,
                Msg::WsLost { name, sock } => self.down(Down::SockLost { name, sock }),
                Msg::DbDone { to, done, inst } => self.db_back(to, done, inst),
                Msg::FetchSaid { token, said, inst } => {
                    if inst == self.inst && self.line.is_some() {
                        self.fetch_said(token, said);
                    }
                }
                Msg::Cells { line, inst } => self.cells_up(line, inst)?,
                Msg::CallDone { id, reply } => self.call_done(id, reply),
                Msg::Stop(all) => self.stop(&all),
                Msg::Source(name) => self.source_pump(&name),
                Msg::Reply { who, reply } => self.deliver(Origin::Local(who), reply)?,
                Msg::Bucket { op, res } => self.core_on(own::Event::Reply { op, res }),
                Msg::Fetched { obj, act, data, index, image } => {
                    self.restoring = self.restoring.saturating_sub(1);
                    if let Some(job) = self.restores.pop_front() {
                        self.restoring += 1;
                        self.job(job);
                    }
                    self.fetched(obj, act, data, index, image)
                }
                Msg::Imaged { obj, act, key } => self.core_on(own::Event::Imaged { obj, act, key }),
                Msg::Indexed { name, op, ok } => {
                    if let (true, alarm_keys::Op::Put(k), Some(f)) = (ok, &op, self.sh.fleet.as_ref()) {
                        f.next_alarm.fetch_min(alarm_keys::due(k).unwrap_or(i64::MAX), Relaxed);
                    }
                    if let Some(f) = self.owned.get_mut(&name) {
                        f.keys.done(&op, ok);
                    }
                    self.reconcile(&name);
                }
                Msg::AlarmsDue { due, next } => self.alarms_due(due, next),
                Msg::WireIn { conn, id, name, req, .. } if name == TAKE => self.take(conn, id, req.after("").unwrap_or("").to_string())?,
                // Handed to us: claim it now. (The object's loop, by its name.)
                Msg::WireIn { conn, id, name, req, .. } if name == CLAIM => {
                    let of = req.after("").unwrap_or("").to_string();
                    if owner(&of, self.sh.cfg.threads) == self.me {
                        if !self.sh.expecting.lock().unwrap().remove(&of).is_some_and(|t| t.elapsed() < EXPECT) {
                            self.deliver(Origin::Wire(conn, id, None), Reply::new(403, "{\"error\":\"not offered\"}"))?;
                            continue;
                        }
                        let obj = own::obj_id(&of);
                        self.names.insert(obj, of);
                        self.core_on(own::Event::Claim { obj });
                    } else {
                        let (tx, waker) = &self.sh.peers[owner(&of, self.sh.cfg.threads)];
                        let _ = tx.send(Msg::WireIn { conn, id, name, req, from: None });
                        let _ = waker.wake();
                        continue;
                    }
                    self.deliver(Origin::Wire(conn, id, None), Reply::new(200, "{}"))?;
                }
                // Stop one it sent us, on this same connection. (The object's
                // loop, by its name, as the request went: so behind it.)
                Msg::WireIn { conn, id, name, req, from } if name == STOP => {
                    let what = req.after("").and_then(|r| r.split_once(' ')).and_then(|(n, of)| Some((n.parse::<u64>().ok()?, of)));
                    let Some((sent, of)) = what else {
                        self.deliver(Origin::Wire(conn, id, None), Reply::new(400, "{}"))?;
                        continue;
                    };
                    let o = owner(of, self.sh.cfg.threads);
                    if o != self.me {
                        let (tx, waker) = &self.sh.peers[o];
                        let _ = tx.send(Msg::WireIn { conn, id, name, req, from });
                        let _ = waker.wake();
                        continue;
                    }
                    self.stop(&Stops::from([(true, conn, sent)]));
                    self.deliver(Origin::Wire(conn, id, None), Reply::new(200, "{}"))?;
                }
                Msg::WireIn { conn, id, name, req, from } => self.submit(Origin::Wire(conn, id, from), name, req),
                Msg::Heard { node } => {
                    if self.core.is_some() {
                        self.core_on(own::Event::Heard { node });
                    }
                }
                Msg::WireReply { id, reply } => {
                    if let Some((name, to)) = self.asks.remove(&id) {
                        // A yes: move it, if it's still ours to move.
                        // Not if it started a beat or took a database
                        // session since the offer (`place` checked then).
                        let still = self.owned.contains_key(&name) && !self.anchored.contains(&name);
                        if reply.status == 200 && still {
                            self.core_on(own::Event::Move { obj: own::obj_id(&name), to });
                        }
                    } else if let Some((origin, node, sent, ..)) = self.wire_out.remove(&id) {
                        self.measured(node, sent.elapsed());
                        self.deliver(origin, reply)?;
                    }
                }
                Msg::PeerReply { id, res } => {
                    if let Some((op, node, sent, _)) = self.peer_out.remove(&id) {
                        if res.is_some() && node != self.sh.fleet.as_ref().unwrap().cfg.node {
                            self.measured(node, sent.elapsed());
                        }
                        self.core_on(own::Event::Reply { op, res: res.map_or(own::Res::Lost, own::Res::Peer) });
                    }
                }
            }
        }
        Ok(())
    }

    /// An answer for a connection on this loop: queued, and on its way.
    fn reply_local(&mut self, who: Who, status: u16, payload: &[u8]) -> std::io::Result<()> {
        let Some(c) = self.conn(who) else { return Ok(()) };
        c.token = None;
        let (head, body) = crate::msg::parts(payload);
        // From the cells' process, which runs anyone's code: checked here too.
        let head = if head.is_empty() { String::new() } else { crate::msg::safe_head(head) };
        self.queue_answer(who, status, &head, body);
        self.start_next(who.0)?;
        self.settle(who.0)
    }

    /// Send an answer back where its request came from.
    fn deliver(&mut self, origin: Origin, reply: Reply) -> std::io::Result<()> {
        match origin {
            Origin::Local(who) => self.reply_local(who, reply.status, &reply.packed()),
            Origin::Remote(l, who) => {
                let (tx, waker) = &self.sh.peers[l];
                let _ = tx.send(Msg::Reply { who, reply });
                waker.wake()
            }
            Origin::Alarm { .. } | Origin::Fleet(_) => Ok(()), // `finish_task` already handled it
            Origin::Wire(conn, id, _) => {
                if let Some(f) = &self.sh.fleet {
                    f.wire.reply(conn, Frame::Reply { id, reply });
                }
                Ok(())
            }
            Origin::Ev | Origin::Discard | Origin::Tick => Ok(()),
            // Never: tokens are the cells', answered up the line.
            Origin::Token(_) => {
                #[cfg(test)]
                panic!("a token reached the node's deliver");
                #[cfg(not(test))]
                Ok(())
            }
            Origin::Call(l, id, _) if l == self.me => {
                self.call_done(id, reply);
                Ok(())
            }
            Origin::Call(l, id, _) => {
                let (tx, waker) = &self.sh.peers[l];
                let _ = tx.send(Msg::CallDone { id, reply });
                waker.wake()
            }
            Origin::Socket(who, sock, open) => {
                let Some(c) = self.conn(who) else { return Ok(()) };
                let Some(w) = c.ws.as_mut() else { return Ok(()) };
                if !open {
                    // An event is done: read on if we'd paused.
                    w.inflight = w.inflight.saturating_sub(1);
                    // Or its object couldn't take it, or didn't answer: the
                    // client must know. Not sent again from here: it may have
                    // run, and those behind it would go first.
                    if matches!(reply.status, 503 | 504) && w.open && !w.gone {
                        c.wbuf.extend_from_slice(&crate::ws::close(crate::ws::LATER));
                        c.close_after = true;
                        self.drop_socket(who, crate::ws::LATER);
                        return self.settle(who.0);
                    }
                    return self.ws_read(who.0);
                }
                if reply.status == 101 && !w.gone {
                    // The object took it: finish the handshake.
                    w.open = true;
                    let accept = crate::ws::accept(&w.key);
                    c.wbuf.extend_from_slice(accept.as_bytes());
                    self.sh.stats.sockets_open.fetch_add(1, Relaxed);
                    return self.ws_read(who.0);
                }
                // Refused: answer it as plain HTTP, and close.
                w.gone = true;
                let _ = write!(c.wbuf, "HTTP/1.1 {} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.status, reply.body.len());
                c.wbuf.extend_from_slice(&reply.body);
                c.close_after = true;
                if self.local_socks.remove(&sock).is_some() {
                    self.down(Down::SockGone(sock));
                }
                self.settle(who.0)
            }
        }
    }

    /// The node's side of a database call: the binding must be the cell's
    /// app's, and its process one of the pool's callers. The answer comes
    /// back through the inbox (`db_back`).
    fn db_ask(&mut self, to: CallTo, proc: usize, ask: DbAsk) {
        let (tx, waker) = self.sh.peers[self.me].clone();
        let inst = self.inst;
        let reply = move |done: DbDone| {
            let _ = tx.send(Msg::DbDone { to, done, inst });
            let _ = waker.wake();
        };
        // The errors name the call the cell made.
        let (open, query) = match to {
            CallTo::Park(_) => ("pg_open", "pg_query"),
            CallTo::Ev(..) => ("pg_open_async", "pg_query_async"),
        };
        // Only that: the rest can be megabytes, and this is everyone's loop.
        #[derive(serde::Deserialize)]
        struct Bound {
            db: Option<String>,
        }
        use combd_sdk::pg::host;
        let binding = |req: &[u8]| if host::is(req) { host::db(req).map(String::from) } else { serde_json::from_slice::<Bound>(req).ok().and_then(|b| b.db) };
        if proc >= self.app.procs.len() {
            return self.db_failed(to, format!("no process {proc}"));
        }
        if let DbAsk::Fetch(msg) = ask {
            let p = &self.app.procs[proc];
            let held = self.sh.cfg.fetch.start(&self.app.tenants[p.tenant].key(), p.fetch.clone(), msg, p.timeout, Box::new(move |a| reply(DbDone::Answer(a))));
            self.fetching.extend(held.map(|h| (to, h)));
            return;
        }
        let Some(pools) = self.sh.pg.clone() else { return self.db_failed(to, "no database bindings are set up".into()) };
        let app = || self.app.tenants[self.app.procs[proc].tenant].key();
        let err = match ask {
            DbAsk::Fetch(_) => unreachable!("above"),
            DbAsk::Open(r) => match binding(&r).filter(|b| pools.has(&self.app.pool_key(proc, b))) {
                None => format!("{open}: name a database binding (\"db\")"),
                Some(b) => match self.may_lease(proc, &b) {
                    Ok(()) => return pools.lease(&self.app.pool_key(proc, &b), Box::new(move |r| reply(DbDone::Pinned(r)))),
                    Err(e) => e,
                },
            },
            // (`room` is by app: it keeps big ones to a total.)
            DbAsk::Query(r) => match binding(&r) {
                // (The next one's words, to a cell that asked in binary, mean
                // a node before 0.2.1.)
                None if host::is(&r) => format!("{query}: bad request"),
                None => format!("{query}: name a database binding (\"db\"), or use a handle"),
                Some(b) => match self.may_lease(proc, &b) {
                    Ok(()) => match pools.room(app, r.len(), Box::new(move |a| reply(DbDone::Answer(a)))) {
                        Ok(reply) => return pools.query(&self.app.pool_key(proc, &b), r, reply),
                        Err(e) => e,
                    },
                    Err(e) => e,
                },
            },
            DbAsk::QueryOn(h, r) => match self.pg_handles.get(&h) {
                Some(lease) => match pools.room(app, r.len(), Box::new(move |a| reply(DbDone::Answer(a)))) {
                    Ok(reply) => return lease.query(r, reply),
                    Err(e) => e,
                },
                None => format!("{query}: no such handle {h}"),
            },
        };
        self.db_failed(to, err)
    }

    /// A cell's fetch that streams: what it says comes back through the
    /// inbox (`fetch_said`).
    fn fetch_open(&mut self, token: u64, proc: usize, msg: Vec<u8>) {
        let Some(p) = self.app.procs.get(proc).filter(|_| token & line::FETCH != 0) else {
            self.fetch_said(token, Said::Head(json_err("no such process")));
            return self.fetch_said(token, Said::End(stream::End::Cut));
        };
        let ((tx, waker), inst) = (self.sh.peers[self.me].clone(), self.inst);
        let say = move |said| {
            let _ = tx.send(Msg::FetchSaid { token, said, inst });
            let _ = waker.wake();
        };
        let held = self.sh.cfg.fetch.stream(&self.app.tenants[p.tenant].key(), p.fetch.clone(), msg, p.timeout, say);
        self.fetches.extend(held.map(|h| (token, h)));
    }

    fn fetch_said(&mut self, token: u64, said: Said) {
        let down = match said {
            Said::Head(head) => Down::Fetched { token, head },
            Said::Bytes(bytes) => Down::Body { token, bytes },
            Said::Room(n) => Down::AnswerMore { token, n },
            Said::End(end) => {
                self.fetches.remove(&token);
                Down::BodyEnd { token, end }
            }
        };
        self.down(down);
    }

    /// A database call refused here: a parked cell hears at once (0, and
    /// why), an event cell after its callback.
    fn db_failed(&mut self, to: CallTo, e: String) {
        match to {
            CallTo::Park(_) => self.down(Down::Back { to, back: Back::Failed(e) }),
            CallTo::Ev(..) => self.down(Down::Back { to, back: Back::Answer(json_err(&e)) }),
        }
    }

    /// A database call is back (from a pool's thread): a lease becomes a
    /// handle here, and the cells get its number. For cells that died since,
    /// it goes nowhere, and a lease goes back.
    fn db_back(&mut self, to: CallTo, done: DbDone, inst: u64) {
        if inst != self.inst || self.line.is_none() {
            if let DbDone::Pinned(Ok(lease)) = done {
                lease.release();
            }
            return;
        }
        self.fetching.remove(&to);
        let back = match done {
            DbDone::Answer(a) => Back::Answer(a),
            DbDone::Pinned(Err(e)) => Back::Failed(e),
            DbDone::Pinned(Ok(lease)) => {
                // A handle id: unique on this loop, never 0.
                self.next_handle += 1;
                let h = self.next_handle << 8 | self.me as u64;
                let idle = lease.session_idle;
                self.pg_handles.insert(h, lease);
                Back::Handle(h, idle)
            }
        };
        self.down(Down::Back { to, back });
    }

    /// The node a socket's connection is on: its id says.
    fn sock_node(sock: u64) -> u32 {
        (sock >> 52) as u32
    }

    /// Do what a cell asked of its object's sockets: here, or on the node
    /// that holds the connection (fleet mode).
    fn apply_ws(&mut self, name: &str, ws: Vec<WsOut>) -> std::io::Result<()> {
        let me = self.sh.fleet.as_ref().map_or(0, |f| f.cfg.node);
        for out in ws {
            if let WsOut::Job(j) = out {
                self.job_send(name, j)?;
                continue;
            }
            if let WsOut::Message(m) = &out {
                if let Err(e) = self.call_from(name, m, None, "") {
                    self.refused(self.app.object_proc(name), &format!("send from {name:?}"), &e);
                }
                continue;
            }
            if let WsOut::Source = out {
                let until = Instant::now() + self.source_lease();
                if let Some(s) = self.sources.get_mut(name) {
                    s.held(until);
                }
                continue;
            }
            let out = match out {
                WsOut::Call(to, m) => {
                    if let Err(e) = self.call_from(name, &m, Some(Asker::Cell(to)), "") {
                        self.call_reply(to, json_err(&e));
                    }
                    continue;
                }
                WsOut::Db(to, ask) => {
                    match self.app.object_proc(name) {
                        Some(proc) => self.db_ask(to, proc, ask),
                        None => self.call_reply(to, json_err("its app is gone")),
                    }
                    continue;
                }
                o => o,
            };
            let id = out.id();
            if let WsOut::Close(..) = out {
                self.down(Down::SockClosed { name: name.to_string(), sock: id });
            }
            let (op, payload) = match out {
                WsOut::Send(_, m) => (1, m.into_bytes()),
                WsOut::Binary(_, b) => (2, b),
                WsOut::Close(_, code) => (8, code.to_be_bytes().to_vec()),
                WsOut::Message(_) | WsOut::Job(_) | WsOut::Source | WsOut::Call(..) | WsOut::Db(..) => unreachable!("sent above"),
            };
            if Self::sock_node(id) != me {
                if let Some(f) = &self.sh.fleet {
                    let node = Self::sock_node(id);
                    f.wire.push(node, Frame::WsPush { name: name.to_string(), sock: id, op, payload });
                }
                continue;
            }
            self.ws_local(name, id, op, &payload)?;
        }
        Ok(())
    }

    /// Send on a socket whose connection is on this loop. One that isn't here
    /// any more (it closed, or this node restarted) is lost: its object hears.
    fn ws_local(&mut self, name: &str, id: u64, op: u8, payload: &[u8]) -> std::io::Result<()> {
        if !self.ws_frame(name, id, op, &crate::ws::encode(op, payload))? && op != 8 {
            self.down(Down::SockLost { name: name.to_string(), sock: id });
        }
        Ok(())
    }

    /// A frame, made already, to a socket on this loop, for `obj` (the object
    /// or session the socket belongs to). `false`: it's gone, or it's another's:
    /// ids are easy to guess, so a socket is reached only through its own.
    fn ws_frame(&mut self, obj: &str, id: u64, op: u8, frame: &[u8]) -> std::io::Result<bool> {
        let live = self.local_socks.get(&id).copied().filter(|&who| self.conn(who).and_then(|c| c.ws.as_ref()).is_some_and(|w| w.open && !w.gone && w.obj == obj));
        let Some(who) = live else { return Ok(false) };
        let sh = self.sh;
        let c = self.conn(who).unwrap();
        let w = c.ws.as_mut().unwrap();
        if c.wbuf.len() - c.wpos + frame.len() > MAX_WS_WRITE {
            // It reads too slowly to keep up: let it go.
            w.gone = true;
            c.close_after = true;
            c.wbuf.truncate(c.wpos);
            self.drop_socket(who, crate::ws::TOO_SLOW);
        } else {
            c.wbuf.extend_from_slice(frame);
            if op == 8 {
                w.gone = true;
                c.close_after = true;
                self.forget(id, true);
            } else {
                // Sent with the loop's next flush, with whatever else comes
                // for this socket by then: one TLS record and one write for
                // all of them, not one for each.
                sh.stats.ws_frames.fetch_add(1, Relaxed);
                if !c.unsent {
                    c.unsent = true;
                    self.unsent.push(who.0);
                }
                return Ok(true);
            }
        }
        self.settle(who.0).map(|()| true)
    }

    /// Send what WebSocket frames have waited (`ws_local`).
    fn flush_unsent(&mut self) -> std::io::Result<()> {
        for id in std::mem::take(&mut self.unsent) {
            let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { continue };
            if c.unsent {
                c.unsent = false;
                self.sh.stats.ws_flushes.fetch_add(1, Relaxed);
                self.settle(id)?;
            }
        }
        Ok(())
    }

    /// The stats page: the node's counts and the cells' (`Up::Stats`).
    fn stats_page(&self, c: &cells::Counts) -> String {
        let s = &self.sh.stats;
        let body = format!(
            "{{\"objects_live\":{},\"objects_opened\":{},\"evictions\":{},\"alarms_fired\":{},\"alarms_failed\":{},\"forwarded\":{},\"commits\":{},\"fsyncs\":{},\"checkpoints\":{},\"fsyncs_slow\":{},\"fsync_max_us\":{},\"peer_acks\":{},\"bucket_acks\":{},\"fences\":{},\"tail_entries\":{},\"uploads\":{},\"lease_reads\":{},\"fence_waits\":{},\"gc_deleted\":{},\"moves\":{},\"reseats\":{},\"sockets_open\":{},\"ws_messages\":{},\"ws_handoffs\":{},\"sessions_live\":{},\"sessions_hibernated\":{},\"sessions_woken\":{},\"sessions_ready\":{},\"sessions_waited\":{},\"mailbox_refused\":{},\"batched\":{},\"ws_frames\":{},\"ws_flushes\":{},\"heap_in_use\":{},\"conns_open\":{},\"conns_refused\":{},\"tls_handshakes\":{},\"tls_pq\":{},\"tcp_refusing\":{},\"disk_low\":{},\"accept_failed\":{},\"memory_used\":{},\"memory_budget\":{},\"machine_available\":{},\"pressure\":{},\"ev_instances\":{},\"ev_requests\":{},\"cpu_waiting\":{},\"cpu_running\":{},\"cpu_jobs\":{},\"sources_down\":{},\"cells_restarts\":{}}}",
            c.objects_live,
            c.objects_opened,
            c.evictions + s.evictions.load(Relaxed),
            c.alarms_fired + s.alarms_fired.load(Relaxed),
            c.alarms_failed,
            s.forwarded.load(Relaxed),
            c.commits,
            c.fsyncs,
            c.checkpoints,
            c.fsyncs_slow,
            c.fsync_max_us,
            s.peer_acks.load(Relaxed),
            s.bucket_acks.load(Relaxed),
            s.fences.load(Relaxed),
            s.tail_entries.load(Relaxed),
            s.uploads.load(Relaxed),
            s.lease_reads.load(Relaxed),
            s.fence_waits.load(Relaxed),
            s.gc_deleted.load(Relaxed),
            s.moves.load(Relaxed),
            s.reseats.load(Relaxed),
            s.sockets_open.load(Relaxed),
            s.ws_messages.load(Relaxed),
            s.ws_handoffs.load(Relaxed),
            c.sessions_live,
            c.sessions_hibernated,
            c.sessions_woken,
            c.sessions_ready,
            c.sessions_waited,
            c.mailbox_refused,
            c.batched,
            s.ws_frames.load(Relaxed),
            s.ws_flushes.load(Relaxed),
            combd_mem::heap_in_use(),
            s.conns_open.load(Relaxed),
            s.conns_refused.load(Relaxed),
            s.tls_handshakes.load(Relaxed),
            s.tls_pq.load(Relaxed),
            s.tcp_refusing.load(Relaxed),
            s.disk_low.load(Relaxed),
            s.accept_failed.load(Relaxed),
            s.memory_used.load(Relaxed),
            self.sh.cfg.memory_budget.unwrap_or(0),
            s.machine_available.load(Relaxed),
            s.pressure.load(Relaxed),
            c.ev_instances,
            c.ev_requests,
            c.cpu_waiting,
            c.cpu_running,
            c.cpu_jobs,
            crate::source::DOWN.load(Relaxed),
            s.cells_restarts.load(Relaxed)
        );
        // Per process: the time its cells ran (us, host calls in) and their slices.
        let engine = |k: crate::engine::Kind| if k == crate::engine::Kind::Compiled { "compiled" } else { "interpreted" };
        let procs: serde_json::Map<String, serde_json::Value> = c.procs.iter().map(|(k, us, slices, e)| (k.clone(), serde_json::json!({ "cpu_us": us, "slices": slices, "engine": engine(*e) }))).collect();
        let node = self.sh.fleet.as_ref().map(|f| f.cfg.node);
        let tail = serde_json::json!({ "node": node, "version": option_env!("COMBD_VERSION").unwrap_or("dev"), "procs": procs }).to_string();
        format!("{},{}", &body[..body.len() - 1], &tail[1..])
    }

    /// The node's side of the line: what the cells ask of it.
    fn on_up(&mut self, m: Up) -> std::io::Result<()> {
        // The cells run anyone's code: what they say is checked as a host
        // call's is (a process they name: `start_call`, `db_ask`). What only
        // a fleet's cells say, to a node in none, is dropped.
        if self.core.is_none() && matches!(m, Up::Ran { .. } | Up::Part { .. } | Up::Skipped { .. } | Up::Sealed { .. } | Up::Restored { .. } | Up::Idle(_) | Up::Anchor { .. }) {
            eprintln!("combd     the cells sent a fleet's message to a node in no fleet: dropped");
            return Ok(());
        }
        match m {
            Up::Answer { token, reply } => match self.tokens.remove(&token) {
                Some(origin) => self.deliver(origin, reply),
                None => Ok(()),
            },
            Up::Call { to, from, msg } => {
                if let Err(e) = self.start_call(from, &msg, to.map(Asker::Cell), "") {
                    match to {
                        Some(to @ CallTo::Park(_)) => self.down(Down::Back { to, back: Back::Answer(json_err(&e)) }),
                        Some(to) => self.down(Down::Back { to, back: Back::Answer(json_err(&e)) }),
                        None => self.refused(Some(from), "send", &e),
                    }
                }
                Ok(())
            }
            Up::Ws { name, out } => self.apply_ws(&name, out),
            Up::Stats(c) => {
                for who in std::mem::take(&mut self.stats_waiting) {
                    let body = self.stats_page(&c);
                    self.deliver(Origin::Local(who), Reply::new(200, body))?;
                }
                Ok(())
            }
            Up::Ran { name, req, reply, wrote, ws, rest } => {
                self.core_ran(name, req, reply, wrote, ws, rest);
                Ok(())
            }
            Up::Part { name, wrote, ws } => {
                self.core_part(name, wrote, ws);
                Ok(())
            }
            Up::Skipped { name, req } => {
                self.skipped(&name, req);
                Ok(())
            }
            Up::Sealed { name, act, changes, image } => {
                self.sealed(name, act, changes, image);
                Ok(())
            }
            Up::Restored { name, act, alarm, image } => {
                self.restored(name, act, alarm, image);
                Ok(())
            }
            Up::Submit { from, name, req } => {
                let origin = match from {
                    Asked::Tick => Origin::Tick,
                    Asked::Alarm { at, tries } => Origin::Alarm { at, tries },
                    Asked::Lost => Origin::Discard,
                };
                self.submit(origin, name, req);
                Ok(())
            }
            Up::Idle(names) => {
                self.idle(names);
                Ok(())
            }
            m @ (Up::BodyMore { .. } | Up::AnswerStart { .. } | Up::AnswerBytes { .. } | Up::AnswerEnd { .. }) => match self.flow_up(m) {
                Ok(r) => r,
                Err(why) => self.cells_down(Some(why)),
            },
            Up::Behind(b) => {
                if b != self.cells_behind {
                    self.cells_behind = b;
                    if b { self.sh.behind.fetch_add(1, Relaxed) } else { self.sh.behind.fetch_sub(1, Relaxed) };
                }
                Ok(())
            }
            Up::Anchor { name, on } => {
                if on {
                    self.anchored.insert(name);
                } else {
                    self.anchored.remove(&name);
                }
                Ok(())
            }
            Up::Db { to, proc, ask } => {
                self.db_ask(to, proc, ask);
                Ok(())
            }
            // (An object's may still wait for the object's writes, and not be
            // here yet: it runs to its time then.)
            Up::FetchStop(to) => {
                self.fetching.remove(&to);
                Ok(())
            }
            Up::FetchOpen { token, by, proc, msg } => {
                self.fetch_open(token, proc, msg);
                let Some(&Origin::Local((id, gen))) = by.and_then(|t| self.tokens.get(&t)) else { return Ok(()) };
                if let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut).filter(|c| c.gen == gen) {
                    c.hears = true;
                }
                self.settle(id)
            }
            Up::FetchClose(token) => {
                self.fetches.remove(&token);
                Ok(())
            }
            Up::DbClose(h) => {
                if let Some(lease) = self.pg_handles.remove(&h) {
                    lease.release();
                }
                Ok(())
            }
        }
    }

    /// This loop no longer holds a socket's connection.
    fn forget(&mut self, id: u64, was_open: bool) {
        if self.local_socks.remove(&id).is_some() {
            self.down(Down::SockGone(id));
            if was_open {
                self.sh.stats.sockets_open.fetch_sub(1, Relaxed);
            }
        }
    }

    /// A socket is done from the client's side (it closed, broke, or broke
    /// the rules): forget it, and tell its object, waking it if it sleeps.
    fn drop_socket(&mut self, who: Who, code: u16) {
        let Some(w) = self.conn(who).and_then(|c| c.ws.as_mut()) else { return };
        let (name, id, open, held) = (w.obj.clone(), w.id, w.open, !w.gone);
        w.gone = true;
        if self.local_socks.contains_key(&id) {
            self.forget(id, open);
            if open && held {
                self.submit(Origin::Socket(who, id, false), name, format!("do WSCLOSE /{id} {code}").into());
            }
        }
    }

    /// A socket has bytes: hand its messages to its object, answer pings,
    /// and handle a close. Stops while too many messages wait at the object.
    fn ws_read(&mut self, id: usize) -> std::io::Result<()> {
        use crate::ws::Event;
        loop {
            let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return Ok(()) };
            let who = (id, c.gen);
            let Some(w) = c.ws.as_mut() else { return Ok(()) };
            if !w.open || w.gone || w.inflight >= MAX_WS_INFLIGHT {
                break;
            }
            match w.dec.next(&mut c.rbuf) {
                Ok(None) => break,
                Ok(Some(ev @ (Event::Text(_) | Event::Binary(_)))) => {
                    w.inflight += 1;
                    let (name, sock) = (w.obj.clone(), w.id);
                    self.sh.stats.ws_messages.fetch_add(1, Relaxed);
                    // A binary message rides in the event as base64; the host
                    // turns it back into bytes just before the cell runs.
                    let req = match ev {
                        Event::Text(t) => format!("do WSMSG /{sock} {t}"),
                        Event::Binary(b) => format!("do WSBIN /{sock} {}", crate::ws::base64(&b)),
                        _ => unreachable!(),
                    };
                    self.submit(Origin::Socket(who, sock, false), name, req.into());
                }
                Ok(Some(Event::Ping(p))) => c.wbuf.extend_from_slice(&crate::ws::pong(&p)),
                Ok(Some(Event::Pong)) => {}
                Ok(Some(Event::Close(code))) => {
                    // Echo the close (RFC 6455), then tell the object.
                    let echo = if code == 1005 { 1000 } else { code };
                    c.wbuf.extend_from_slice(&crate::ws::close(echo));
                    c.close_after = true;
                    self.drop_socket(who, code);
                    break;
                }
                Err(code) => {
                    c.wbuf.extend_from_slice(&crate::ws::close(code));
                    c.close_after = true;
                    self.drop_socket(who, code);
                    break;
                }
            }
        }
        if let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut).filter(|c| c.rbuf.is_empty() && c.rbuf.capacity() > IDLE_BUF) {
            c.rbuf = Vec::new();
        }
        self.settle(id)
    }

    /// A handshake for an object whose requests this loop handles: hold the
    /// connection, and ask the object (`do WSOPEN <path> <id>`; 101 accepts).
    /// In fleet mode the object may run on another node; its events go there
    /// like any request, and the connection stays here.
    fn upgrade(&mut self, id: usize, name: String, path: String, key: String, head: String) {
        let sock = self.new_sock();
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return };
        let who = (id, c.gen);
        c.busy = true; // no more HTTP on this connection
        c.ws = Some(WsConn { obj: name.clone(), id: sock, key, dec: crate::ws::Decoder::with_max(self.sh.cfg.limits.max_ws_message), open: false, gone: false, inflight: 0 });
        self.local_socks.insert(sock, who);
        self.down(Down::SockOpen(sock));
        self.submit(Origin::Socket(who, sock, true), name, CellReq::with_head(format!("do WSOPEN {path}"), &head, sock.to_string().as_bytes()));
    }

    /// A new socket id. Unique across the fleet and across restarts: node,
    /// boot, loop, count.
    fn new_sock(&mut self) -> u64 {
        self.next_sock += 1;
        let node = self.sh.fleet.as_ref().map_or(0, |f| f.cfg.node) as u64;
        (node & 0x7ff) << 52 | (self.boot & 0xffff) << 36 | (self.me as u64 & 0xff) << 28 | (self.next_sock & 0xfff_ffff)
    }

    /// A handshake on a socket process's route: a new session for it, on
    /// this loop, named for the socket (`do WSOPEN <path> <id>`; 101 accepts).
    fn open_session(&mut self, id: usize, p: usize, path: String, key: String, head: String) {
        let sock = self.new_sock();
        let name = self.app.object_name(p, &format!("~{sock}"));
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return };
        let who = (id, c.gen);
        c.busy = true;
        c.ws = Some(WsConn { obj: name.clone(), id: sock, key, dec: crate::ws::Decoder::with_max(self.sh.cfg.limits.max_ws_message), open: false, gone: false, inflight: 0 });
        self.local_socks.insert(sock, who);
        self.down(Down::SockOpen(sock));
        self.down(Down::Session { name: name.clone(), sock, proc: p });
        self.submit(Origin::Socket(who, sock, true), name, CellReq::with_head(format!("do WSOPEN {path}"), &head, sock.to_string().as_bytes()));
    }

    /// A new connection, in a free slot.
    fn add_conn(&mut self, mut s: TcpStream, rbuf: Vec<u8>) -> std::io::Result<usize> {
        let peer = s.peer_addr().ok().map(|a| a.ip());
        let id = self.free.pop().unwrap_or_else(|| {
            self.conns.push(None);
            self.conns.len() - 1
        });
        self.poll.registry().register(&mut s, Token(id), Interest::READABLE)?;
        self.next_gen += 1;
        self.conns[id] = Some(Conn { s, gen: self.next_gen, rbuf, wbuf: vec![], wpos: 0, writing: false, close_after: false, busy: false, ws: None, tls: None, redirect: false, at: Instant::now(), reading: None, served: false, peer_done: false, linger: None, unsent: false, token: None, flow: None, unread: false, deaf: false, peer, asked: edge::Asked::default(), hears: false });
        Ok(id)
    }

    /// A new certificate on disk (a renewal, a new name): new connections get
    /// it; open ones keep theirs. A bad one is logged and the old one stays.
    fn reload_tls(&mut self, cert: &std::path::Path, key: &std::path::Path) {
        if self.last_tls_check.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_tls_check = Instant::now();
        let Ok(changed) = std::fs::metadata(cert).and_then(|m| m.modified()) else { return };
        let mut cur = self.sh.tls.lock().unwrap();
        if cur.as_ref().is_some_and(|(_, t)| *t == changed) {
            return;
        }
        match load_tls(cert, key, self.sh.cfg.tls_pq) {
            Ok(t) => {
                println!("combd     TLS: a new certificate from {}", cert.display());
                *cur = Some(t);
            }
            Err(e) => eprintln!("combd     TLS: keeping the old certificate: {e}"),
        }
    }

    /// Memory is short (`pressure` 2), or this loop is behind (as many
    /// sessions waiting to wake as may be at work): no new connections or
    /// sockets.
    fn full(&self) -> bool {
        self.sh.stats.pressure.load(Relaxed) >= 2 || self.cells_behind
    }

    /// A full node stops listening, so a new connection is refused at TCP
    /// and a browser tries the name's next address by itself (one it
    /// accepted could only be hung up on). Full: memory short, at
    /// `max_conns`, or every loop behind. Loop 0 decides, holding each
    /// way for `REFUSE_MIN`; every loop follows. The loopback listener
    /// stays, and `accept` still turns away what gets in meanwhile.
    fn follow_listener(&mut self) {
        let sh = self.sh;
        if self.me == 0 && self.listen_changed.elapsed() >= REFUSE_MIN {
            let full = sh.stats.pressure.load(Relaxed) >= 2 || sh.stats.conns_open.load(Relaxed) >= sh.cfg.max_conns || sh.behind.load(Relaxed) == sh.cfg.threads;
            let mut public = sh.public.lock().unwrap();
            if full == public.is_some() {
                match if full { Ok(None) } else { listen(ANY, sh.port).map(Some) } {
                    Ok(l) => {
                        *public = l;
                        sh.listen_gen.fetch_add(1, Relaxed);
                        sh.stats.tcp_refusing.store(full as u64, Relaxed);
                        self.listen_changed = Instant::now();
                    }
                    Err(e) => eprintln!("combd     can't listen again on :{}: {e}", sh.port),
                }
            }
        }
        let gen = sh.listen_gen.load(Relaxed);
        if gen != self.listen_gen {
            self.listen_gen = gen;
            if let Some(mut l) = self.public.take() {
                let _ = self.poll.registry().deregister(&mut l);
            }
            if let Some(l) = sh.public.lock().unwrap().as_ref() {
                match l.try_clone().map(TcpListener::from_std).and_then(|mut l| self.poll.registry().register(&mut l, LISTENER, Interest::READABLE).map(|_| l)) {
                    Ok(l) => self.public = Some(l),
                    Err(e) => eprintln!("combd     loop {}: can't take the listener: {e}", self.me),
                }
            }
        }
    }

    /// What every sweep does, one node or a fleet: warm worker cells back to
    /// what's been needed lately, and sessions idle past their
    /// `hibernate_ms` give up their cell for their state. Loop 0 also
    /// measures the node's memory; while it's short, all of this goes sooner.
    /// How short memory is (`pressure`): this node's use against its
    /// budget, and the whole machine. On loop 0's sweep, and while
    /// connections pour in (`accept`), where a burst outran the sweep.
    fn measure(&self) {
        let st = &self.sh.stats;
        let was = st.pressure.load(Relaxed);
        let mut p = 0;
        if let (Some(budget), Some(used)) = (self.sh.cfg.memory_budget, combd_mem::resident()) {
            st.memory_used.store(used, Relaxed);
            p = pressure(used, budget, was);
        }
        // The whole machine too: combd's own count misses the kernel's
        // memory for its connections (no cgroup pays for it) and the
        // OS's, and a node that swaps stops answering.
        if let Some((total, available)) = combd_mem::machine() {
            st.machine_available.store(available, Relaxed);
            p = p.max(machine_pressure(total, available, was));
        }
        st.pressure.store(p, Relaxed);
    }

    /// The node's sweep: memory and disk (loop 0), the listener, TLS, and
    /// connections' timeouts.
    fn sweep_node(&mut self) {
        if self.me == 0 {
            let st = &self.sh.stats;
            crate::applog::tick();
            self.measure();
            if let Ok(d) = rustix::fs::statvfs(&self.sh.cfg.data) {
                let (free, size) = (d.f_bavail.saturating_mul(d.f_frsize), d.f_blocks.saturating_mul(d.f_frsize));
                #[allow(unused_mut)]
                let mut low = free < (size / 10).min(2 << 30);
                #[cfg(test)]
                {
                    low |= self.sh.cfg.disk_low_forced.load(Relaxed);
                }
                st.disk_low.store(low as u64, Relaxed);
            }
        }
        self.follow_listener();
        if let (0, Some((cert, key))) = (self.me, &self.sh.cfg.tls) {
            self.reload_tls(cert, key);
        }
        if self.last_conn_check.elapsed() >= Duration::from_millis(250) {
            self.last_conn_check = Instant::now();
            self.check_conns();
        }
        let health = (self.sh.stats.pressure.load(Relaxed), self.sh.stats.disk_low.load(Relaxed) == 1);
        if health != self.health {
            self.health = health;
            self.down(Down::Health { pressure: health.0, disk_low: health.1 });
        }
    }

    fn conn(&mut self, (id, gen): Who) -> Option<&mut Conn> {
        self.conns.get_mut(id).and_then(Option::as_mut).filter(|c| c.gen == gen)
    }

    /// Buffer an answer for `who`, if it's still connected.
    fn queue_reply(&mut self, who: Who, r: Reply) {
        self.queue_answer(who, r.status, &r.head, &r.body);
    }

    fn queue_answer(&mut self, who: Who, status: u16, head: &str, body: &[u8]) {
        if let Some(c) = self.conn(who) {
            if let Some(f) = c.flow.take() {
                // Answered with its request's body unread: the rest is dropped.
                if f.started || !f.ended {
                    hang_up(c);
                }
                // Its own answer had begun (its cells died): cut off.
                if f.started {
                    c.busy = false;
                    return;
                }
            }
            let field = |n: &str| head.lines().find_map(|h| h.split_once(": ").filter(|(k, _)| *k == n).map(|(_, v)| v));
            let asked = std::mem::take(&mut c.asked);
            // A cell says its answer can be had in parts, and combd cuts it.
            let ranges = field("accept-ranges") == Some("bytes") && field("content-range").is_none();
            let mut s = edge::shape(&asked, status, field("etag"), ranges, body.len());
            if asked.head && body.is_empty() {
                // It left the body out itself: how long it would be isn't known.
                s.length = None;
            }
            let _ = write!(c.wbuf, "HTTP/1.1 {} OK\r\n", s.status);
            if s.length.is_some() && field("content-type").is_none() {
                let _ = write!(c.wbuf, "content-type: application/json\r\n");
            }
            for h in head.lines() {
                let _ = write!(c.wbuf, "{h}\r\n");
            }
            sized(&mut c.wbuf, &s);
            c.wbuf.extend_from_slice(&body[s.send]);
            c.busy = false;
            c.at = Instant::now();
        }
    }

    /// A static file (`statics.rs`): the file, a 304 if the browser's copy
    /// is still good, a redirect to a folder's `/`, or the app's 404 page.
    fn queue_static(&mut self, who: Who, st: &crate::statics::Static, path: &str, accept: &str) {
        use crate::statics::Found;
        let (status, f) = match st.find(path) {
            Found::File(f) => (200, f),
            Found::Redirect(to) => return self.queue_reply(who, Reply::with_head(301, &format!("location: {to}"), "")),
            Found::Missing(Some(f)) => (404, f),
            Found::Missing(None) => return self.queue_reply(who, Reply::new(404, "{\"error\":\"no route\"}")),
        };
        let Some(c) = self.conn(who) else { return };
        let (body, enc, etag) = f.pick(accept);
        let s = edge::shape(&std::mem::take(&mut c.asked), status, Some(&etag), true, body.len());
        let _ = write!(c.wbuf, "HTTP/1.1 {} OK\r\ncontent-type: {}\r\netag: {etag}\r\ncache-control: no-cache\r\naccept-ranges: bytes\r\nx-content-type-options: nosniff\r\n", s.status, f.ctype);
        if f.varies() {
            let _ = write!(c.wbuf, "vary: accept-encoding\r\n");
        }
        if let Some(e) = enc {
            let _ = write!(c.wbuf, "content-encoding: {e}\r\n");
        }
        sized(&mut c.wbuf, &s);
        c.wbuf.extend_from_slice(&body[s.send]);
        c.busy = false;
        c.at = Instant::now();
    }

    fn check_conns(&mut self) {
        let (lim, now) = (&self.sh.cfg.limits, Instant::now());
        let (mut late, mut stuck) = (vec![], vec![]);
        for (id, c) in self.conns.iter_mut().enumerate() {
            // Lingering long enough: it goes.
            if c.as_ref().is_some_and(|c| c.linger.is_some_and(|t| now - t >= LINGER)) {
                late.push(id);
                continue;
            }
            // A stream whose client has stopped: sending what it said it
            // would, or taking what we send.
            if let Some((c, f)) = c.as_mut().and_then(|c| c.flow.as_ref().map(|f| (f.at, f.ended, f.tx.room() > 0)).map(|f| (c, f))) {
                let (at, ended, room) = f;
                if now - at > lim.read_timeout && (pending(c) || (!ended && room)) {
                    stuck.push((id, pending(c)));
                }
                continue;
            }
            let Some(c) = c.as_mut().filter(|c| c.ws.is_none() && !c.busy && !c.close_after) else { continue };
            let handshaking = c.tls.as_ref().is_some_and(|t| t.is_handshaking());
            let over = match c.reading {
                Some(t) if now - t > lim.read_timeout => {
                    if !handshaking {
                        c.wbuf.extend_from_slice(refusal(408));
                    }
                    true
                }
                Some(_) => false,
                None if handshaking => now - c.at > lim.tls_handshake,
                None if c.served => now - c.at > lim.keepalive,
                None => now - c.at > lim.read_timeout,
            };
            if over {
                c.close_after = true;
                c.rbuf.clear();
                late.push(id);
            }
        }
        for (id, writing) in stuck {
            if writing {
                // Its bytes can't go: the next write fails, and it's closed.
                if let Some(c) = self.conns[id].as_ref() {
                    let _ = c.s.shutdown(std::net::Shutdown::Both);
                }
            } else {
                self.flow_fail(id, 408);
            }
            late.push(id);
        }
        for id in late {
            let _ = self.settle(id);
        }
    }

    /// A streamed request begins: its head goes to a cell now.
    fn flow_start(&mut self, id: usize, r: StreamReq) -> std::io::Result<()> {
        let full = self.full();
        let Some(c) = self.conns[id].as_mut() else { return Ok(()) };
        // Reading past the usual limit isn't a reason to close this one.
        c.close_after = r.close || c.peer_done;
        let how = if r.head { Framing::Nothing } else if r.old { Framing::Close } else { Framing::Chunked };
        c.flow = Some(Box::new(Flow { body: r.body, tx: Default::default(), came: 0, max: r.max, ended: false, started: false, how, out: 0, at: Instant::now() }));
        let who = (id, c.gen);
        if full {
            self.queue_reply(who, Reply::with_head(503, "retry-after: 1", "{\"error\":\"busy: try again, or another node\"}"));
            return Ok(());
        }
        if r.expect && !r.old {
            c.wbuf.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        self.run_cell(Origin::Local(who), r.proc, r.req, true)?;
        self.flow_in(id);
        Ok(())
    }

    /// A stream's request body: from the socket to the cells, as far as they
    /// have room. Past that it isn't read, and TCP slows the client.
    fn flow_in(&mut self, id: usize) {
        let mut downs = vec![];
        let mut fail = None;
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return };
        let (Some(f), Some(token)) = (c.flow.as_mut(), c.token) else { return };
        loop {
            while !f.ended && fail.is_none() {
                let most = f.tx.room().min(READ_AHEAD);
                let (used, bytes, whole) = match &mut f.body {
                    BodyIn::Left(left) => {
                        let n = c.rbuf.len().min(most).min(usize::try_from(*left).unwrap_or(usize::MAX));
                        *left -= n as u64;
                        (n, c.rbuf[..n].to_vec(), *left == 0)
                    }
                    BodyIn::Chunked(d) => {
                        let mut out = vec![];
                        match d.feed(&c.rbuf, &mut out, most) {
                            Ok(used) => (used, out, d.done()),
                            Err(_) => {
                                fail = Some(400);
                                break;
                            }
                        }
                    }
                };
                c.rbuf.drain(..used);
                f.came += bytes.len() as u64;
                if f.came > f.max {
                    fail = Some(413);
                    break;
                }
                if used > 0 {
                    f.at = Instant::now();
                }
                if !bytes.is_empty() {
                    f.tx.take(bytes.len());
                    downs.push(Down::Body { token, bytes });
                }
                if whole {
                    f.ended = true;
                    f.tx.end();
                    downs.push(Down::BodyEnd { token, end: stream::End::Whole });
                } else if used == 0 {
                    break;
                }
            }
            if fail.is_some() || !c.unread || c.rbuf.len() >= READ_AHEAD {
                break;
            }
            let end = match c.tls.as_mut() {
                Some(tls) => tls.read(&mut c.s, &mut c.rbuf, READ_AHEAD),
                None => read_plain(&mut c.s, &mut c.rbuf, READ_AHEAD),
            };
            c.unread = end == Some(false);
            if end == Some(true) {
                c.peer_done = true;
                c.close_after = true;
            }
        }
        // It stopped sending before the end it announced.
        if !f.ended && c.peer_done && c.rbuf.is_empty() && fail.is_none() {
            fail = Some(400);
        }
        for d in downs {
            self.down(d);
        }
        if let Some(code) = fail {
            self.flow_fail(id, code);
        }
    }

    /// A stream's request went wrong at the client's end: its cell hears the
    /// client is gone, and the client gets `code`, or, with an answer begun,
    /// a connection that breaks off.
    fn flow_fail(&mut self, id: usize, code: u16) {
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return };
        let Some(f) = c.flow.take() else { return };
        if !f.started {
            c.wbuf.extend_from_slice(refusal(code));
        }
        hang_up(c);
        c.busy = false;
        if let Some(t) = c.token.take().filter(|t| self.tokens.remove(t).is_some()) {
            self.down(Down::Cancel(t));
        }
    }

    /// The cells' word on a stream. Its connection may be gone by now, and
    /// that's nothing; a word the stream's state doesn't allow is theirs to
    /// answer for (`Err`).
    fn flow_up(&mut self, m: Up) -> Result<std::io::Result<()>, &'static str> {
        let (Up::BodyMore { token, .. } | Up::AnswerStart { token, .. } | Up::AnswerBytes { token, .. } | Up::AnswerEnd { token, .. }) = m else { return Ok(Ok(())) };
        if token & line::FETCH != 0 {
            // (One that's over: they haven't heard yet.)
            let Some(f) = self.fetches.get(&token) else { return Ok(Ok(())) };
            let done = match m {
                Up::BodyMore { n, .. } => f.more(n),
                Up::AnswerBytes { bytes, .. } => f.came(&bytes),
                Up::AnswerEnd { end, .. } => f.ended(end),
                _ => return Err("an answer to a fetch"),
            };
            return done.map(Ok).map_err(|e| e.0);
        }
        let who = match self.tokens.get(&token) {
            Some(Origin::Local(who)) => *who,
            Some(_) => return Err("a stream for a request that isn't one"),
            None => return Ok(Ok(())),
        };
        let id = who.0;
        let Some(c) = self.conn(who) else { return Ok(Ok(())) };
        let Some(f) = c.flow.as_mut() else { return Err("a stream for a request that isn't one") };
        match m {
            Up::BodyMore { n, .. } => {
                f.tx.more(n).map_err(|e| e.0)?;
                f.at = Instant::now();
                self.flow_in(id);
            }
            Up::AnswerStart { reply, .. } => {
                if f.started {
                    return Err("a second answer");
                }
                f.started = true;
                f.at = Instant::now();
                // 1xx isn't an answer.
                let status = if reply.status < 200 { 500 } else { reply.status };
                if matches!(status, 204 | 304) {
                    f.how = Framing::Nothing;
                }
                let head = crate::msg::safe_head(&reply.head);
                let _ = write!(c.wbuf, "HTTP/1.1 {status} OK\r\n");
                if !head.lines().any(|h| h.starts_with("content-type:")) {
                    let _ = write!(c.wbuf, "content-type: application/octet-stream\r\n");
                }
                for h in head.lines() {
                    let _ = write!(c.wbuf, "{h}\r\n");
                }
                match f.how {
                    Framing::Chunked => c.wbuf.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n"),
                    Framing::Close => {
                        c.wbuf.extend_from_slice(b"connection: close\r\n\r\n");
                        c.close_after = true;
                    }
                    Framing::Nothing => c.wbuf.extend_from_slice(b"\r\n"),
                }
            }
            Up::AnswerBytes { bytes, .. } => {
                f.out += bytes.len();
                if !f.started || f.out > stream::WINDOW {
                    return Err("more of an answer than there's room for");
                }
                if c.wpos == c.wbuf.len() {
                    f.at = Instant::now();
                }
                match f.how {
                    // (An empty chunk would be the end.)
                    _ if bytes.is_empty() => {}
                    Framing::Chunked => {
                        let _ = write!(c.wbuf, "{:x}\r\n", bytes.len());
                        c.wbuf.extend_from_slice(&bytes);
                        c.wbuf.extend_from_slice(b"\r\n");
                    }
                    Framing::Close => c.wbuf.extend_from_slice(&bytes),
                    Framing::Nothing => {}
                }
            }
            Up::AnswerEnd { end, .. } => {
                if !f.started {
                    return Err("the end of an answer that never began");
                }
                let (ended, how) = (f.ended, f.how);
                c.flow = None;
                c.token = None;
                c.busy = false;
                c.at = Instant::now();
                if end == stream::End::Whole && how == Framing::Chunked {
                    c.wbuf.extend_from_slice(b"0\r\n\r\n");
                }
                if end == stream::End::Cut || !ended {
                    hang_up(c);
                }
                c.reading = (!c.rbuf.is_empty()).then(Instant::now);
                self.tokens.remove(&token);
                if let Err(e) = self.start_next(id) {
                    return Ok(Err(e));
                }
            }
            _ => {}
        }
        Ok(self.settle(id))
    }

    /// Flush what's buffered, then close or update write interest.
    fn settle(&mut self, id: usize) -> std::io::Result<()> {
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return Ok(()) };
        // A WebSocket is always "busy"; it closes once its last bytes are out.
        let before = c.wbuf.len() - c.wpos;
        let failed = flush(c);
        let mut more = None;
        if let Some(f) = c.flow.as_mut() {
            let left = c.wbuf.len() - c.wpos;
            if left < before {
                f.at = Instant::now();
            }
            // What went out makes room, told in halves of the window.
            let gone = f.out.saturating_sub(left);
            if gone >= stream::WINDOW / 2 {
                f.out -= gone;
                more = c.token.map(|token| Down::AnswerMore { token, n: gone });
            }
            // A slow client's buffer never empties: drop what's gone.
            if c.wpos >= READ_AHEAD {
                c.wbuf.drain(..c.wpos);
                c.wpos = 0;
            }
        }
        if let Some(m) = more {
            self.down(m);
        }
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return Ok(()) };
        let done = c.close_after && (!c.busy || c.ws.is_some()) && !pending(c);
        // Closing on a peer that may still be sending: all we owe is out, so
        // stop sending (it sees a clean end), and read and drop the rest a
        // while. Closing now, with its bytes unread, would send it a reset,
        // and its kernel would throw away what we last sent (a 413, a 1009).
        if done && !failed && !c.peer_done && c.linger.is_none() {
            let _ = c.s.shutdown(std::net::Shutdown::Write);
            c.linger = Some(Instant::now());
            c.rbuf.clear();
            return Ok(());
        }
        // (Not before all of a stream's body is read: it may be waiting here.)
        let left = c.hears && c.busy && c.peer_done && c.flow.as_ref().is_none_or(|f| f.ended);
        let closed = failed || left || (done && (c.peer_done || c.linger.is_some_and(|t| t.elapsed() >= LINGER)));
        if closed {
            if c.ws.as_ref().is_some_and(|w| !w.gone) {
                // Gone without a close frame (RFC 6455's 1006).
                let who = (id, c.gen);
                self.drop_socket(who, 1006);
            }
            if let Some(mut c) = self.conns.get_mut(id).and_then(Option::take) {
                let _ = self.poll.registry().deregister(&mut c.s);
                self.free.push(id);
                self.sh.stats.conns_open.fetch_sub(1, Relaxed);
                if let Some(t) = c.token.filter(|t| self.tokens.remove(t).is_some()) {
                    self.down(Down::Cancel(t));
                }
            }
            return Ok(());
        }
        let want = pending(c);
        if want != c.writing {
            let interest = if want { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            self.poll.registry().reregister(&mut c.s, Token(id), interest)?;
            c.writing = want;
        }
        Ok(())
    }

    /// If the connection is idle and has a whole request buffered, start it.
    /// A bad request gets a 400 and the connection closes.
    fn start_next(&mut self, id: usize) -> std::io::Result<()> {
        let Some(c) = self.conns.get_mut(id).and_then(Option::as_mut) else { return Ok(()) };
        if c.ws.is_some() {
            return self.ws_read(id);
        }
        if c.busy {
            return Ok(());
        }
        if c.deaf {
            c.rbuf.clear();
            return Ok(());
        }
        // What a stream left in the socket.
        if c.unread && read_all(c, &self.sh.cfg.limits, &self.sh.stats) {
            c.close_after = true;
        }
        if c.redirect {
            if let Some(r) = redirect_to_https(&c.rbuf) {
                c.wbuf.extend_from_slice(&r);
                c.rbuf.clear();
                c.close_after = true;
            }
            return Ok(());
        }
        let who = (id, c.gen);
        let req = match parse(c, &self.app.router, &self.sh.cfg.limits) {
            Ok(Some(r)) => {
                // The next request's read time starts now, if it's here already.
                c.reading = (!c.rbuf.is_empty()).then(Instant::now);
                c.served = true;
                r
            }
            Ok(None) => return Ok(()),
            Err(code) => {
                if code == 400 {
                    // Its first line, without the query: what follows may
                    // hold cookies and keys.
                    let line = c.rbuf.split(|b| b"\r\n?".contains(b)).next().unwrap_or(b"");
                    eprintln!("bad request: {:?}", String::from_utf8_lossy(&line[..line.len().min(200)]));
                }
                c.wbuf.extend_from_slice(refusal(code));
                hang_up(c);
                return Ok(());
            }
        };
        c.busy = true;
        c.hears = matches!(&req, Req::Cell(p, _) if self.app.procs[*p].cpu.is_some());
        match req {
            // A new socket is new work: not while memory is short.
            Req::Upgrade(..) | Req::Session(..) if self.full() => {
                self.sh.stats.conns_refused.fetch_add(1, Relaxed);
                self.queue_reply(who, Reply::with_head(503, "retry-after: 1", "{\"error\":\"busy: try again, or another node\"}"));
            }
            Req::Upgrade(name, path, key, head) => {
                let o = owner(&name, self.sh.cfg.threads);
                if o == self.me {
                    self.upgrade(id, name, path, key, head);
                } else {
                    // The object's loop keeps all its sockets: hand this one over.
                    let mut c = self.conns[id].take().unwrap();
                    self.poll.registry().deregister(&mut c.s)?;
                    self.free.push(id);
                    let (tx, waker) = &self.sh.peers[o];
                    self.sh.stats.ws_handoffs.fetch_add(1, Relaxed);
                    let _ = tx.send(Msg::Adopt { s: c.s, rbuf: c.rbuf, tls: c.tls, name, path, key, head });
                    waker.wake()?;
                }
            }
            Req::Stats => {
                // The cells' counts are theirs: ask (`on_up` answers).
                self.stats_waiting.push(who);
                self.down(Down::Stats);
            }
            Req::NewId => self.queue_reply(who, Reply::new(200, format!("{{\"id\":\"{}\"}}", uuid_v7()))),
            Req::NotFound => self.queue_reply(who, Reply::new(404, "{\"error\":\"no route\"}")),
            Req::Static(st, path, accept) => self.queue_static(who, &st, &path, &accept),
            Req::Ping => self.queue_reply(who, Reply::with_head(200, "access-control-allow-origin: *\ncache-control: no-store", "{}")),
            Req::Nodes => {
                let me = self.sh.fleet.as_ref().map_or(0, |f| f.cfg.node);
                let nodes: serde_json::Map<String, serde_json::Value> = self.sh.cfg.public.iter().map(|(n, u)| (n.to_string(), serde_json::Value::String(u.clone()))).collect();
                let body = serde_json::json!({ "me": me, "nodes": nodes, "version": option_env!("COMBD_VERSION").unwrap_or("dev") }).to_string();
                self.queue_reply(who, Reply::with_head(200, "access-control-allow-origin: *", body));
            }
            Req::Session(p, path, key, head) if self.app.procs[p].socket => self.open_session(id, p, path, key, head),
            Req::Session(..) => self.queue_reply(who, Reply::new(404, "{\"error\":\"no WebSocket here\"}")),
            Req::Cell(p, _) if self.app.procs[p].socket => self.queue_reply(who, Reply::new(426, "{\"error\":\"a WebSocket route: upgrade\"}")),
            Req::Cell(p, cell_req) => self.run_cell(Origin::Local(who), p, cell_req, false)?,
            Req::Stream(r) => self.flow_start(id, *r)?,
            Req::Object(name, cell_req) => self.run_obj(Origin::Local(who), name, cell_req)?,
        }
        Ok(())
    }

    /// A request for a worker process, on this loop.
    fn run_cell(&mut self, origin: Origin, p: usize, req: CellReq, stream: bool) -> std::io::Result<()> {
        let origin = self.tok(origin);
        self.down(Down::Worker { origin, proc: p, req, stream });
        Ok(())
    }

    /// A request for an object, on the loop that owns it.
    fn run_obj(&mut self, origin: Origin, name: String, req: CellReq) -> std::io::Result<()> {
        let o = owner(&name, self.sh.cfg.threads);
        if o == self.me {
            self.submit(origin, name, req);
            return Ok(());
        }
        // Another loop owns it: hand the request over.
        self.sh.stats.forwarded.fetch_add(1, Relaxed);
        let origin = match origin {
            Origin::Local(who) => Origin::Remote(self.me, who),
            o => o,
        };
        let (tx, waker) = &self.sh.peers[o];
        let _ = tx.send(Msg::Run { origin, obj: name, req });
        waker.wake()
    }

    /// `call` (with someone to tell) or `send` (`to: None`) from process
    /// `from`. The manifest's `callers` decide; `Err` says why not. A call
    /// always ends in exactly one answer: the target's, or a timeout.
    fn start_call(&mut self, from: usize, msg: &[u8], to: Option<Asker>, head: &str) -> Result<(), String> {
        let before = self.next_call;
        let r = self.try_call(from, msg, to, head);
        // Refused: that's its answer, and no timeout may bring a second.
        if r.is_err() && self.next_call != before {
            // (The first since is this one: sending it may have made others.)
            self.calls.remove(&(before + 1));
        }
        r
    }

    fn try_call(&mut self, from: usize, msg: &[u8], to: Option<Asker>, head: &str) -> Result<(), String> {
        let v: serde_json::Value = serde_json::from_slice(msg).map_err(|_| "want JSON: {\"to\", \"method\", \"path\", \"body\"}".to_string())?;
        let target = v["to"].as_str().ok_or("name the process: \"to\"")?;
        // The cells never have a newer app than the node's: a process past
        // its own is a broken or hostile message (or no app yet).
        let me = self.app.procs.get(from).ok_or_else(|| format!("no process {from}"))?;
        let (caller, tenant) = (&me.name, me.tenant);
        // An object may send itself a message, for later.
        let own = matches!(&to, Some(Asker::Job(name, _)) if v["id"].as_str().is_some_and(|id| self.app.object_name(from, id) == *name) && target == *caller);
        // By name: a caller still on an older version (a deploy just came)
        // is the same process as far as `callers` goes.
        let allowed = |t: &usize| !self.app.router.legacy && self.app.procs[*t].callers.iter().any(|&c| self.app.procs[c].name == *caller);
        let t = self.app.proc_in(tenant, target).filter(|t| own || allowed(t)).ok_or_else(|| format!("denied: {caller} may not call {target}"))?;
        let proc = &self.app.procs[t];
        let method = v["method"].as_str().unwrap_or("POST");
        // combd's own objects' are how a process knows a schedule or a queue:
        // nothing else can send them, from outside or in.
        let ours = me.builtin.is_some() && crate::builtin::METHODS.contains(&method);
        if !ours && !METHODS.contains(&method) {
            return Err(format!("method {method:?}"));
        }
        let path = v["path"].as_str().unwrap_or("/");
        if !path.starts_with('/') || path.contains(char::is_whitespace) {
            return Err("path: want /..., with no spaces".into());
        }
        if !proc.ids && !v["id"].is_null() {
            return Err(format!("{target} is one object: leave out \"id\""));
        }
        // One with ids has its own in the path: it can't tell otherwise.
        let its = v["id"].as_str().filter(|_| proc.ids && proc.builtin.is_some());
        if its.is_some_and(|id| id.contains(char::is_whitespace)) {
            return Err(format!("{target}'s \"id\": no spaces"));
        }
        let path = proc.builtin.map_or(path.to_string(), |rev| crate::builtin::path(rev, &its.map_or(path.to_string(), |id| format!("/{id}{path}"))));
        let bytes = v["body_b64"].as_str().map(|b| crate::ws::unbase64(b).ok_or("body_b64: not base64")).transpose()?;
        let body = bytes.as_deref().unwrap_or(v["body"].as_str().unwrap_or("").as_bytes());
        let line = |kind: &str| CellReq::with_head(format!("{kind} {method} {path}"), head, body);
        let timeout = v["timeout_ms"].as_u64().map_or(proc.timeout, |ms| Duration::from_millis(ms).min(proc.timeout));
        if v.get("ws").is_some() && (to.is_some() || !proc.socket) {
            return Err("\"ws\" goes straight to a session's socket: send it to a socket process, don't call".into());
        }
        let stops = v["stop_on_timeout"] == true;
        let origin = match to {
            Some(to) => {
                self.next_call += 1;
                self.calls.insert(self.next_call, (to, Instant::now() + timeout, stops));
                Origin::Call(self.me, self.next_call, stops)
            }
            None => Origin::Discard,
        };
        let r = if let (true, Some(ids), Some(text)) = (proc.socket, v["ids"].as_array(), v["ws"].as_str()) {
            // To many sessions' sockets at once (`"ids"`): the frame is made
            // once, and each socket on this loop gets a copy. A chunk telling
            // its watchers is one send, not one each.
            let frame = crate::ws::encode(1, text.as_bytes());
            let me = self.sh.fleet.as_ref().map_or(0, |f| f.cfg.node);
            let threads = self.sh.cfg.threads;
            for sock in ids.iter().filter_map(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))) {
                match (&self.sh.fleet, ((sock >> 28) & 0xff) as usize % threads) {
                    // ponytail: one wire frame per socket on another node; one per node is next.
                    (Some(f), _) if Self::sock_node(sock) != me => f.wire.push(Self::sock_node(sock), Frame::WsPush { name: self.app.object_name(t, &format!("~{sock}")), sock, op: 1, payload: text.as_bytes().to_vec() }),
                    (_, l) if l == self.me => {
                        self.ws_frame(&self.app.object_name(t, &format!("~{sock}")), sock, 1, &frame).map_err(|e| e.to_string())?;
                    }
                    (_, l) => {
                        let (tx, waker) = &self.sh.peers[l];
                        let _ = tx.send(Msg::WsPush { name: self.app.object_name(t, &format!("~{sock}")), sock, op: 1, payload: text.as_bytes().to_vec() });
                        let _ = waker.wake();
                    }
                }
            }
            Ok(())
        } else if proc.socket {
            let sock = v["id"].as_str().and_then(|id| id.parse::<u64>().ok()).ok_or(format!("{target} is a socket process: name the session, \"id\""))?;
            let name = self.app.object_name(t, &format!("~{sock}"));
            let (node, me) = (Self::sock_node(sock), self.sh.fleet.as_ref().map_or(0, |f| f.cfg.node));
            match (v["ws"].as_str(), &self.sh.fleet) {
                // Straight to its socket, without running it.
                (Some(text), Some(f)) if node != me => {
                    f.wire.push(node, Frame::WsPush { name, sock, op: 1, payload: text.as_bytes().to_vec() });
                    Ok(())
                }
                (Some(text), _) => match owner(&name, self.sh.cfg.threads) {
                    l if l == self.me => self.ws_local(&name, sock, 1, text.as_bytes()),
                    l => {
                        let (tx, waker) = &self.sh.peers[l];
                        let _ = tx.send(Msg::WsPush { name, sock, op: 1, payload: text.as_bytes().to_vec() });
                        waker.wake()
                    }
                },
                (None, Some(_)) if node != me => {
                    self.forward(node, FReq { origin, name, cell_req: line("do"), hops: 0, act: 0, resp: None, ws: vec![], retries: 0, seq: None, stopped: false });
                    Ok(())
                }
                (None, _) => self.run_obj(origin, name, line("do")),
            }
        } else if proc.durable {
            let id = Some(crate::builtin::ID).filter(|_| !proc.ids).or(v["id"].as_str().filter(|id| !id.is_empty() && !id.contains('/'))).ok_or(format!("{target} is durable: name the object, \"id\""))?;
            let name = self.app.object_name(t, id);
            if name.len() > MAX_NAME {
                return Err("id: too long".into());
            }
            // `"node"`: start (or reach) the object on that node, as a
            // matchmaker does to put a match near both players.
            match (v["node"].as_u64(), &self.sh.fleet) {
                (Some(n), Some(f)) if n as u32 != f.cfg.node && f.cfg.peers.contains_key(&(n as u32)) => {
                    self.forward(n as u32, FReq { origin, name, cell_req: line("do"), hops: 0, act: 0, resp: None, ws: vec![], retries: 0, seq: None, stopped: false });
                    Ok(())
                }
                _ => self.run_obj(origin, name, line("do")),
            }
        } else {
            self.run_cell(origin, t, line("api"), false)
        };
        r.map_err(|e: std::io::Error| e.to_string())
    }

    /// May process `proc` lease from pool `pool`? Its `callers` decide (with
    /// no manifest, anyone may).
    fn may_lease(&self, proc: usize, pool: &str) -> Result<(), String> {
        if self.app.router.legacy || self.app.procs[proc].owns.iter().any(|p| p == pool) {
            return Ok(());
        }
        Err(format!("denied: {} isn't one of pool {pool}'s callers", self.app.procs[proc].name))
    }

    /// A `call` is answered: tell whoever waits (once; a late answer is dropped).
    fn call_done(&mut self, id: u64, r: Reply) {
        let Some((to, ..)) = self.calls.remove(&id) else { return };
        let to = match to {
            Asker::Cell(to) => to,
            Asker::Cron(p) => return self.cron_told(p, r.status),
            Asker::Beat(name) => return self.source_told(&name, r.status),
            Asker::Source(feed, token) => return feed.answered(token, (200..300).contains(&r.status), Instant::now()),
            // A queue reads its consumer's answer. Others need only the why.
            Asker::Job(name, id) => {
                let whole = self.app.proc_of(&name).is_some_and(|p| p.builtin.is_some());
                return match (whole, r.body.len()) {
                    (true, ANSWER_MAX..) => self.job_answered(name, id, 0, "the answer's too long"),
                    (true, n) => self.job_answered(name, id, r.status, &String::from_utf8_lossy(&r.body[..n])),
                    (false, n) => self.job_answered(name, id, r.status, &String::from_utf8_lossy(&r.body[..n.min(500)])),
                };
            }
        };
        // Bytes that aren't text can't go in JSON as they are: `body_b64` has
        // them, and `body` what can be read.
        let mut v = serde_json::json!({ "status": r.status, "body": String::from_utf8_lossy(&r.body) });
        if std::str::from_utf8(&r.body).is_err() {
            v["body_b64"] = crate::ws::base64(&r.body).into();
        }
        self.call_reply(to, v.to_string().into_bytes());
    }

    fn call_reply(&mut self, to: CallTo, payload: Vec<u8>) {
        self.down(Down::Back { to, back: Back::Answer(payload) });
    }

    /// Apps with schedules that are new here (a deploy, or this node's
    /// start) have the object that keeps them told: it takes up what changed,
    /// and sets its alarm. Every node does, and again until it's answered; it
    /// comes to nothing the second time.
    fn cron_start(&mut self) {
        let now = Instant::now();
        if self.me != 0 || self.line.is_none() || self.crons_seen.is_some_and(|t| now < t + Duration::from_millis(500)) {
            return;
        }
        self.crons_seen = Some(now);
        let app = self.app.clone();
        self.crons.retain(|&p, _| app.procs.get(p).is_some_and(|x| !x.retired));
        for (p, _) in app.procs.iter().enumerate().filter(|(_, x)| !x.retired && x.name == crate::cron::PROC) {
            if self.crons.get(&p).is_some_and(|again| again.is_none_or(|t| t > now)) {
                continue;
            }
            self.crons.insert(p, Some(now + Duration::from_secs(60)));
            self.next_call += 1;
            self.calls.insert(self.next_call, (Asker::Cron(p), now + Duration::from_secs(30), false));
            let (origin, name) = (Origin::Call(self.me, self.next_call, false), app.object_name(p, crate::builtin::ID));
            if let Err(e) = self.run_obj(origin, name, "do START /".into()) {
                eprintln!("cron: {e}");
            }
        }
    }

    /// How long an object that answered lets its node read: a fleet's lease.
    fn source_lease(&self) -> Duration {
        Duration::from_millis(self.sh.fleet.as_ref().map_or(10_000, |f| f.cfg.lease_ms))
    }

    /// The apps' sources: every node asks for each one's object, so it runs
    /// somewhere, and moves when it must. Where it does (`WsOut::Source`),
    /// this connects it, and makes its calls.
    fn source_tick(&mut self) {
        let now = Instant::now();
        if self.sources_gen != self.app_gen {
            self.sources_gen = self.app_gen;
            let app = self.app.clone();
            let mut had = std::mem::take(&mut self.sources);
            for (p, x) in app.procs.iter().enumerate().filter(|(_, x)| !x.retired) {
                let Some(cfg) = &x.source else { continue };
                let name = app.object_name(p, crate::builtin::ID);
                if owner(&name, self.sh.cfg.threads) == self.me {
                    let same = had.get(&name).is_some_and(|s| s.cfg == *cfg);
                    let s = if same { had.remove(&name) } else { None };
                    self.sources.insert(name, s.unwrap_or_else(|| crate::source::Source::new(cfg.clone())));
                }
            }
            had.values_mut().for_each(|s| s.stop());
        }
        if self.sources.is_empty() || self.sources_seen.elapsed() < TICK / 2 {
            return;
        }
        self.sources_seen = now;
        let lease = self.source_lease();
        for name in self.sources.keys().cloned().collect::<Vec<_>>() {
            let s = self.sources.get_mut(&name).unwrap();
            if self.line.is_some() && now >= s.beat {
                // (Until it's told: `source_told`.)
                s.beat = now + 2 * lease;
                self.next_call += 1;
                self.calls.insert(self.next_call, (Asker::Beat(name.clone()), now + lease, false));
                if let Err(e) = self.run_obj(Origin::Call(self.me, self.next_call, false), name.clone(), "do BEAT /".into()) {
                    eprintln!("source {name}: {e}");
                }
            }
            let Some(s) = self.sources.get_mut(&name) else { continue };
            let (tx, waker) = self.sh.peers[self.me].clone();
            let to = name.clone();
            let hold = s.start(&name, now, move || {
                Box::new(move || {
                    let _ = tx.send(Msg::Source(to.clone()));
                    let _ = waker.wake();
                })
            });
            if let (Some(hold), Some(p)) = (hold, self.app.object_proc(&name)) {
                // (Dropped, with no pools, it says so.)
                match (&self.sources[&name].cfg.pool, &self.sh.pg) {
                    (Some(pool), Some(pools)) => pools.hold(&self.app.pool_key(p, pool), hold),
                    (None, _) => crate::source::alone(hold),
                    _ => {}
                }
            }
            self.source_pump(&name);
        }
    }

    /// Ask again: a third of a lease on, or sooner if nobody has it.
    fn source_told(&mut self, name: &str, status: u16) {
        let wait = if status == 200 { self.source_lease() / 3 } else { Duration::from_millis(500) };
        if let Some(s) = self.sources.get_mut(name) {
            s.beat = Instant::now() + wait;
        }
    }

    /// Hand on what a source has, as much as may be at work.
    fn source_pump(&mut self, name: &str) {
        let Some(feed) = self.sources.get(name).and_then(|s| s.feed()) else { return };
        while let Some((token, call)) = feed.next(Instant::now()) {
            if let Err(e) = self.call_from(name, &call, Some(Asker::Source(feed.clone(), token)), "") {
                feed.answered(token, false, Instant::now());
                if let Some(s) = self.sources.get_mut(name) {
                    s.say(name, &e);
                }
            }
        }
    }

    /// Done, or again in a while.
    fn cron_told(&mut self, p: usize, status: u16) {
        self.crons.insert(p, (status != 200).then(|| Instant::now() + Duration::from_secs(2)));
    }

    /// `call`s past their time get a timeout. What they called goes on,
    /// unless they said `stop_on_timeout`.
    fn calls_due(&mut self) {
        let now = Instant::now();
        let late: Vec<u64> = self.calls.iter().filter(|(_, (_, at, _))| *at <= now).map(|(&id, _)| id).collect();
        let mut stops = Stops::new();
        for id in late {
            let (to, _, stop) = self.calls.remove(&id).unwrap();
            if stop {
                stops.insert((false, self.me, id));
            }
            match to {
                Asker::Cron(p) => self.cron_told(p, 0),
                Asker::Beat(name) => self.source_told(&name, 0),
                Asker::Source(feed, token) => feed.answered(token, false, now),
                Asker::Job(name, id) => self.job_answered(name, id, 0, "timeout"),
                Asker::Cell(to) => self.call_reply(to, json_err("timeout")),
            }
        }
        self.stop_everywhere(stops);
    }

    /// These calls' callers gave up on them, and want them to end
    /// (`stop_on_timeout`). An object's may be on any loop.
    fn stop_everywhere(&mut self, all: Stops) {
        if all.is_empty() {
            return;
        }
        for (i, (tx, waker)) in self.sh.peers.iter().enumerate().filter(|(i, _)| *i != self.me) {
            let _ = (i, tx.send(Msg::Stop(all.clone())), waker.wake());
        }
        self.stop(&all);
    }

    /// Requests here that came from `all` end: the cells hear of theirs, the
    /// core's that haven't begun never do (`Effect::Run`), and one passed on
    /// to another node is stopped there. A node that doesn't know the word
    /// (0.1) says 503 to it, and lets it run.
    /// ponytail: walks what's in flight, once for all that timed out in a
    /// turn; an index by caller if that ever shows.
    fn stop(&mut self, all: &Stops) {
        let mut gone: Vec<(Origin, String)> = self.tokens.iter().filter(|(_, o)| o.among(all)).map(|(&t, _)| (Origin::Token(t), String::new())).collect();
        for (&r, fr) in self.freqs.iter_mut().filter(|(_, fr)| fr.origin.among(all)) {
            fr.stopped = true;
            if fr.act != 0 && fr.resp.is_none() {
                gone.push((Origin::Fleet(r), fr.name.clone()));
            }
        }
        if !gone.is_empty() {
            self.down(Down::Stop(gone));
        }
        let Some(f) = &self.sh.fleet else { return };
        for (id, (_, node, .., name)) in self.wire_out.iter().filter(|(_, (o, ..))| o.among(all)) {
            f.wire.send(*node, Frame::Forward { id: f.next_id.fetch_add(1, Relaxed), name: STOP.into(), req: format!("{id} {name}").as_str().into() }, self.me);
        }
    }

    /// A durable send goes to its process, with what lets a receiving object
    /// tell a repeat (`jobs.rs`).
    fn job_send(&mut self, name: &str, j: crate::jobs::Job) -> std::io::Result<()> {
        if let Err(e) = self.call_from(name, &j.msg, Some(Asker::Job(name.to_string(), j.id)), &j.head(name)) {
            self.job_answered(name.to_string(), j.id, 0, &e);
        }
        Ok(())
    }

    /// A message with nobody to tell that it was refused. (Some of why is the
    /// app's own words, and it may send as many as it likes.)
    fn refused(&self, from: Option<usize>, what: &str, why: &str) {
        let line = || format!("{what}: {}", crate::applog::brief(why));
        match from.and_then(|p| self.app.procs.get(p)) {
            Some(p) => crate::applog::Log::new(&self.app.tenants[p.tenant].key(), &p.name).note(line),
            None => eprintln!("{}", line()),
        }
    }

    /// A call from object `name` (`start_call`), if its app is still here.
    fn call_from(&mut self, name: &str, msg: &[u8], to: Option<Asker>, head: &str) -> Result<(), String> {
        let from = self.app.object_proc(name).ok_or("its app is gone")?;
        // To itself (`jobs::first_due`): by its own name.
        let mut v: serde_json::Value = serde_json::from_slice(msg).unwrap_or_default();
        if v["self"] == true && matches!(to, Some(Asker::Job(..))) {
            v["to"] = self.app.procs[from].name.as_str().into();
            v["id"] = name.splitn(4, '/').nth(3).unwrap_or(name).into();
            return self.start_call(from, v.to_string().as_bytes(), to, head);
        }
        self.start_call(from, msg, to, head)
    }

    /// What came of it goes to its object, wherever that runs now.
    fn job_answered(&mut self, name: String, id: u64, status: u16, why: &str) {
        if let Err(e) = self.run_obj(Origin::Discard, name, crate::jobs::done(id, status, why)) {
            eprintln!("a message's answer: {e}");
        }
    }

    /// The node's: a request goes to the cells as a token (`Origin::Token`),
    /// unless it's one of their own kinds (an alarm, a beat, the core's).
    fn tok(&mut self, origin: Origin) -> Origin {
        if !matches!(origin, Origin::Local(_) | Origin::Remote(..) | Origin::Wire(..) | Origin::Socket(..) | Origin::Call(..)) {
            return origin;
        }
        self.next_token += 1;
        let t = self.next_token;
        self.tokens.insert(t, origin);
        if let Origin::Local(who) = origin {
            if let Some(c) = self.conn(who) {
                c.token = Some(t);
            }
        }
        Origin::Token(t)
    }

    /// Run a request on an object this loop owns, now or after the ones ahead of it.
    fn submit(&mut self, origin: Origin, name: String, req: CellReq) {
        // No cells (they're starting again): no use claiming objects for
        // them. (The core's own runs never come now: it serves nothing
        // until the cells restore it.)
        if self.line.is_none() && !matches!(origin, Origin::Fleet(_)) {
            return drop(self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}")));
        }
        // Its app or process isn't here: another loop may have picked up a
        // deploy before this one. If not, it's one to try again (this node
        // may be the last to hear of it); an alarm or a beat goes on to the
        // cells, who keep it for when the app is back.
        if self.app.object_proc(&name).is_none() {
            self.pick_up_app();
            if self.app.object_proc(&name).is_none() && !matches!(origin, Origin::Fleet(_) | Origin::Tick | Origin::Alarm { .. }) {
                return drop(self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}")));
            }
        }
        if session_sock(&name).is_some() && self.app.proc_of(&name).is_some_and(|p| p.socket) {
            let origin = self.tok(origin);
            return self.down(Down::Run { origin, name, req, new: false });
        }
        // From a node with a newer version of the app, for a process this one
        // hasn't heard of yet: not a 404, it will be here in a moment.
        if matches!(origin, Origin::Wire(..)) && self.app.object_proc(&name).is_none() {
            return drop(self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}")));
        }
        // A full mailbox refuses what's new: not what the host itself owes
        // the object (alarms, beats, closes). The cells, who hold the
        // mailbox, check; a core's request is new if what it carries is.
        let host_owes = |o: &Origin| matches!(o, Origin::Alarm { .. } | Origin::Tick);
        let new = !req.starts_with("do WSCLOSE ")
            && !req.starts_with("do JOBDONE ")
            && match origin {
                Origin::Fleet(r) => self.freqs.get(&r).is_some_and(|fr| !host_owes(&fr.origin)),
                o => !host_owes(&o),
            };
        if self.core.is_some() && !matches!(origin, Origin::Fleet(_)) {
            let hops = if let Origin::Wire(_, id, _) = origin { ((id >> HOP_SHIFT) as u8).saturating_add(1) } else { 0 };
            // Pinned, and this node isn't in its regions: there, if one is
            // up and it isn't running here (a fallback during an outage).
            // With no fallback, a node outside never claims it.
            if let Some(pin) = self.app.proc_of(&name).and_then(|p| p.pin.clone()) {
                let f = &self.sh.fleet.as_ref().unwrap().cfg;
                let all: Vec<own::Node> = f.peers.keys().copied().chain([f.node]).collect::<BTreeSet<_>>().into_iter().collect();
                let ok = crate::fleet::pinned(&f.regions, &f.areas, &all, &pin.places);
                if !ok.contains(&f.node) {
                    let (now, obj) = (self.core_now(), own::obj_id(&name));
                    let core = self.core.as_ref().unwrap();
                    if !pin.fallback && core.home(now, obj, &ok).is_none() {
                        return drop(self.deliver(origin, Reply::new(503, "{\"error\":\"its regions are down\"}")));
                    }
                    if hops == 0 {
                        if let Some(n) = core.place(now, obj, &ok) {
                            return self.forward(n, FReq { origin, name, cell_req: req, hops: 0, act: 0, resp: None, ws: vec![], retries: 0, seq: None, stopped: false });
                        }
                    } else if !pin.fallback {
                        return drop(self.deliver(origin, Reply::new(503, "{\"error\":\"retry\"}")));
                    }
                }
            }
            // Spread: a new object starts where its name says, not here.
            // (A name with no app here, as before any deploy: no process to ask.)
            if let (0, Some(scope)) = (hops, self.app.proc_of(&name).and_then(|p| p.spread)) {
                let f = &self.sh.fleet.as_ref().unwrap().cfg;
                let all: Vec<own::Node> = f.peers.keys().copied().chain([f.node]).collect::<BTreeSet<_>>().into_iter().collect();
                let among = crate::fleet::among(&f.regions, f.node, &all, scope);
                let now = self.core_now();
                if let Some(n) = self.core.as_ref().unwrap().place(now, own::obj_id(&name), &among) {
                    return self.forward(n, FReq { origin, name, cell_req: req, hops: 0, act: 0, resp: None, ws: vec![], retries: 0, seq: None, stopped: false });
                }
            }
            return self.fleet_request(origin, name, req, hops);
        }
        let origin = self.tok(origin);
        self.down(Down::Run { origin, name, req, new });
    }

    fn core_now(&self) -> u64 {
        self.sh.fleet.as_ref().map_or(0, |f| f.start.elapsed().as_millis() as u64)
    }

    /// Hand the core an event, then do what it says.
    /// Peers not heard from for a lease (or never).
    fn quiet_peers(&self) -> Vec<own::Node> {
        let f = self.sh.fleet.as_ref().unwrap();
        let heard = f.heard.lock().unwrap();
        let lease = Duration::from_millis(f.cfg.lease_ms);
        f.cfg.peers.keys().filter(|&&p| p != f.cfg.node && heard.get(&p).is_none_or(|(_, t)| t.elapsed() >= lease)).copied().collect()
    }

    /// "This node is alive", to every peer. From loop 0's tick, so a node
    /// whose loops stop or stall goes quiet, and gets taken over.
    fn heartbeat(&self) {
        let f = self.sh.fleet.as_ref().unwrap();
        for &p in f.cfg.peers.keys().filter(|&&p| p != f.cfg.node) {
            f.wire.push(p, Frame::Heartbeat { node: f.cfg.node, boot: f.boot });
        }
    }

    fn core_on(&mut self, ev: own::Event) {
        let now = self.core_now();
        let core = self.core.as_mut().expect("fleet mode");
        let was = core.stats;
        let effects = core.on(now, ev);
        let (st, now) = (&self.sh.stats, core.stats);
        st.peer_acks.fetch_add(now.peer_acks - was.peer_acks, Relaxed);
        st.bucket_acks.fetch_add(now.bucket_acks - was.bucket_acks, Relaxed);
        st.fences.fetch_add(now.fences - was.fences, Relaxed);
        st.tail_entries.fetch_add(now.tail_entries - was.tail_entries, Relaxed);
        st.uploads.fetch_add(now.uploads - was.uploads, Relaxed);
        st.lease_reads.fetch_add(now.lease_reads - was.lease_reads, Relaxed);
        st.fence_waits.fetch_add(now.fence_waits - was.fence_waits, Relaxed);
        st.gc_deleted.fetch_add(now.gc_deleted - was.gc_deleted, Relaxed);
        st.moves.fetch_add(now.moves - was.moves, Relaxed);
        st.reseats.fetch_add(now.reseats - was.reseats, Relaxed);
        for e in effects {
            self.effect(e);
        }
    }

    fn fleet_request(&mut self, origin: Origin, name: String, cell_req: CellReq, hops: u8) {
        self.next_req += 1;
        let req = self.next_req;
        let obj = own::obj_id(&name);
        self.names.insert(obj, name.clone());
        self.freqs.insert(req, FReq { origin, name, cell_req, hops, act: 0, resp: None, ws: vec![], retries: 0, seq: None, stopped: false });
        // Sent here by another node: it thinks we own it, so read the
        // record, not a hint that may point straight back.
        self.core_on(if hops > 0 { own::Event::Forwarded { obj, req } } else { own::Event::Request { obj, req } });
    }

    fn job(&self, job: Job) {
        let _ = self.sh.fleet.as_ref().unwrap().jobs.lock().unwrap().send(job);
    }

    fn effect(&mut self, e: Effect) {
        match e {
            Effect::Call { op, call } => self.job(Job::Call { op, call, back: self.me }),
            Effect::Answer { req, ans } => {
                let Some(mut fr) = self.freqs.remove(&req) else { return };
                // A stretch's (`core_part`) has no answer.
                let part = (fr.resp.is_none() && !fr.ws.is_empty()).then(|| fr.ws.iter().map(WsOut::len).sum());
                let mut ws = std::mem::take(&mut fr.ws);
                if !matches!(ans, own::Answer::Done { .. }) {
                    // It never left: what the cell waits on is an error.
                    for out in ws.drain(..) {
                        if let WsOut::Call(to, _) | WsOut::Db(to, _) = out {
                            self.call_reply(to, b"{\"error\":\"retry\",\"kind\":\"busy\",\"sent\":false}".to_vec());
                        }
                    }
                }
                let name = fr.name.clone();
                if let Some(bytes) = part {
                    self.down(Down::Left { name: fr.name.clone(), bytes });
                }
                // Its answer proves the state it ran on: alarm keys only
                // older states needed may go.
                if let (own::Answer::Done { .. }, Some(seq)) = (&ans, fr.seq) {
                    if let Some(f) = self.owned.get_mut(&fr.name).filter(|f| f.act == fr.act) {
                        f.keys.proven(seq);
                        self.reconcile(&fr.name);
                    }
                }
                let reply = match ans {
                    own::Answer::Done { .. } => fr.resp.unwrap_or(Reply::new(500, "{\"error\":\"no answer\"}")),
                    own::Answer::Failed => Reply::new(503, "{\"error\":\"retry\"}"),
                    // Nobody waits for it: it goes nowhere else.
                    _ if fr.stopped => Reply::new(499, "{\"error\":\"stopped\"}"),
                    // It never ran: route it again (the core now knows who
                    // won the object), so nobody sees the race.
                    own::Answer::NotRun if fr.retries < MAX_NOT_RUN => {
                        self.next_req += 1;
                        let req = self.next_req;
                        let obj = own::obj_id(&fr.name);
                        self.names.insert(obj, fr.name.clone());
                        self.freqs.insert(req, FReq { retries: fr.retries + 1, act: 0, resp: None, ws: vec![], seq: None, ..fr });
                        return self.core_on(own::Event::Request { obj, req });
                    }
                    own::Answer::NotRun => Reply::new(503, "{\"error\":\"retry\"}"),
                    // Elsewhere (or moved there while it waited): on, a hop
                    // like any other, so nothing bounces between nodes.
                    own::Answer::Redirect(n) | own::Answer::Moved(n) if fr.hops < MAX_HOPS => return self.forward(n, fr),
                    own::Answer::Redirect(_) | own::Answer::Moved(_) => Reply::new(503, "{\"error\":\"retry\"}"),
                };
                let _ = self.deliver(fr.origin, reply);
                // After its answer: a socket it accepts is open from then on,
                // and what's sent to it before would be lost.
                let _ = self.apply_ws(&name, ws);
            }
            Effect::Run { obj: _, act, req } => {
                let Some(fr) = self.freqs.get_mut(&req) else { return };
                fr.act = act;
                let (name, cell_req) = (fr.name.clone(), fr.cell_req.clone());
                if fr.stopped {
                    return self.core_ran(name, req, Reply::new(499, "{\"error\":\"stopped\"}"), None, vec![], vec![]);
                }
                // Placement counts what people send, by the node it came in
                // through: not the host's own alarms and beats.
                let f = self.sh.fleet.as_ref().unwrap();
                let via = match fr.origin {
                    Origin::Wire(_, _, from) => from,
                    Origin::Alarm { .. } | Origin::Fleet(_) | Origin::Tick => None,
                    _ => Some(f.cfg.node),
                };
                if let Some(n) = via.filter(|_| f.cfg.place_ms > 0 && self.app.proc_of(&name).is_some_and(|p| p.nearest && p.spread.is_none())) {
                    *self.traffic.entry(name.clone()).or_default().entry(n).or_default() += 1;
                }
                self.submit(Origin::Fleet(req), name, cell_req);
            }
            Effect::Seal { obj, act, image } => {
                if let Some(name) = self.names.get(&obj).cloned() {
                    if let Some(f) = self.owned.get_mut(&name) {
                        f.asked = image.clone();
                    }
                    self.down(Down::Seal { name, act, image });
                }
            }
            Effect::PutImage { obj, act } => {
                let Some(name) = self.names.get(&obj).cloned() else { return };
                if let Some((key, entry)) = self.owned.get_mut(&name).and_then(|f| f.image.take()) {
                    self.job(Job::Image { obj, act, key, entry, back: self.me });
                }
            }
            // A few at a time: each fetches its segments 16 at once and
            // holds them all. 64 cold objects at once on a 1-CPU node were
            // 512 bucket calls together: they timed out, and memory ran short.
            Effect::Restore { obj, act, segs, image } => {
                let job = Job::Fetch { obj, act, segs, image, back: self.me };
                if self.restoring < self.sh.cfg.restores_at_once {
                    self.restoring += 1;
                    self.job(job);
                } else {
                    self.restores.push_back(job);
                }
            }
            Effect::Peer { op, node, call } => {
                let f = self.sh.fleet.as_ref().unwrap();
                let id = f.next_id.fetch_add(1, Relaxed);
                self.peer_out.insert(id, (op, node, Instant::now(), self.forward_limit(node)));
                if node == f.cfg.node {
                    let _ = f.peer_store.lock().unwrap().send((call, PeerBack::Loop(self.me, id)));
                } else {
                    f.wire.send(node, Frame::Peer { id, call }, self.me);
                }
            }
            Effect::Handed { obj, to } => {
                if let (Some(name), Some(f)) = (self.names.get(&obj), &self.sh.fleet) {
                    let id = f.next_id.fetch_add(1, Relaxed);
                    f.wire.send(to, Frame::Forward { id, name: CLAIM.into(), req: name.as_str().into() }, self.me);
                }
            }
            // In a fleet the bucket has it all, and the file is only this
            // node's copy: it goes too, or every object ever served here
            // would stay on its disk.
            Effect::Drop { obj } => {
                if let Some(name) = self.names.get(&obj).cloned() {
                    self.owned.remove(&name);
                    self.anchored.remove(&name);
                    if let Some(s) = self.sources.get_mut(&name) {
                        s.stop();
                    }
                    self.down(Down::Drop { name });
                }
            }
        }
    }

    /// An object's segments arrived: the cells rebuild its database.
    fn fetched(&mut self, obj: own::Obj, act: Act, data: Result<Vec<Vec<u8>>, String>, index: Vec<String>, image: Option<String>) {
        let Some(name) = self.names.get(&obj).cloned() else { return };
        // For cells that died since: the core gave it up (`Event::Lost`).
        if !self.core.as_ref().is_some_and(|c| c.wants_restore(obj, act)) {
            return;
        }
        // A new object (nothing to restore) on a disk nearly full, or one
        // the policy refuses (`policy::new_object`): refused, as alone
        // (`submit`). One that exists still comes back.
        let segs = match data {
            Ok(segs) if segs.is_empty() && self.sh.stats.disk_low.load(Relaxed) == 1 => Err("no room for new objects".to_string()),
            Ok(segs) if segs.is_empty() => crate::policy::new_object(&name).map(|()| segs),
            d => d,
        };
        self.owned.remove(&name);
        self.restore_index.insert((name.clone(), act), (index, image.clone()));
        self.down(Down::Restore { name, act, segs, image });
    }

    /// The node's side of eviction: hand idle objects back to the core,
    /// unless their alarm keys or a seal are still on their way.
    fn idle(&mut self, names: Vec<String>) {
        for name in names {
            if self.owned.get(&name).is_some_and(|f| f.keys.busy() || f.seal_wait.is_some()) {
                continue;
            }
            self.core_on(own::Event::Release { obj: own::obj_id(&name) });
            if !self.owned.contains_key(&name) {
                self.sh.stats.evictions.fetch_add(1, Relaxed);
            }
        }
    }

    /// The node's side of a restore: the object's keys in the alarm index,
    /// from what the bucket listed and the alarm it holds; then the core.
    fn restored(&mut self, name: String, act: Act, alarm: Option<Option<i64>>, image: Option<(String, Vec<u8>)>) {
        let obj = own::obj_id(&name);
        // (Not one we asked for: nothing.)
        let Some((index, key)) = self.restore_index.remove(&(name.clone(), act)) else { return };
        // The key is the one asked for, whatever the cells say (`Owned`).
        if let (Some(key), Some((_, entry))) = (key, image) {
            self.job(Job::Image { obj, act, key, entry, back: self.me });
        }
        if let Some(alarm) = alarm {
            self.owned.insert(name.clone(), Owned { act, keys: AlarmKeys::restored(obj, alarm, index, Default::default()), seal_wait: None, image: None, asked: None });
            self.reconcile(&name);
        }
        self.core_on(own::Event::Restored { obj, act, ok: alarm.is_some() });
    }

    /// The node's side of a seal. The index must have the committed alarm
    /// before the segment that holds it goes up, or a crash could leave an
    /// alarm nobody finds. (Not what storage reads now: a request may be
    /// mid-transaction.)
    fn sealed(&mut self, name: String, act: Act, changes: Result<Vec<u8>, String>, image: Option<(String, Vec<u8>)>) {
        // The cells dropped it, with what it hadn't sealed: so does the core
        // (failing what waits on that), to claim it again when asked.
        let Ok(changes) = changes else {
            return self.core_on(own::Event::Gone { obj: own::obj_id(&name), act });
        };
        if let Some(f) = self.owned.get_mut(&name).filter(|f| f.act == act) {
            f.image = f.asked.take().zip(image).map(|(key, (_, entry))| (key, entry));
        }
        if let Some(f) = self.owned.get_mut(&name).filter(|f| !f.keys.sealable()) {
            f.seal_wait = Some((act, changes));
            self.reconcile(&name);
        } else {
            self.core_on(own::Event::Sealed { obj: own::obj_id(&name), act, changes });
        }
    }

    /// The node's side of `Ran`: hold the answer (and its sends) for the
    /// core, and say what ran. The rest of a batch changed nothing more
    /// than the first did, so they go to the core as unchanged, after it:
    /// answered once its writes are proven.
    fn core_ran(&mut self, name: String, req: own::ReqId, reply: Reply, wrote: Option<Option<i64>>, ws: Vec<WsOut>, rest: Vec<(own::ReqId, Reply)>) {
        if let (Some(alarm), Some(f)) = (wrote, self.owned.get_mut(&name)) {
            f.keys.committed(alarm);
        }
        let seq = self.owned.get(&name).map(|f| f.keys.seq());
        let rest: Vec<(own::Act, own::ReqId, bool)> = rest
            .into_iter()
            .filter_map(|(r, resp)| {
                let fr = self.freqs.get_mut(&r)?;
                fr.seq = seq;
                fr.resp = Some(resp);
                Some((fr.act, r, !matches!(fr.origin, Origin::Tick)))
            })
            .collect();
        let act = self.freqs.get_mut(&req).map(|fr| {
            fr.resp = Some(reply);
            fr.seq = seq;
            fr.ws = ws;
            // An object's own beat: its answer goes nowhere (see `Ran`).
            (fr.act, !matches!(fr.origin, Origin::Tick))
        });
        self.reconcile(&name);
        if let Some((act, proof)) = act {
            self.core_on(own::Event::Ran { obj: own::obj_id(&name), act, req, changed: wrote.is_some(), proof });
        }
        for (act, req, proof) in rest {
            self.core_on(own::Event::Ran { obj: own::obj_id(&name), act, req, changed: false, proof });
        }
    }

    /// The node's side of `Part`: a request of its own to the core, which
    /// says when what it lets out may go. It's for the activation the cells
    /// have: the line is in order, so what they said before a restore came
    /// before it was heard of here.
    fn core_part(&mut self, name: String, wrote: Option<Option<i64>>, ws: Vec<WsOut>) {
        let own = self.owned.get_mut(&name).map(|f| {
            if let Some(alarm) = wrote {
                f.keys.committed(alarm);
            }
            (f.act, f.keys.seq())
        });
        let (act, seq) = own.unzip();
        self.next_req += 1;
        let req = self.next_req;
        let act = act.unwrap_or_default();
        self.freqs.insert(req, FReq { origin: Origin::Discard, name: name.clone(), cell_req: "".into(), hops: 0, act, resp: None, ws, retries: 0, seq, stopped: false });
        self.reconcile(&name);
        self.core_on(own::Event::Part { obj: own::obj_id(&name), act, req, changed: wrote.is_some() });
    }

    /// The node's side of `Skipped`.
    fn skipped(&mut self, name: &str, req: own::ReqId) {
        let seq = self.owned.get(name).map(|f| f.keys.seq());
        let act = self.freqs.get_mut(&req).map(|fr| {
            fr.resp = Some(Reply::new(200, "{}"));
            fr.seq = seq;
            fr.act
        });
        self.reconcile(name);
        if let Some(act) = act {
            self.core_on(own::Event::Ran { obj: own::obj_id(name), act, req, changed: false, proof: true });
        }
    }

    /// Make the object's next alarm index call, if one is due, and release
    /// a seal that was waiting for the index.
    fn reconcile(&mut self, name: &str) {
        let Some(f) = self.owned.get_mut(name) else { return };
        let op = f.keys.next(rand_u64);
        let sealed = if f.keys.sealable() { f.seal_wait.take() } else { None };
        if let Some(op) = op {
            self.job(Job::Index { name: name.to_string(), op, back: self.me });
        }
        if let Some((act, changes)) = sealed {
            self.core_on(own::Event::Sealed { obj: own::obj_id(name), act, changes });
        }
    }

    /// Placement, when its window is up (the node's).
    fn place_due(&mut self) {
        let place_ms = self.sh.fleet.as_ref().unwrap().cfg.place_ms;
        if place_ms > 0 && self.last_place.elapsed() >= Duration::from_millis(place_ms) {
            self.place();
        }
    }

    /// Placement, once a window (`COMBD_PLACE_MS`): each object run here
    /// gets a home from its process's placement (`nearest`: the node two
    /// thirds of its requests, and at least `PLACE_MIN`, came in through;
    /// `spread`: its hash home; `pin`: a node in its regions, once one is
    /// up), then `policy::home` has the last word. A home that isn't this
    /// node, two windows running, is offered the object, which moves on its
    /// yes (`take`, then `Event::Move`). Not one that's ticking or holds a
    /// database session: a game in play stays put, as eviction leaves
    /// those too. An offer not answered by the next window is a no.
    fn place(&mut self) {
        self.last_place = Instant::now();
        self.taken = 0;
        self.asks.clear();
        let (sh, app) = (self.sh, self.app.clone());
        let f = sh.fleet.as_ref().unwrap();
        let all: Vec<own::Node> = f.cfg.peers.keys().copied().chain([f.cfg.node]).collect::<BTreeSet<_>>().into_iter().collect();
        let now = self.core_now();
        let traffic = std::mem::take(&mut self.traffic);
        let mut picks = HashMap::new();
        let names: Vec<String> = self.owned.keys().cloned().collect();
        for name in names {
            let Some(p) = app.proc_of(&name) else { continue };
            let by = traffic.get(&name).cloned().unwrap_or_default();
            let (obj, core) = (own::obj_id(&name), self.core.as_ref().unwrap());
            // Where combd's own placement would have it.
            let builtin = if let Some(pin) = &p.pin {
                let ok = crate::fleet::pinned(&f.cfg.regions, &f.cfg.areas, &all, &pin.places);
                if ok.contains(&f.cfg.node) { None } else { core.home(now, obj, &ok) }
            } else if let Some(scope) = p.spread {
                core.home(now, obj, &crate::fleet::among(&f.cfg.regions, f.cfg.node, &all, scope))
            } else if p.nearest {
                let total: u32 = by.values().sum();
                by.iter().max_by_key(|&(_, &n)| n).filter(|&(_, &n)| total >= PLACE_MIN && n * 3 >= total * 2).map(|(&n, _)| n)
            } else {
                None
            };
            let Some(home) = crate::policy::home(&name, f.cfg.node, &by, builtin).filter(|&h| h != f.cfg.node) else { continue };
            let again = self.picks.get(&name) == Some(&home);
            picks.insert(name.clone(), home);
            let busy = self.anchored.contains(&name);
            if !again || busy {
                continue;
            }
            let id = f.next_id.fetch_add(1, Relaxed);
            f.wire.send(home, Frame::Forward { id, name: TAKE.into(), req: name.as_str().into() }, self.me);
            self.asks.insert(id, (name, home));
        }
        self.picks = picks;
    }

    /// Another node offers us an object (`place`). Yes while there's room
    /// to spare, so moves never fill a node: no memory pressure, not
    /// refusing connections, 30% of the machine's memory free, and at most
    /// `MOVES_IN` this window.
    fn take(&mut self, conn: usize, id: u64, name: String) -> std::io::Result<()> {
        let st = &self.sh.stats;
        let room = combd_mem::machine().is_none_or(|(total, available)| available * 10 >= total * 3);
        let yes = room && st.pressure.load(Relaxed) == 0 && st.tcp_refusing.load(Relaxed) == 0 && self.taken < MOVES_IN;
        self.taken += yes as u32;
        if yes {
            let mut e = self.sh.expecting.lock().unwrap();
            e.retain(|_, t| t.elapsed() < EXPECT);
            e.insert(name, Instant::now());
        }
        self.deliver(Origin::Wire(conn, id, None), if yes { Reply::new(200, "{}") } else { Reply::new(503, "{\"error\":\"full\"}") })
    }

    /// Due alarms from the index: fire each as an ordinary request, routed to
    /// its owner. A fire that keeps failing backs off (0.5 s, doubling, up to
    /// a minute). ponytail: it never gives up, where Cloudflare stops after 6.
    fn alarms_due(&mut self, due: Vec<(String, i64)>, next: Option<i64>) {
        let now = now_ms();
        let next_alarm = &self.sh.fleet.as_ref().unwrap().next_alarm;
        next_alarm.fetch_min(next.unwrap_or(i64::MAX), Relaxed);
        for (name, at) in due {
            // Its app was taken down: not worth claiming it for. Look again
            // later, as the app may be back.
            if self.app.object_proc(&name).is_none() {
                next_alarm.fetch_min(now + 60_000, Relaxed);
                continue;
            }
            let e = self.alarm_fire.entry(name.clone()).or_insert((at, 0, 0));
            if e.0 == at && now < e.2 {
                next_alarm.fetch_min(e.2, Relaxed); // fired recently; let it run, look again after
                continue;
            }
            let tries = if e.0 == at { e.1 + 1 } else { 0 };
            *e = (at, tries, now + (ALARM_BACKOFF_MS << tries.min(7)).min(60_000));
            next_alarm.fetch_min(e.2, Relaxed); // its retry
            self.sh.stats.alarms_fired.fetch_add(1, Relaxed);
            let req = CellReq::from(format!("do ALARM / {}", tries.min(ALARM_TRIES)));
            let o = owner(&name, self.sh.cfg.threads);
            if o == self.me {
                self.submit(Origin::Alarm { at, tries }, name, req);
            } else {
                let (tx, waker) = &self.sh.peers[o];
                let _ = tx.send(Msg::Run { origin: Origin::Alarm { at, tries }, obj: name, req });
                let _ = waker.wake();
            }
        }
        self.alarm_fire.retain(|_, e| now < e.2 + 600_000);
    }

    /// Send a request to the node that owns its object, over the wire.
    fn forward(&mut self, node: own::Node, fr: FReq) {
        let f = self.sh.fleet.as_ref().unwrap();
        let id = (f.next_id.fetch_add(1, Relaxed) & ((1 << HOP_SHIFT) - 1)) | (fr.hops as u64) << HOP_SHIFT;
        self.sh.stats.forwarded.fetch_add(1, Relaxed);
        let limit = self.forward_limit(node);
        self.wire_out.insert(id, (fr.origin, node, Instant::now(), limit, fr.name.clone()));
        f.wire.send(node, Frame::Forward { id, name: fr.name, req: fr.cell_req }, self.me);
    }

    /// A round trip to `node`, in TCP's way (RFC 6298).
    fn measured(&mut self, node: own::Node, d: Duration) {
        let r = d.as_secs_f64();
        let e = self.rtt.entry(node).or_insert((r, r / 2.0));
        e.1 = 0.75 * e.1 + 0.25 * (e.0 - r).abs();
        e.0 = 0.875 * e.0 + 0.125 * r;
        if let Some(p) = &self.sh.pg {
            p.rtt.lock().unwrap().insert(node, (e.0 * 1000.0) as u64);
        }
    }

    fn forward_limit(&self, node: own::Node) -> Duration {
        match self.rtt.get(&node) {
            Some(&(srtt, var)) => Duration::from_secs_f64(srtt + 4.0 * var).clamp(FORWARD_MIN, FORWARD_MAX),
            None => FORWARD_FIRST,
        }
    }
}

/// Where the wire hands what arrives: forwards to the loop that owns the
/// object, replies to the loop that's waiting.
struct LoopSink {
    loops: Vec<(Sender<Msg>, Arc<LoopWaker>)>,
    threads: usize,
    peer_store: Sender<(own::PeerCall, PeerBack)>,
    catalog: Option<Arc<crate::catnode::CatNode>>,
    /// When each node was last heard from, and from which process.
    heard: Arc<Mutex<HashMap<own::Node, (u64, Instant)>>>,
    /// This node's wire, once it's up (to answer "who has node N?").
    wire: Arc<std::sync::OnceLock<Wire>>,
    /// This node's pools, once they're up.
    pools: Arc<std::sync::OnceLock<Arc<crate::pg::Pools>>>,
}

impl wire::Sink for LoopSink {
    fn forward(&self, conn: usize, id: u64, name: String, req: CellReq, from: Option<own::Node>) {
        // A node starting up asks when we last heard its id (`node_id_free`).
        if name == "_combd/node" {
            let n: own::Node = req.after("").unwrap_or("").trim().parse().unwrap_or(u32::MAX);
            let body = match self.heard.lock().unwrap().get(&n) {
                Some((boot, at)) => serde_json::json!({ "boot": boot, "ms": at.elapsed().as_millis() as u64 }).to_string(),
                None => "{}".into(),
            };
            if let Some(w) = self.wire.get() {
                w.reply(conn, Frame::Reply { id, reply: Reply::new(200, body) });
            }
            return;
        }
        let (tx, waker) = &self.loops[owner(&name, self.threads)];
        let _ = tx.send(Msg::WireIn { conn, id, name, req, from });
        let _ = waker.wake();
    }
    fn reply(&self, back: usize, id: u64, reply: Reply) {
        let (tx, waker) = &self.loops[back];
        let _ = tx.send(Msg::WireReply { id, reply });
        let _ = waker.wake();
    }
    fn peer(&self, conn: usize, id: u64, call: own::PeerCall) {
        let _ = self.peer_store.send((call, PeerBack::Wire(conn, id)));
    }
    fn peer_reply(&self, back: usize, id: u64, res: Option<own::PeerRes>) {
        let (tx, waker) = &self.loops[back];
        let _ = tx.send(Msg::PeerReply { id, res });
        let _ = waker.wake();
    }
    fn ws_push(&self, name: String, sock: u64, op: u8, payload: Vec<u8>) {
        let (tx, waker) = &self.loops[owner(&name, self.threads)];
        let _ = tx.send(Msg::WsPush { name, sock, op, payload });
        let _ = waker.wake();
    }
    fn ws_lost(&self, name: String, sock: u64) {
        let (tx, waker) = &self.loops[owner(&name, self.threads)];
        let _ = tx.send(Msg::WsLost { name, sock });
        let _ = waker.wake();
    }
    fn catalog(&self, seq: u64, entry: Vec<u8>) {
        if let Some(c) = &self.catalog {
            c.push(seq, &entry);
        }
    }
    fn pool(&self, body: Vec<u8>) {
        if let Some(p) = self.pools.get() {
            p.deliver(&body);
        }
    }
    fn heartbeat(&self, node: own::Node, boot: u64) {
        self.heard.lock().unwrap().insert(node, (boot, Instant::now()));
        for (tx, waker) in &self.loops {
            let _ = tx.send(Msg::Heard { node });
            let _ = waker.wake();
        }
    }
}

pub(crate) fn json_err(m: &str) -> Vec<u8> {
    serde_json::json!({ "error": m }).to_string().into_bytes()
}

/// The socket a handshake's answer accepts, if it's a 101.
pub(crate) fn ws_accepted(answer: &[u8], ws_open: Option<u64>) -> Option<u64> {
    ws_open.filter(|_| crate::msg::status_of(answer) == 101)
}

/// Close once what's buffered is out, and read no more requests.
/// The end of an answer's headers: which part it is, and how long.
fn sized(out: &mut Vec<u8>, s: &edge::Shape) {
    if let Some(r) = &s.content_range {
        let _ = write!(out, "content-range: {r}\r\n");
    }
    if let Some(n) = s.length {
        let _ = write!(out, "content-length: {n}\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

fn hang_up(c: &mut Conn) {
    c.close_after = true;
    c.deaf = true;
    c.rbuf.clear();
}

/// Take one whole request off the front of the read buffer.
fn parse(c: &mut Conn, router: &Router, lim: &Limits) -> Result<Option<Req>, u16> {
    let from = (c.peer, c.tls.is_some());
    parse_from(&mut c.rbuf, &mut c.close_after, &mut c.asked, from, router, lim)
}

#[cfg(test)]
fn parse_buf(rbuf: &mut Vec<u8>, close_after: &mut bool, router: &Router, lim: &Limits) -> Result<Option<Req>, u16> {
    parse_from(rbuf, close_after, &mut edge::Asked::default(), (None, false), router, lim)
}

const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// `parse` on just the bytes read so far (and the connection's close flag),
/// so it can be tested and fuzzed without a socket. `from`: who's at the
/// other end, and whether over TLS. `asked` is for the answer.
fn parse_from(rbuf: &mut Vec<u8>, close_after: &mut bool, asked: &mut edge::Asked, from: (Option<std::net::IpAddr>, bool), router: &Router, lim: &Limits) -> Result<Option<Req>, u16> {
    let mut headers = vec![httparse::EMPTY_HEADER; lim.max_headers];
    let mut req = httparse::Request::new(&mut headers);
    let hlen = match req.parse(rbuf) {
        Ok(httparse::Status::Complete(n)) if n > lim.max_header_bytes => return Err(431),
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) if rbuf.len() > lim.max_header_bytes => return Err(431),
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(httparse::Error::TooManyHeaders) => return Err(431),
        Err(_) => return Err(400),
    };
    let mut clen: Option<usize> = None;
    let (mut close, mut chunked, mut expect) = (false, false, false);
    let (mut upgrade, mut ws_key, mut ws_ok) = (false, None, false);
    let (mut host, mut accept) = ("", "");
    *asked = edge::Asked { get: req.method == Some("GET"), head: req.method == Some("HEAD"), ..edge::Asked::default() };
    let text = |v: &[u8]| std::str::from_utf8(v).ok().map(String::from);
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("host") {
            host = std::str::from_utf8(h.value).map_err(|_| 400u16)?;
        } else if h.name.eq_ignore_ascii_case("if-none-match") {
            // (It may come in several.)
            asked.none_match = match (asked.none_match.take(), text(h.value)) {
                (Some(a), Some(b)) => Some(format!("{a}, {b}")),
                (a, b) => a.or(b),
            };
        } else if h.name.eq_ignore_ascii_case("range") {
            asked.range = text(h.value);
        } else if h.name.eq_ignore_ascii_case("if-range") {
            asked.if_range = text(h.value);
        } else if h.name.eq_ignore_ascii_case("accept-encoding") {
            accept = std::str::from_utf8(h.value).unwrap_or("");
        }
        if h.name.eq_ignore_ascii_case("upgrade") && h.value.eq_ignore_ascii_case(b"websocket") {
            upgrade = true;
        } else if h.name.eq_ignore_ascii_case("sec-websocket-key") {
            ws_key = std::str::from_utf8(h.value).ok().map(|k| k.trim().to_string()).filter(|k| k.len() == 24);
        } else if h.name.eq_ignore_ascii_case("sec-websocket-version") {
            ws_ok = h.value == b"13";
        }
        // Bodies come only with a length. A Transfer-Encoding (chunked) is
        // refused: read as no body, its chunks would be taken for the next
        // request on the connection (smuggling, RFC 9112 section 6.1).
        // Only a stream's route takes one (below): `chunked`, once, alone.
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !h.value.eq_ignore_ascii_case(b"chunked") {
                return Err(400);
            }
            chunked = true;
        }
        if h.name.eq_ignore_ascii_case("expect") {
            expect = h.value.eq_ignore_ascii_case(b"100-continue");
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            // A bad length, or two that disagree, is refused (RFC 9112): read
            // as 0, the body would be taken for the next request. Digits only:
            // Rust's parse would take "+5".
            let v = std::str::from_utf8(h.value).map(str::trim).map_err(|_| 400u16)?;
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            let v: usize = v.parse().map_err(|_| 400u16)?;
            if clen.is_some_and(|c| c != v) {
                return Err(400);
            }
            clen = Some(v);
        } else if h.name.eq_ignore_ascii_case("connection") && h.value.eq_ignore_ascii_case(b"close") {
            close = true;
        }
    }
    let old = req.version == Some(0);
    let (hit, way) = {
        let path = req.path.unwrap_or("/");
        let bare = path.split('?').next().unwrap_or("");
        if router.legacy {
            (None, Way { headers: router.headers, ..Way::default() })
        } else if ["/_combd/nodes", "/_combd/ping", "/_combd/stats"].contains(&path) {
            (None, Way::default())
        } else {
            router.route(host, bare).map_or((None, Way::default()), |(h, w)| (Some(h), w))
        }
    };
    let to = match hit {
        Some(Hit::Stream(p, max)) if !upgrade && !req.path.unwrap_or("/").starts_with("/_combd/") => Some((p, max.min(way.body_max as u64))),
        _ => None,
    };
    let head = if way.headers { edge::headers(req.headers, from.0, from.1) } else { String::new() };
    if chunked && (to.is_none() || clen.is_some() || old) {
        return Err(400);
    }
    if let Some((proc, max)) = to {
        let (method, path) = (req.method.unwrap_or("GET"), req.path.unwrap_or("/"));
        if !METHODS.contains(&method) {
            return Err(400);
        }
        let len = clen.unwrap_or(0) as u64;
        if len > max {
            return Err(413);
        }
        let body = if chunked { BodyIn::Chunked(Default::default()) } else { BodyIn::Left(len) };
        let r = StreamReq { proc, req: CellReq::with_head(format!("api {method} {path}"), &head, b""), body, max, old, head: method == "HEAD", close: close || old, expect };
        rbuf.drain(..hlen);
        return Ok(Some(Req::Stream(Box::new(r))));
    }
    // Checked: a huge length used to wrap `hlen + clen` past usize::MAX, and
    // slicing the body then panicked the event loop (any client could).
    let clen = clen.unwrap_or(0);
    if clen > lim.max_body.min(way.body_max) {
        return Err(413);
    }
    if rbuf.len() < hlen + clen {
        // The body hasn't all arrived yet. Don't act on `connection: close`
        // until it has, or the idle connection gets closed under the request.
        return Ok(None);
    }
    *close_after |= close;
    let body = &rbuf[hlen..hlen + clen];
    let (method, path) = (req.method.unwrap_or("GET"), req.path.unwrap_or("/"));
    // Only standard methods: `ALARM` is how the host runs an object's alarm,
    // and a client must never be able to fire one.
    if !METHODS.contains(&method) {
        return Err(400);
    }
    let line = |kind: &str, path: &str| CellReq::with_head(format!("{kind} {method} {path}"), &head, body);
    // A manifest's routes: by host, then path (the query string isn't part of it).
    if path == "/_combd/nodes" || path == "/_combd/ping" {
        let r = if path == "/_combd/ping" { Req::Ping } else { Req::Nodes };
        rbuf.drain(..hlen + clen);
        return Ok(Some(r));
    }
    if !router.legacy && path != "/_combd/stats" {
        let query = path.split_once('?').map(|(_, q)| q);
        let r = match hit {
            Some(Hit::Object(name, sub)) => {
                // Routed on the path alone; the object gets its query too, as
                // a worker does (and as `/do/<name>/...` always has).
                let sub = match query {
                    Some(q) => format!("{sub}?{q}"),
                    None => sub,
                };
                if name.len() > MAX_NAME {
                    return Err(400);
                }
                match (upgrade, ws_key) {
                    (true, Some(key)) if method == "GET" && ws_ok && clen == 0 && !sub.contains(char::is_whitespace) => {
                        rbuf.drain(..hlen);
                        return Ok(Some(Req::Upgrade(name, sub, key, head)));
                    }
                    (true, _) => return Err(400),
                    _ => Req::Object(name, line("do", &sub)),
                }
            }
            Some(Hit::Cell(p)) if upgrade => match ws_key {
                Some(key) if method == "GET" && ws_ok && clen == 0 && !path.contains(char::is_whitespace) => {
                    let path = path.to_string();
                    rbuf.drain(..hlen);
                    return Ok(Some(Req::Session(p, path, key, head)));
                }
                _ => return Err(400),
            },
            Some(Hit::Cell(p)) => Req::Cell(p, line("api", path)),
            // Taken above, but for a WebSocket handshake.
            Some(Hit::Stream(..)) => return Err(400),
            None => match router.statics(host) {
                Some(st) if method == "GET" || method == "HEAD" => Req::Static(st.clone(), path.split('?').next().unwrap_or("").to_string(), accept.to_string()),
                _ => Req::NotFound,
            },
        };
        rbuf.drain(..hlen + clen);
        return Ok(Some(r));
    }
    // The object and the path inside it, for `/do/<name>/...` and `/do/id/<uuid>/...`.
    let object = |path: &str| -> Result<Option<(String, String)>, u16> {
        if let Some(rest) = path.strip_prefix("/do/id/") {
            // `/do/id/<uuid>/<rest>`: an object made by `/do/new`. Its name gets an
            // `id:` prefix, so it can never meet an object named the same way.
            let (id, sub) = rest.split_once('/').map_or((rest, "/".to_string()), |(n, s)| (n, format!("/{s}")));
            return Ok(Some((format!("id:{}", parse_uuid(id).ok_or(400u16)?), sub)));
        }
        if let Some(rest) = path.strip_prefix("/do/") {
            // `/do/<name>/<rest>`: a Durable Object request.
            let (name, sub) = rest.split_once('/').map_or((rest, "/".to_string()), |(n, s)| (n, format!("/{s}")));
            if name.is_empty() || name.len() > MAX_NAME {
                return Err(400);
            }
            return Ok(Some((name.to_string(), sub)));
        }
        Ok(None)
    };
    if upgrade {
        // A WebSocket handshake: only for objects, only version 13, no body.
        let (Some((name, sub)), Some(key)) = (object(path)?, ws_key) else { return Err(400) };
        if method != "GET" || !ws_ok || clen != 0 || sub.contains(char::is_whitespace) {
            return Err(400);
        }
        rbuf.drain(..hlen);
        return Ok(Some(Req::Upgrade(name, sub, key, head)));
    }
    let r = if path == "/_combd/stats" {
        Req::Stats
    } else if path == "/do/new" {
        Req::NewId
    } else if let Some((name, sub)) = object(path)? {
        Req::Object(name, line("do", &sub))
    } else {
        Req::Cell(0, line("api", path))
    };
    rbuf.drain(..hlen + clen);
    Ok(Some(r))
}

/// Read until the socket would block. Returns true if the peer closed.
fn read_all(c: &mut Conn, lim: &Limits, stats: &Stats) -> bool {
    let limit = if c.ws.is_some() { 4 * lim.max_ws_message } else { lim.max_header_bytes + lim.max_body };
    let was_empty = c.rbuf.is_empty();
    let end = match c.tls.as_mut() {
        Some(tls) => tls.read(&mut c.s, &mut c.rbuf, limit),
        None => read_plain(&mut c.s, &mut c.rbuf, limit),
    };
    if let Some(pq) = c.tls.as_mut().and_then(|t| t.shook()) {
        stats.tls_handshakes.fetch_add(1, Relaxed);
        stats.tls_pq.fetch_add(pq as u64, Relaxed);
    }
    c.peer_done |= end == Some(true);
    c.unread = end == Some(false);
    let gone = end.is_some();
    // A request starts with its first byte: its read timeout runs from here.
    if was_empty && !c.rbuf.is_empty() && c.ws.is_none() && c.reading.is_none() {
        c.reading = Some(Instant::now());
    }
    // A socket past its read limit is told why (1009), not just dropped.
    if c.rbuf.len() > limit && c.ws.as_ref().is_some_and(|w| w.open && !w.gone) {
        c.wbuf.extend_from_slice(&crate::ws::close(crate::ws::TOO_BIG));
    }
    gone
}

/// `None`: keep going. `Some(true)`: the peer is done (it closed, or the
/// connection broke). `Some(false)`: past `limit`, while it may still send.
fn read_plain(s: &mut TcpStream, rbuf: &mut Vec<u8>, limit: usize) -> Option<bool> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return Some(true),
            Ok(n) => {
                rbuf.extend_from_slice(&buf[..n]);
                if rbuf.len() > limit {
                    return Some(false);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Some(true),
        }
    }
}

/// A lingering connection's reads: dropped. `true`: the peer is done.
fn drop_reads(s: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return true,
        }
    }
}

/// How long a closing connection reads and drops what its peer still sends.
const LINGER: Duration = Duration::from_secs(2);

/// Write until done or the socket would block. Returns true on a write error.
fn flush(c: &mut Conn) -> bool {
    if let Some(tls) = c.tls.as_mut() {
        // As much as TLS takes now: it holds a limited backlog, so a slow
        // reader's stays in wbuf, where the WebSocket limits see it.
        let gone = tls.write(&mut c.s, &mut c.rbuf, &c.wbuf, &mut c.wpos);
        if c.wpos == c.wbuf.len() {
            c.wbuf.clear();
            c.wpos = 0;
            if c.wbuf.capacity() > IDLE_BUF {
                c.wbuf = Vec::new();
            }
        }
        return gone;
    }
    while c.wpos < c.wbuf.len() {
        match c.s.write(&c.wbuf[c.wpos..]) {
            Ok(0) => return true,
            Ok(n) => c.wpos += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return true,
        }
    }
    c.wbuf.clear();
    c.wpos = 0;
    // An idle connection keeps only small buffers: one big message once
    // (a snapshot) shouldn't cost every socket that much for good.
    if c.wbuf.capacity() > IDLE_BUF {
        c.wbuf = Vec::new();
    }
    false
}

/// The most a connection's empty buffers keep between messages.
const IDLE_BUF: usize = 1024;

/// Bytes still to go out: ours, or TLS's (the handshake writes before any answer).
fn pending(c: &Conn) -> bool {
    c.wpos < c.wbuf.len() || c.tls.as_ref().is_some_and(|t| t.wants_write())
}


const ANY: [u8; 4] = [0, 0, 0, 0];
/// Bound beside `ANY`, it gets this machine's own connections (the kernel
/// picks the more specific address), so it can stay while `ANY` closes.
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

/// A listening socket others may share (`SO_REUSEPORT`): a new combd
/// starts on the port before the old one stops, and no connection is
/// refused in between.
fn listen(ip: [u8; 4], port: u16) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?;
    s.bind(&std::net::SocketAddr::from((ip, port)).into())?;
    s.listen(4096)?;
    s.set_nonblocking(true)?;
    Ok(s.into())
}

/// The certificate chain and key, as a TLS server for HTTP/1.1, and when
/// the certificate's file last changed.
fn load_tls(cert: &std::path::Path, key: &std::path::Path, pq: bool) -> Result<(Arc<rustls::ServerConfig>, std::time::SystemTime), String> {
    use rustls::pki_types::pem::PemObject;
    let chain: Vec<rustls::pki_types::CertificateDer> = rustls::pki_types::CertificateDer::pem_file_iter(cert).and_then(|i| i.collect()).map_err(|e| format!("{}: {e}", cert.display()))?;
    let k = rustls::pki_types::PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let mut c = crate::tls::server(pq)
        .with_no_client_auth()
        .with_single_cert(chain, k)
        .map_err(|e| format!("{}: {e}", cert.display()))?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    let changed = std::fs::metadata(cert).and_then(|m| m.modified()).map_err(|e| e.to_string())?;
    Ok((Arc::new(c), changed))
}

/// A 301 to the same host and path over HTTPS, once a request has come in
/// whole (`None`: not yet). Only a plain host name goes in the answer.
fn redirect_to_https(rbuf: &[u8]) -> Option<Vec<u8>> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    let good = |h: &str| !h.is_empty() && h.len() <= 253 && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    match req.parse(rbuf) {
        Ok(httparse::Status::Partial) if rbuf.len() < 8192 => None,
        Ok(httparse::Status::Complete(_)) => {
            let host = req.headers.iter().find(|h| h.name.eq_ignore_ascii_case("host")).and_then(|h| std::str::from_utf8(h.value).ok()).map(|h| h.split(':').next().unwrap_or("").to_ascii_lowercase());
            let path = req.path.filter(|p| p.starts_with('/')).unwrap_or("/");
            Some(match host.filter(|h| good(h)) {
                Some(h) => format!("HTTP/1.1 301 Moved Permanently\r\nlocation: https://{h}{path}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").into_bytes(),
                None => b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
            })
        }
        _ => Some(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loop waker writes once until the loop reads its inbox, and again
    /// after.
    #[test]
    fn a_loop_waker_wakes_once_until_read() {
        let mut poll = Poll::new().unwrap();
        let w = LoopWaker { waker: Waker::new(poll.registry(), WAKER).unwrap(), pending: AtomicBool::new(false) };
        let mut ev = Events::with_capacity(4);
        let mut events = |poll: &mut Poll, ms| {
            poll.poll(&mut ev, Some(Duration::from_millis(ms))).unwrap();
            ev.iter().count()
        };
        w.wake().unwrap();
        w.wake().unwrap();
        assert_eq!(events(&mut poll, 200), 1);
        w.wake().unwrap();
        assert_eq!(events(&mut poll, 50), 0, "woken again before the inbox was read");
        w.pending.swap(false, std::sync::atomic::Ordering::AcqRel);
        w.wake().unwrap();
        assert_eq!(events(&mut poll, 200), 1, "not woken after the inbox was read");
    }

    /// Feed `buf` to the parser as the event loop does: requests until it
    /// needs more bytes or refuses. Err(()) if it panicked.
    fn drain(buf: &[u8]) -> Result<usize, ()> {
        let mut rbuf = buf.to_vec();
        let mut close = false;
        // Both ways: the old fixed routes, and a manifest's.
        let routed = Router::from(&[("shop.test/api/*", "api", false), ("/room/:id/*", "room", true), ("/a/:x/b", "x", false), ("/", "root", false)]);
        let mut rbuf2 = rbuf.clone();
        let mut close2 = false;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut n = 0;
            while let Ok(Some(_)) = parse_buf(&mut rbuf, &mut close, &Router::legacy(), &Limits::default()) {
                n += 1;
            }
            while let Ok(Some(_)) = parse_buf(&mut rbuf2, &mut close2, &routed, &Limits::default()) {
                n += 1;
            }
            n
        }))
        .map_err(|_| ())
    }

    /// Any client could send this: `hlen + clen` wrapped past usize::MAX,
    /// and slicing the body panicked the event loop.
    /// What a front door must refuse, or it reads one request's body as the
    /// next request (RFC 9112).
    #[test]
    fn requests_that_could_smuggle_another_are_refused() {
        for bad in [
            "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n5\r\nGET /\r\n0\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding : chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ncontent-length: 6\r\n\r\nhello!",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: +5\r\n\r\nhello",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 0x5\r\n\r\nhello",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5 5\r\n\r\nhello",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length:\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\n folded: header\r\n\r\n",
        ] {
            let mut rbuf = bad.as_bytes().to_vec();
            assert!(parse_buf(&mut rbuf, &mut false, &Router::legacy(), &Limits::default()).is_err(), "took {bad:?}");
        }
        // The same length twice is the same length (RFC 9110 allows it).
        let mut rbuf = b"POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\ncontent-length: 5\r\n\r\nhello".to_vec();
        assert!(parse_buf(&mut rbuf, &mut false, &Router::legacy(), &Limits::default()).is_ok_and(|r| r.is_some()));
    }

    /// Each limit, with the status a client is told.
    #[test]
    fn limits_refuse_with_the_right_status() {
        let lim = Limits { max_body: 10, max_header_bytes: 100, max_headers: 4, ..Limits::default() };
        let p = |r: &str| parse_buf(&mut r.as_bytes().to_vec(), &mut false, &Router::legacy(), &lim).map(|x| x.is_some());
        assert_eq!(p("POST /do/a/x HTTP/1.1\r\nhost: a\r\ncontent-length: 11\r\n\r\n"), Err(413), "a body over max_body");
        assert_eq!(p("POST /do/a/x HTTP/1.1\r\nhost: a\r\ncontent-length: 10\r\n\r\n0123456789"), Ok(true), "one at it");
        assert_eq!(p("GET / HTTP/1.1\r\na: 1\r\nb: 2\r\nc: 3\r\nd: 4\r\ne: 5\r\n\r\n"), Err(431), "too many headers");
        assert_eq!(p(&format!("GET /{} HTTP/1.1\r\n\r\n", "x".repeat(200))), Err(431), "a head over max_header_bytes");
        assert_eq!(p(&format!("GET /{}", "x".repeat(200))), Err(431), "one still arriving, over already");
        assert_eq!(p("GET / HTTP/1.1\r\nhost: a"), Ok(false), "one still arriving, under");
    }

    /// The redirect port: the same host and path, over HTTPS; a host that
    /// isn't a plain name gets 400, not a header of its own.
    #[test]
    fn plain_http_is_sent_to_https() {
        let r = |req: &str| redirect_to_https(req.as_bytes()).map(|b| String::from_utf8(b).unwrap());
        assert_eq!(r("GET /x?y=1 HTTP/1.1\r\nHost: Million.combd.dev:80\r\n\r\n").unwrap().lines().take(2).collect::<Vec<_>>(), ["HTTP/1.1 301 Moved Permanently", "location: https://million.combd.dev/x?y=1"]);
        assert!(r("GET / HTTP/1.1\r\nHost: a.b\r\n").is_none(), "not all here yet");
        for bad in ["GET / HTTP/1.1\r\nHost: evil.com\rlocation: x\r\n\r\n", "GET / HTTP/1.1\r\nHost: a b\r\n\r\n", "GET / HTTP/1.1\r\n\r\n"] {
            assert!(r(bad).is_some_and(|a| a.starts_with("HTTP/1.1 400")), "{bad:?}");
        }
    }

    #[test]
    fn pressure_rises_at_80_and_90_and_falls_under_85() {
        let p = |used, was| pressure(used, 100, was);
        assert_eq!([p(50, 0), p(80, 0), p(89, 1), p(90, 1), p(87, 2), p(84, 2), p(79, 2)], [0, 1, 1, 2, 2, 1, 0]);
    }

    /// The machine's lines, from the 1 GB droplet's numbers (MB): 20,000
    /// active held with 255 free; 30,000 swapped from ~80.
    #[test]
    fn the_machine_presses_before_it_swaps() {
        let m = |avail, was| machine_pressure(961, avail, was);
        assert_eq!([m(600, 0), m(255, 0), m(200, 0), m(130, 1), m(160, 2), m(200, 2)], [0, 0, 1, 2, 2, 1]);
    }

    #[test]
    fn a_huge_content_length_is_refused() {
        for v in ["18446744073709551615", "18446744073709551000", "99999999999999999999999", "-1"] {
            let req = format!("POST /do/x/incr HTTP/1.1\r\ncontent-length: {v}\r\n\r\nhi");
            assert!(drain(req.as_bytes()).is_ok(), "content-length {v}");
        }
    }

    /// A manifest's routes: specific beats general, and ids are path segments.
    #[test]
    fn routes_pick_the_most_specific() {
        let r = Router::from(&[("/*", "any", false), ("/room/:id/*", "room", true), ("shop.test/*", "shop", false), ("/room/new", "new", false)]);
        let hit = |host: &str, path: &str| match r.route(host, path) {
            Some((Hit::Cell(p) | Hit::Stream(p, _), _)) => format!("cell {p}"),
            Some((Hit::Object(n, sub), _)) => format!("{n} {sub}"),
            None => "none".into(),
        };
        assert_eq!(hit("x", "/room/r1/count"), "room/r1 /count");
        assert_eq!(hit("x", "/room/r1"), "room/r1 /");
        assert_eq!(hit("x", "/room/new"), "cell 3", "a literal beats a capture");
        assert_eq!(hit("shop.test", "/room/r1"), "cell 2", "a host beats any host");
        assert_eq!(hit("x", "/room//x"), "cell 0", "an empty id isn't one");
        assert_eq!(hit("x", "/"), "cell 0");
        // An object reached by a route gets the query, as a worker does.
        let line = |req: &str| {
            let mut rbuf = req.as_bytes().to_vec();
            match parse_buf(&mut rbuf, &mut false, &r, &Limits::default()) {
                Ok(Some(Req::Object(n, l))) => format!("{n}: {}", String::from_utf8_lossy(&l.0)),
                Ok(Some(Req::Cell(p, l))) => format!("cell {p}: {}", String::from_utf8_lossy(&l.0)),
                _ => "other".into(),
            }
        };
        assert_eq!(line("GET /room/r1/count?since=5&x=y HTTP/1.1\r\nhost: x\r\n\r\n"), "room/r1: do GET /count?since=5&x=y");
        assert_eq!(line("GET /room/r1?q HTTP/1.1\r\nhost: x\r\n\r\n"), "room/r1: do GET /?q");
        assert_eq!(line("GET /x?q=1 HTTP/1.1\r\nhost: x\r\n\r\n"), "cell 0: api GET /x?q=1");
    }

    /// Valid requests, damaged at random: the parser must never panic.
    #[test]
    fn mangled_requests_never_panic_the_parser() {
        let base: &[&[u8]] = &[
            b"GET /api/users/42 HTTP/1.1\r\nhost: x\r\n\r\n",
            b"POST /do/room/msg HTTP/1.1\r\ncontent-length: 5\r\n\r\nhello",
            b"GET /do/id/0190b5a2-7c3e-7000-8000-000000000000/count HTTP/1.1\r\n\r\n",
            b"POST /do/new HTTP/1.1\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
            b"GET /_combd/stats HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n",
            b"GET /api/x?y=1 HTTP/1.1\r\nhost: SHOP.test:443\r\n\r\n",
            b"GET /room/r1/ws HTTP/1.1\r\nhost: x\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            b"POST /room//x HTTP/1.1\r\nhost: x\r\ncontent-length: 2\r\n\r\nhi",
            b"GET /a/q/b HTTP/1.1\r\nhost: x\r\n\r\n",
        ];
        let lens: &[&[u8]] = &[b"18446744073709551615", b"0", b"1", b"4294967296", b"-5", b" 3 ", b"3,3", b"999999999999"];
        let mut rng = crate::sim::Rng::new(1);
        for i in 0..200_000u64 {
            let mut b = base[rng.below(base.len() as u64) as usize].to_vec();
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(b.len() as u64 + 1) as usize;
                match rng.below(7) {
                    0 if !b.is_empty() => {
                        let k = at.min(b.len() - 1);
                        b[k] ^= 1 << rng.below(8);
                    }
                    1 => b.insert(at, rng.next() as u8),
                    2 => b.truncate(at),
                    3 => b.splice(at..at, b"\r\n".iter().copied()).for_each(drop),
                    4 => {
                        let mut h = b"content-length: ".to_vec();
                        h.extend_from_slice(lens[rng.below(lens.len() as u64) as usize]);
                        h.extend_from_slice(b"\r\n");
                        let p = b.windows(2).position(|w| w == b"\r\n").map_or(0, |p| p + 2);
                        b.splice(p..p, h).for_each(drop);
                    }
                    5 => b.extend((0..rng.below(64)).map(|_| rng.next() as u8)),
                    _ => b.extend_from_slice(&b.clone()),
                }
            }
            assert!(drain(&b).is_ok(), "case {i}: {:?}", String::from_utf8_lossy(&b));
        }
    }
}
