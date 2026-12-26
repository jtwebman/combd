//! What a node's cell loops share beside the loops themselves: the fsync
//! pool, which makes objects' commits durable (the local output gate), the
//! local alarm index, and the cells' counters. Both stay with the cells' SQLite files, so when
//! the cells move to a child process (plan.md, the second wall), this is
//! the child's. Settings stay in `http::Config` until then: the child will
//! get its own over the socket.

use crate::stream;
use crate::app::{App, ForCells, Sleep};
use crate::cpu::{self, Cpu};
use crate::jobs::{self, Note, Settled};
use crate::engine::{CellVm, Engine, Outcome};
use crate::host::{fetch_id, now_ms, AsyncOp, EvAction, FetchOp, HostState, WsOut};
use crate::msg::{frame, unframe, CellReq, Reply};
use crate::http::{json_err, owner, session_sock, ws_accepted, Origin, ALARM_BACKOFF_MS, ALARM_TRIES, MAX_EV_TICKETS, ROUND, SLICE_TIME, SQUEEZED_IDLE, TICK};
use crate::line::{FETCH, Asked, Back, CallTo, DbAsk, Down, End, Up};
use mio::{Events, Interest, Poll, Token};
use std::sync::mpsc::Receiver;
use crate::own::{self, Act};
use crate::store::{self, AlarmIndex, Db};
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The cells' loop's tokens: the line, and the waker fsyncs ring.
const LINE: Token = Token(0);
pub const WAKE: Token = Token(1);
/// A round's slices between sending what they answered (`round_some`).
const LINE_BATCH: usize = 32;

/// Threads that run fsyncs, so the event loops never wait on the disk.
const SYNC_THREADS: usize = 16;

/// The cells' counts, as numbers, for the node's stats page (`Up::Stats`):
/// each as `Stats` names it, and in this order on the line.
macro_rules! counts {
    ($($f:ident),* $(,)?) => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct Counts {
            $(pub $f: u64,)*
            /// Per process: the time its cells ran (us) and their slices.
            pub procs: Vec<(String, u64, u64, crate::engine::Kind)>,
        }

        impl Stats {
            pub fn counts(&self) -> Counts {
                let procs = self.procs.lock().unwrap().iter().map(|(k, &(us, slices, e))| (k.clone(), us, slices, e)).collect();
                Counts { $($f: self.$f.load(Relaxed),)* procs }
            }
        }

        impl Counts {
            pub fn numbers(&self) -> Vec<u64> {
                vec![$(self.$f),*]
            }

            /// `None` unless there's one number for each count.
            pub fn from_numbers(n: &[u64], procs: Vec<(String, u64, u64, crate::engine::Kind)>) -> Option<Counts> {
                let mut n = n.iter().copied();
                let c = Counts { $($f: n.next()?,)* procs };
                n.next().is_none().then_some(c)
            }
        }
    };
}

counts!(objects_live, objects_opened, evictions, alarms_fired, alarms_failed, commits, fsyncs, checkpoints, fsyncs_slow, fsync_max_us, sessions_live, sessions_hibernated, sessions_woken, sessions_ready, sessions_waited, mailbox_refused, batched, ev_instances, ev_requests, cpu_waiting, cpu_running, cpu_jobs);

/// Make an object's commits up to `gen` durable, then tell loop `back`.
pub struct SyncJob {
    pub file: Arc<std::fs::File>,
    pub db_path: PathBuf,
    /// Checkpoint after the fsync. The object is paused (no request runs on
    /// it), so the checkpoint copies the whole WAL and the WAL can restart.
    pub ckpt: bool,
    pub obj: String,
    pub gen: u64,
    pub back: usize,
    /// A new object's folders: fsynced too, or a power cut could lose its file.
    pub dirs: Vec<PathBuf>,
}

/// What the fsync pool tells a loop.
#[derive(Debug, PartialEq)]
pub enum Done {
    /// The object's commits up to `gen` are on disk (or, `!ok`, failed to be).
    Synced { obj: String, gen: u64, ok: bool },
    /// Its checkpoint finished; it can run requests again.
    Checkpointed { obj: String },
}

pub struct Cells {
    pub sync: Mutex<Sender<SyncJob>>,
    pub index: Mutex<AlarmIndex>,
    pub stats: Arc<Stats>,
}

/// The cells' counters for `/_combd/stats` (the node keeps the rest).
#[derive(Default)]
pub struct Stats {
    pub objects_live: AtomicU64,
    pub objects_opened: AtomicU64,
    pub evictions: AtomicU64,
    pub alarms_fired: AtomicU64,
    pub alarms_failed: AtomicU64,
    /// Commits that wrote something, and the fsyncs that made them durable.
    pub commits: AtomicU64,
    pub fsyncs: AtomicU64,
    pub checkpoints: AtomicU64,
    /// fsync times: slow ones (10 ms or more), and the slowest, in us.
    pub fsyncs_slow: AtomicU64,
    pub fsync_max_us: AtomicU64,
    /// Socket processes' sessions, how many of them are hibernating, and
    /// how many times one has woken.
    pub sessions_live: AtomicU64,
    pub sessions_hibernated: AtomicU64,
    pub sessions_woken: AtomicU64,
    /// Sleeping sessions with work, waiting for a cell under `max_awake`;
    /// and how many times one has had to.
    pub sessions_ready: AtomicU64,
    pub sessions_waited: AtomicU64,
    /// Requests refused because their object's or session's mailbox was full.
    pub mailbox_refused: AtomicU64,
    /// Requests that ran in a batch (`handle_batch`).
    pub batched: AtomicU64,
    /// Event cells: instances started, and requests they took.
    pub ev_instances: AtomicU64,
    pub ev_requests: AtomicU64,
    /// CPU workers' jobs: waiting for a thread, running, and done.
    pub cpu_waiting: AtomicU64,
    pub cpu_running: AtomicU64,
    pub cpu_jobs: AtomicU64,
    /// Per process (`org/app/proc`): the time its cells ran, in us, host
    /// calls included, and the slices they ran in. Each loop adds its own
    /// every 250 ms.
    pub procs: Mutex<BTreeMap<String, (u64, u64, crate::engine::Kind)>>,
}

impl Cells {
    /// The alarm index in `data`, and the fsync pool: each fsync waits
    /// `delay` first, and its result goes to `tell` (and the loop it names).
    pub fn start(data: &Path, delay: Duration, tell: impl Fn(usize, Done) + Clone + Send + 'static) -> Cells {
        let index = Mutex::new(AlarmIndex::open(data).expect("open the alarm index"));
        let (sync_tx, sync_rx) = channel::<SyncJob>();
        let sync_rx = Arc::new(Mutex::new(sync_rx));
        let no_fsync = std::env::var_os("COMBD_EXPERIMENT_NO_FSYNC").is_some();
        let stats = Arc::new(Stats::default());
        for _ in 0..SYNC_THREADS {
            let (rx, tell, st) = (sync_rx.clone(), tell.clone(), stats.clone());
            std::thread::Builder::new().name("fsync".into()).spawn(move || loop {
                let Ok(job) = rx.lock().unwrap().recv() else { return };
                // EXPERIMENT ONLY, never ship: COMBD_EXPERIMENT_NO_FSYNC measures
                // what the fsync costs. It breaks the output gate's promise.
                std::thread::sleep(delay);
                let t = Instant::now();
                let ok = no_fsync || (job.file.sync_data().is_ok() && job.dirs.iter().all(|d| std::fs::File::open(d).and_then(|f| f.sync_all()).is_ok()));
                let us = t.elapsed().as_micros() as u64;
                st.fsync_max_us.fetch_max(us, Relaxed);
                if us >= 10_000 {
                    st.fsyncs_slow.fetch_add(1, Relaxed);
                }
                // Release the answers first; the checkpoint doesn't hold them up.
                tell(job.back, Done::Synced { obj: job.obj.clone(), gen: job.gen, ok });
                // Keep the WAL small, here instead of on the event loop.
                if job.ckpt {
                    if ok {
                        match store::checkpoint(&job.db_path) {
                            Ok(()) => {
                                st.checkpoints.fetch_add(1, Relaxed);
                            }
                            Err(e) => eprintln!("object {:?}: checkpoint: {e}", job.obj),
                        }
                    }
                    tell(job.back, Done::Checkpointed { obj: job.obj });
                }
            }).expect("fsync thread");
        }
        Cells { sync: Mutex::new(sync_tx), index, stats }
    }
}

/// What the cells know of the node's settings (`http::Config`), given when
/// they start.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub data: PathBuf,
    /// The node's event loops (an object's loop: `http::owner`).
    pub threads: usize,
    pub idle: Duration,
    pub max_awake: usize,
    pub max_objects: usize,
    /// Threads for CPU workers (`cpu.rs`).
    pub cpu_threads: usize,
    /// With no manifest: the node's own env vars, for its one program.
    pub environ: Arc<Vec<Vec<u8>>>,
    /// Fleet mode: this node's id.
    pub node: Option<u32>,
}

/// What the cells run: each of the `App`'s programs, loaded (only this side
/// loads programs), and each app's env vars, opened secrets in. Made from
/// the `App` at each deploy, and swapped in with it.
pub struct Code<P> {
    /// By `App::progs` index.
    pub progs: Vec<Arc<P>>,
    /// By `App::tenants` index.
    pub environ: Vec<Arc<Vec<Vec<u8>>>>,
    /// By `App::procs` index: where its cells print.
    pub logs: Vec<Arc<crate::applog::Log>>,
}

impl<P> Code<P> {
    pub fn empty() -> Code<P> {
        Code { progs: vec![], environ: vec![], logs: vec![] }
    }

    /// For `app`, a later `App` than this was made for: its new programs
    /// (an `App` only grows, so the old ones are still right), and every
    /// app's env vars.
    pub fn next(&self, app: &crate::app::App, get: impl Fn(&crate::app::Prog) -> Result<Arc<P>, String>) -> Result<Code<P>, String> {
        let mut progs = self.progs.clone();
        for p in &app.progs[progs.len().min(app.progs.len())..] {
            progs.push(get(p).map_err(|e| format!("{}: {e}", p.what))?);
        }
        let mut logs = self.logs.clone();
        logs.extend(app.procs[logs.len().min(app.procs.len())..].iter().map(|p| crate::applog::Log::new(&app.tenants[p.tenant].key(), &p.name)));
        Ok(Code { progs, environ: app.tenants.iter().map(|t| t.environ.clone()).collect(), logs })
    }
}

/// The programs the cells have loaded, by their bytes and how they run:
/// each loaded once, whichever loop's deploy (or check) needs it first.
/// ponytail: kept until the cells restart, as `App` keeps retired programs.
pub struct Progs<P>(Mutex<HashMap<([u8; 32], Option<crate::engine::Kind>), Arc<P>>>);

impl<P> Progs<P> {
    pub fn new() -> Progs<P> {
        Progs(Mutex::new(HashMap::new()))
    }

    /// `prog`, loaded by `eng` if it isn't yet.
    pub fn get<E: Engine<Program = P>>(&self, eng: &E, prog: &crate::app::Prog) -> Result<Arc<P>, String> {
        use sha2::Digest;
        let key = (sha2::Sha256::digest(&prog.wasm).into(), prog.kind);
        if let Some(p) = self.0.lock().unwrap().get(&key) {
            return Ok(p.clone());
        }
        // Loaded outside the lock: another loop may load it too, once.
        let p = Arc::new(prog.kind.map_or_else(|| eng.load(&prog.wasm), |k| eng.load_as(&prog.wasm, k))?);
        Ok(self.0.lock().unwrap().entry(key).or_insert(p).clone())
    }
}

/// A crash's line. (An app may crash at every request.)
fn crashed<E: Engine>(cell: &mut Cell<E>, line: impl FnOnce(&mut Cell<E>) -> String) {
    match cell.host().log.clone() {
        Some(log) => log.note(|| line(cell)),
        None => eprintln!("{}", line(cell)),
    }
}

/// What a cell wrote (stdout, stderr) in the request that trapped, for the
/// log: a panic's message, from a guest that prints one (combd-sdk does).
pub(crate) fn said<E: Engine>(cell: &mut Cell<E>) -> String {
    let out = &cell.host().out;
    if out.is_empty() {
        return String::new();
    }
    let mut tail = String::new();
    for l in out[out.len().saturating_sub(500)..].trim_ascii().split(|&b| b == b'\n') {
        tail.push_str(if tail.is_empty() { "" } else { " | " });
        crate::applog::clean(l, &mut tail);
    }
    format!(" ({tail})")
}

/// An event cell: one instance serving many requests at once, like a Node
/// process. It runs one callback at a time; requests interleave only where
/// the cell waits (an async call), which it chose.
struct EvInst<E: Engine> {
    gen: u64,
    /// Its process.
    proc: usize,
    /// `None` while a callback runs.
    cell: Option<Cell<E>>,
    reqs: HashMap<u64, EvReq>,
    /// Async calls out: ticket -> request.
    tickets: HashMap<u64, u64>,
    queue: VecDeque<EvCall>,
    /// The request whose event the running callback handles, if any.
    running: Option<u64>,
}

struct EvReq {
    origin: Origin,
    responded: bool,
    /// Its bodies came as streams, if they're over by now or not.
    streams: bool,
    /// Async calls started and events not yet handled.
    open: u32,
    handles: Vec<u64>,
    start: Instant,
    /// Its caller wants it stopped (`CellLoop::stop`).
    stopped: bool,
}

impl EvReq {
    /// Its stream's key (`CellLoop::flows`), if it has one to use: once it's
    /// answered, it's over.
    fn stream(&self) -> Option<u64> {
        match self.origin {
            Origin::Token(k) if !self.responded => Some(k),
            _ => None,
        }
    }
}

/// What an event cell's callback did with a stream.
enum FlowDo {
    Want(u64, Want),
    /// This ticket's request has no streams.
    Whole(u64),
    Start(Vec<u8>),
    Cut,
    /// It cancelled this ticket (maybe not a stream's), its request's.
    Forget(u64, u64),
    /// For a request, on a fetch's handle; and the ticket, if it waits.
    Fetch(u64, Option<u64>, u64, FetchOp),
}

enum EvCall {
    Request(u64, CellReq),
    Event { ticket: u64, req: u64, payload: Vec<u8> },
}

/// Make a cell ready for one callback, for requests `ids`. It gets a fresh
/// host-time budget, as a classic cell gets one per request: an instance
/// lives long, and it would run out.
fn callback<E: Engine>(cell: &mut Cell<E>, ids: Vec<u64>) {
    let h = cell.host();
    h.ev_reqs = ids;
    h.ev_out.clear();
    h.ev_bytes = 0;
    h.host_time = Default::default();
    cell.st.host_time = Default::default();
}

/// Begin `on_request` for request `id`.
fn on_request<E: Engine>(cell: &mut Cell<E>, id: u64, req: CellReq) -> Result<(), String> {
    let req = as_taken(&mut cell.vm, req);
    cell.vm.begin("alloc", &[req.0.len() as u64])?;
    let ptr = crate::finish(&mut cell.vm, u32::MAX, &mut cell.st)?[0] as u32;
    if !cell.vm.write(ptr, &req.0) {
        return Err("bad alloc pointer".into());
    }
    cell.vm.begin("on_request", &[id, ptr as u64, req.0.len() as u64])
}

/// A warm cell, reused across requests like a Worker instance.
pub(crate) struct Cell<E: Engine> {
    pub vm: E::Vm,
    pub st: HostState,
    /// Its process (`App::procs`).
    proc: usize,
}

impl<E: Engine> Cell<E> {
    /// The host state host calls see: the engine's own, if it keeps one.
    pub fn host(&mut self) -> &mut HostState {
        if self.vm.host_state().is_some() {
            self.vm.host_state().unwrap()
        } else {
            &mut self.st
        }
    }

    /// What it waited for: the host call's result, and what `pg_read` gets.
    /// `interp`: as `park`'s.
    pub fn answer(&mut self, interp: bool, value: u64, out: Vec<u8>) {
        if interp {
            self.st.pg_out = out;
            let r: &[u64] = if self.st.pending_results == 0 { &[] } else { &[value] };
            self.vm.resume(r);
        } else {
            self.vm.db_done(value, out);
        }
    }
}

/// An object whose app was taken down, or has no such process any more.
fn gone_reply() -> Reply {
    Reply::new(404, "{\"error\":\"no such process\"}")
}

/// The answer to a request nobody waits for any more.
fn stopped() -> Reply {
    Reply::new(499, "{\"error\":\"stopped\"}")
}

/// How soon a due alarm of such an object is looked at again.
const GONE_AGAIN_MS: i64 = 10_000;

pub(crate) fn fresh<E: Engine>(eng: &E, app: &App, code: &Code<E::Program>, proc: usize, environ: &Arc<Vec<Vec<u8>>>) -> std::io::Result<Cell<E>> {
    let mut vm = eng.spawn(&code.progs[app.procs[proc].prog]).map_err(std::io::Error::other)?;
    if let Some(pages) = app.procs[proc].memory_pages {
        vm.cap_memory(pages).map_err(std::io::Error::other)?;
    }
    let log = code.logs.get(proc).cloned();
    let mut st = HostState { environ: environ.clone(), log: log.clone(), ..HostState::default() };
    // An engine that runs host calls itself (compiled) has its own state:
    // its env vars go there too, or it sees none.
    if let Some(h) = vm.host_state() {
        h.environ = environ.clone();
        h.log = log.clone();
    }
    crate::init(&mut vm, &mut st).map_err(std::io::Error::other)?;
    Ok(Cell { vm, st, proc })
}

/// A cell again, from what `CellVm::freeze` kept. It doesn't run the
/// module's initializer: that would undo the state it just got back.
fn thawed<E: Engine>(eng: &E, app: &App, code: &Code<E::Program>, proc: usize, environ: &Arc<Vec<Vec<u8>>>, frozen: &[u8]) -> std::io::Result<Cell<E>> {
    let log = code.logs.get(proc).cloned();
    let mut vm = eng.thaw(&code.progs[app.procs[proc].prog], frozen).map_err(std::io::Error::other)?;
    if let Some(pages) = app.procs[proc].memory_pages {
        vm.cap_memory(pages).map_err(std::io::Error::other)?;
    }
    if let Some(h) = vm.host_state() {
        h.environ = environ.clone();
        h.log = log.clone();
    }
    Ok(Cell { vm, st: HostState { environ: environ.clone(), log, ..HostState::default() }, proc })
}

/// A request in flight.
struct Task<E: Engine> {
    origin: Origin,
    cell: Cell<E>,
    /// The Durable Object it runs in, if any.
    obj: Option<String>,
    /// And the storage that object had as this began (`outlived`). The cell
    /// can't be asked: a compiled one's state is on its fiber while it waits.
    db: std::sync::Weak<std::sync::Mutex<Db>>,
    /// A WebSocket handshake (it joins the object's list if the answer is
    /// 101), and gone sockets this request takes off the list.
    ws_open: Option<u64>,
    ws_drop: Vec<u64>,
    /// Postgres handles a stateless request opened (they close with it).
    pg: Vec<u64>,
    /// An event cell's callback: its instance. An object's (`obj`), if it
    /// takes many requests at once (`many.rs`): that one's `gen`.
    ev: Option<usize>,
    /// A batch (`handle_batch`): the requests after the first, in order.
    more: Vec<Origin>,
}

/// What came of starting a request on an object.
enum Runs {
    /// Its cell is at it.
    Yes,
    /// The host answered it (`finish_alone`).
    Done,
    /// There was nothing to do.
    No,
}

/// A 2xx: a message answered so is done.
fn ok_status(a: &[u8]) -> bool {
    (200..300).contains(&crate::msg::status_of(a))
}

/// Who waits for an answer from the node.
enum Waiter<E: Engine> {
    /// A cell of this loop's, and how it's paused (`park`'s `interp`).
    Here(Box<Task<E>>, bool),
    /// A CPU worker's job, on its own thread (`CellLoop::jobs`).
    Job(u64),
}

/// A CPU worker's job, at the loop its request came to.
struct Job {
    origin: Origin,
    proc: usize,
    /// Postgres handles it opened (they close with it).
    pg: Vec<u64>,
    gone: Arc<std::sync::atomic::AtomicBool>,
    answers: Sender<(u64, Vec<u8>)>,
}

/// Streaming fetches one request may have open.
const MAX_FETCHES: usize = 100;

/// A worker's request whose bodies are streams (`stream_mb`); or a fetch that
/// streams, where the server's answer is `rx`, and the request's body `tx`.
struct Flow<E: Engine> {
    /// The request's body, from the node; the answer's, to it.
    rx: stream::Rx,
    tx: stream::Tx,
    /// `answer_start` was called: what `handle` returns isn't the answer.
    started: bool,
    /// The client is gone.
    gone: bool,
    /// It crashed, or said so itself: its answer isn't whole.
    cut: bool,
    /// Who waits for the next of the body, at most this many bytes.
    read: Option<(FlowTo<E>, usize)>,
    /// Who waits for these bytes to go, and how many of them have.
    write: Option<(FlowTo<E>, Vec<u8>, usize)>,
    fetch: Option<Fetching<E>>,
    /// Joined to another stream (`flow_pipe`): where the rest of what's read
    /// here goes, and where what's written here comes from.
    to: Option<u64>,
    from: Option<u64>,
    /// Its cell is done, and what's piped to its answer goes on.
    done: bool,
}

/// What only a fetch has.
struct Fetching<E: Engine> {
    /// The client's request it's for: it stops if that client goes.
    by: Option<u64>,
    /// Its answer's status and headers, or why there's none; and who waits
    /// for them.
    head: Option<Vec<u8>>,
    asks: Option<FlowTo<E>>,
    /// The cell has written all of the request's body.
    ended: bool,
    /// And the node knows, or takes no more: the fetch is over.
    shut: bool,
}

impl<E: Engine> Flow<E> {
    /// `by`: a fetch's (`Fetching::by`).
    fn new(by: Option<Option<u64>>) -> Flow<E> {
        let fetch = by.map(|by| Fetching { by, head: None, asks: None, ended: false, shut: false });
        Flow { rx: Default::default(), tx: Default::default(), started: fetch.is_some(), gone: false, cut: false, read: None, write: None, fetch, to: None, from: None, done: false }
    }

    /// A cell waits on it. (Not for the answer to what it hasn't finished
    /// asking: that could be for good.)
    fn waited_on(&self) -> bool {
        let asked = self.fetch.as_ref().is_none_or(|x| x.ended || self.from.is_some());
        self.write.is_some() || asked && (self.read.is_some() || self.fetch.as_ref().is_some_and(|x| x.asks.is_some()))
    }
}

/// Who waits on a stream: a cell that's paused, or an event cell's ticket.
enum FlowTo<E: Engine> {
    Cell(Waiter<E>),
    Ev(CallTo),
}

enum Want {
    /// A fetch's answer's head.
    Head,
    Read(usize),
    Write(Vec<u8>),
}

/// How it went.
enum Went {
    Head(Vec<u8>),
    Read(Vec<u8>),
    Wrote(usize),
    End,
    Gone,
}

/// A stream call's -1.
const GONE: u64 = u32::MAX as u64;
/// The same, to an event cell.
const GONE_EV: u8 = 2;
/// And: its request has no streams. Its bodies are whole.
const WHOLE_EV: u8 = 3;
/// A fetch's head when there's no fetch. (The request may have gone out.)
const NO_FETCH: &str = r#"{"error":"no such fetch: it was closed, or its request has 100 open","kind":"bad","sent":true}"#;
const CLIENT_GONE: &str = r#"{"error":"the client is gone, so its fetch stopped","kind":"failed","sent":true}"#;

/// A Durable Object in memory.
struct Object<E: Engine> {
    /// The warm cell, when no request is using it. `None` after a crash.
    cell: Option<Cell<E>>,
    db: Arc<Mutex<Db>>,
    busy: bool,
    /// Requests waiting their turn.
    waiting: VecDeque<(Origin, CellReq)>,
    last_used: Instant,
    /// Commits that wrote (numbered), and how many of them are on disk.
    committed: u64,
    synced: u64,
    syncing: bool,
    /// A new object's folders, fsynced with its first commit.
    new_dirs: Vec<PathBuf>,
    /// Answers waiting for an fsync: (the commit they need, origin, answer,
    /// and the WebSocket sends that wait with it).
    held: Vec<(u64, Origin, Reply, Vec<WsOut>)>,
    /// Paused for a checkpoint: requests wait until it's done.
    checkpointing: bool,
    /// Its WebSocket list (`_combd_sockets`), read once it's needed.
    socks: Option<BTreeSet<u64>>,
    /// Postgres handles it holds (pinned connections), and when one was last used.
    pg: Vec<u64>,
    pg_used: Instant,
    /// The message the request at work is (`jobs.rs`): noted if it's done.
    doing: Option<Note>,
    /// What the alarm index was last told (one node), to tell it only of a change.
    wake: Option<i64>,
    /// What the index holds for it, never later than what's safely on disk
    /// says; and whether `wake` is news to it (`synced`).
    indexed: Option<i64>,
    reindex: bool,
    /// It takes other requests while one waits: those part-way, for its cell.
    many: Option<Box<many::Many>>,
    /// Bytes those let out that wait to be proven.
    unproven: usize,
}

/// One node, before a commit: the index hears of a wake that's sooner than
/// what it holds, so none is lost. A later one waits for the fsync.
fn sooner(cells: &Cells, name: &str, indexed: &mut Option<i64>, at: Option<i64>) {
    let Some(at) = at.filter(|at| indexed.is_none_or(|had| *at < had)) else { return };
    match cells.index.lock().unwrap().set(name, Some(at)) {
        Ok(()) => *indexed = Some(at),
        Err(e) => eprintln!("object {name:?}: alarm index: {e}"),
    }
}

impl<E: Engine> Object<E> {
    fn new(db: Db) -> Object<E> {
        Object {
            new_dirs: vec![],
            cell: None,
            db: Arc::new(Mutex::new(db)),
            busy: false,
            waiting: VecDeque::new(),
            last_used: Instant::now(),
            committed: 0,
            synced: 0,
            syncing: false,
            held: vec![],
            checkpointing: false,
            socks: None,
            pg: vec![],
            pg_used: Instant::now(),
            doing: None,
            wake: None,
            indexed: None,
            reindex: false,
            many: None,
            unproven: 0,
        }
    }

    /// Requests are part-way in it (`many`).
    fn part_way(&self) -> bool {
        self.many.as_ref().is_some_and(|m| m.part_way())
    }
}

/// A socket process's instance: one per WebSocket, on the loop that holds
/// the connection. In memory only: no bucket, no storage, no output gate.
struct Session<E: Engine> {
    sock: u64,
    proc: usize,
    /// `None`: not started, or hibernating: then `frozen` is what its cell
    /// changed (`hibernate = "auto"`), or `state` what the app kept.
    cell: Option<Cell<E>>,
    frozen: Option<Vec<u8>>,
    state: Option<Vec<u8>>,
    busy: bool,
    /// The event it's running (`WSMSG`, `HIBERNATE`, ...).
    running: String,
    waiting: VecDeque<(Origin, CellReq)>,
    last_used: Instant,
    /// In the loop's `ready` line.
    ready: bool,
}

/// A session's mailbox while its loop is behind (`max_awake`).
const BEHIND_MAILBOX: usize = 8;

/// What the host asks a session that's idle past `hibernate_ms`.
const HIBERNATE: &str = "do HIBERNATE /";

/// What a module exports to say it takes requests as they came, any bytes.
/// Another gets text, as every module did before 0.2.
const BYTES: &str = "combd_bytes";

/// `req` as this module takes it.
pub(crate) fn as_taken<V: CellVm>(vm: &mut V, req: CellReq) -> CellReq {
    let req = if vm.has_export(crate::app::HEADERS) { req } else { req.without_head() };
    if vm.has_export(BYTES) { req } else { req.into_text() }
}

/// A burst leaves a pool as big as it was: keep only what's been used in
/// the last `idle` (the newest stays, warm for the next request).
fn trim_idle<T>(pool: &mut Vec<(T, Instant)>, idle: Duration) {
    let stale = pool.iter().take(pool.len().saturating_sub(1)).take_while(|(_, at)| at.elapsed() >= idle).count();
    pool.drain(..stale);
}

/// One event loop's cells: objects, sessions, workers, and their storage.
/// They see the node only through the line (`Down` in, `Up` out).
pub(crate) struct CellLoop<'a, E: Engine> {
    /// The run queue's round: slices left in it, and each org's share
    /// (`None`: one org, no limit), and what each org has used of it.
    round: (usize, Option<usize>),
    round_used: HashMap<String, usize>,
    /// The node's memory pressure and disk, as told (`Down::Health`).
    pressure: u64,
    disk_low: bool,
    eng: &'a E,
    /// What they know of the node's settings.
    set: &'a Settings,
    /// What this node's cells share across loops (`Cells`), and the
    /// programs they've loaded.
    cells: &'a Cells,
    progs: &'a Progs<E::Program>,
    /// The app as of the last deploy (`Down::Deploy`).
    app: Arc<App>,
    /// `app`'s programs, loaded, and its apps' env vars.
    code: Arc<Code<E::Program>>,
    me: usize,
    /// Warm worker cells per process, and when each was put back (the
    /// newest last). The sweep trims ones idle too long (`trim_idle`).
    pools: Vec<Vec<(Cell<E>, Instant)>>,
    tasks: VecDeque<Task<E>>,
    objects: HashMap<String, Object<E>>,
    /// Alarms of objects this loop owns: (due, name). Entries can be stale;
    /// the object's storage is checked when one fires.
    alarms: BinaryHeap<Reverse<(i64, String)>>,
    /// Retries so far, for alarms that failed.
    tries: HashMap<String, u32>,
    last_sweep: Instant,
    /// This loop is behind (`note_behind`).
    behind: bool,
    /// The objects the node's been told hold a database session or a beat
    /// (`Up::Anchor`).
    anchors: std::collections::HashSet<String>,
    /// The sockets this loop holds (`Down::SockOpen`).
    socks_open: std::collections::HashSet<u64>,
    /// Socket processes' sessions on this loop, by name.
    sessions: HashMap<String, Session<E>>,
    /// When this loop last added its cells' time to the stats.
    last_publish: Instant,
    /// Per process (by index): the ns its cells ran and the slices, since
    /// they last went into `Stats::procs`.
    ran: Vec<(u64, u64)>,
    /// Sleeping sessions with work, in order, for when there's room
    /// (`max_awake`).
    ready: VecDeque<String>,
    /// Sockets that are gone, per object, until a committed request has
    /// taken them off the object's list (`_combd_sockets`).
    ws_gone: HashMap<String, BTreeSet<u64>>,
    /// Lost sockets we've told their object about already.
    ws_lost: std::collections::HashSet<u64>,
    /// Cells waiting on the database, by park number; and the Postgres
    /// handles cells on this loop hold.
    parked: HashMap<u64, Waiter<E>>,
    next_park: u64,
    /// CPU workers' threads, and this loop's jobs there.
    cpu: &'a Cpu<E::Program>,
    jobs: HashMap<u64, Job>,
    next_job: u64,
    /// Requests whose bodies are streams, by token.
    flows: HashMap<u64, Flow<E>>,
    /// Who waits for each `fetch` that's at work (`fetches_left`).
    fetching: HashSet<CallTo>,
    /// The cells': each handle's object (it outlives requests), or `None`
    /// for a stateless request's (it closes when the request ends), and
    /// how long it may sit unused.
    pg_of: HashMap<u64, (Option<String>, Duration)>,
    /// Event cells: which processes are (their module exports
    /// `on_request`), their instances, and their timers (due, instance,
    /// generation, ticket).
    ev_mode: Vec<bool>,
    ev: Vec<Option<EvInst<E>>>,
    ev_gen: u64,
    next_ev_req: u64,
    /// Objects with requests part-way, by their `Many::gen`.
    many: HashMap<u64, String>,
    ev_timers: BinaryHeap<Reverse<(Instant, usize, u64, u64)>>,
    /// The cells': tokens of waiting requests whose connection is gone.
    cancelled: std::collections::HashSet<u64>,
    ups: VecDeque<Up>,
    deferred: VecDeque<(CallTo, Vec<u8>)>,
    /// Objects' beats: name -> (every, next, count).
    ticks: HashMap<String, (Duration, Instant, u64)>,
}

impl<'a, E: Engine> CellLoop<'a, E> {
    /// A loop's cells, with nothing deployed yet (`Down::Deploy`).
    pub(crate) fn new(eng: &'a E, set: &'a Settings, cells: &'a Cells, progs: &'a Progs<E::Program>, cpu: &'a Cpu<E::Program>, me: usize) -> CellLoop<'a, E> {
        CellLoop {
            round: (0, None),
            round_used: HashMap::new(),
            pressure: 0,
            disk_low: false,
            eng,
            set,
            cells,
            progs,
            app: Arc::new(App::empty()),
            code: Arc::new(Code::empty()),
            me,
            pools: vec![],
            tasks: VecDeque::new(),
            objects: HashMap::new(),
            alarms: BinaryHeap::new(),
            tries: HashMap::new(),
            last_sweep: Instant::now(),
            anchors: Default::default(),
            socks_open: Default::default(),
            sessions: HashMap::new(),
            last_publish: Instant::now(),
            ran: vec![],
            ready: VecDeque::new(),
            ws_gone: HashMap::new(),
            ws_lost: Default::default(),
            parked: HashMap::new(),
            next_park: 0,
            cpu,
            jobs: HashMap::new(),
            next_job: 0,
            flows: HashMap::new(),
            fetching: HashSet::new(),
            pg_of: HashMap::new(),
            ev_mode: vec![],
            ev: vec![],
            ev_gen: 0,
            next_ev_req: 0,
            many: HashMap::new(),
            ev_timers: BinaryHeap::new(),
            cancelled: Default::default(),
            ups: VecDeque::new(),
            deferred: VecDeque::new(),
            ticks: HashMap::new(),
            behind: false,
        }
    }
}

impl<E: Engine> CellLoop<'_, E> {
    /// The cells send to the node.
    fn up(&mut self, m: Up) -> std::io::Result<()> {
        self.ups.push_back(m);
        Ok(())
    }

    /// The cells' own loop: the node's messages in from `line`, fsyncs done
    /// from `fsyncs` (`waker`'s token), their turn, their messages out. It
    /// ends when the node closes its end.
    pub(crate) fn run(&mut self, mut line: End, mut poll: Poll, fsyncs: Receiver<Done>, cpu: Receiver<cpu::Say>) -> std::io::Result<()> {
        poll.registry().register(&mut line.s, LINE, Interest::READABLE)?;
        let mut events = Events::with_capacity(64);
        let mut writable = false;
        self.start_cells()?;
        loop {
            let timeout = if self.busy() { Duration::ZERO } else { self.next_due().map_or(TICK, |n| n.min(TICK)) };
            match poll.poll(&mut events, Some(timeout)) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => r?,
            }
            while let Ok(done) = fsyncs.try_recv() {
                self.fsynced(done);
            }
            while let Ok(say) = cpu.try_recv() {
                self.job_said(say)?;
            }
            if events.iter().any(|e| e.token() == LINE && (e.is_readable() || e.is_read_closed())) {
                if !line.fill(events.iter().any(|e| e.token() == LINE && e.is_read_closed()))? {
                    return Ok(());
                }
                while let Some(m) = line.next(Down::decode)? {
                    self.on_down(m);
                }
            }
            self.chores();
            self.round_begin();
            while self.round_some(LINE_BATCH)? {
                self.send_ups(&mut line)?;
            }
            self.round_end();
            self.send_ups(&mut line)?;
            // What the socket didn't take goes when it can.
            if line.pending() != writable {
                writable = line.pending();
                let interest = if writable { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
                poll.registry().reregister(&mut line.s, LINE, interest)?;
            }
        }
    }

    /// What the cells have queued for the node, onto the line.
    fn send_ups(&mut self, line: &mut End) -> std::io::Result<()> {
        for m in self.take_ups() {
            line.send(|b| m.encode(b));
        }
        line.flush().map(|_| ())
    }

    /// An fsync (or the checkpoint after it) is done.
    fn fsynced(&mut self, done: Done) {
        match done {
            Done::Synced { obj, gen, ok } => {
                let _ = self.synced(&obj, gen, ok);
            }
            Done::Checkpointed { obj } => {
                if let Some(o) = self.objects.get_mut(&obj) {
                    o.checkpointing = false;
                    o.db.lock().unwrap().checkpointed();
                }
                self.next_waiting(&obj);
                self.kick_sync(&obj);
            }
        }
    }

    /// The cells start: a warm cell for each process, and the alarms from
    /// before a restart.
    fn start_cells(&mut self) -> std::io::Result<()> {
        self.warm(0)?;
        let threads = self.set.threads;
        for (name, at) in self.cells.index.lock().unwrap().all().unwrap_or_default() {
            if owner(&name, threads) == self.me {
                self.alarms.push(Reverse((at, name)));
            }
        }
        Ok(())
    }

    /// When the cells next have something to do: an alarm, a timer, a beat.
    fn next_due(&self) -> Option<Duration> {
        let next = self.alarms.peek().map(|Reverse((at, _))| Duration::from_millis((at - now_ms()).max(0) as u64));
        let timer = self.ev_timers.peek().map(|Reverse((at, ..))| *at).into_iter().chain(self.ticks.values().map(|t| t.1)).min().map(|at| at.saturating_duration_since(Instant::now()));
        match (next, timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Work waiting: requests to run, or answers deferred to the next turn.
    fn busy(&self) -> bool {
        !self.tasks.is_empty() || !self.deferred.is_empty()
    }

    fn take_ups(&mut self) -> VecDeque<Up> {
        std::mem::take(&mut self.ups)
    }

    /// The cells' timers: local alarms (one node; a fleet's come from its
    /// index, as requests), and the sweep.
    fn chores(&mut self) {
        let fleet = self.set.node.is_some();
        if !fleet {
            self.fire_alarms();
        }
        if self.last_sweep.elapsed() >= TICK {
            crate::applog::tick();
            self.many_late();
            if fleet {
                self.fleet_sweep();
            } else {
                self.sweep();
            }
        }
    }

    /// An event cell's answer for after its callback (`round` hands it on).
    fn defer(&mut self, to: CallTo, payload: Vec<u8>) {
        self.deferred.push_back((to, payload));
    }

    /// The cells' turn: answers deferred to now, event cells' timers,
    /// objects' beats, one round of the run queue, and sessions that may wake.
    fn round_begin(&mut self) {
        for (to, payload) in std::mem::take(&mut self.deferred) {
            self.on_down(Down::Back { to, back: Back::Answer(payload) });
        }
        self.ev_tick();
        self.fire_ticks();
        // One round of the run queue: every request gets one slice, but
        // each org gets an equal share of the round, so one busy tenant
        // can't crowd out the rest. An org that needs less than its share
        // gets all it needs; what it leaves goes unspent this round, and
        // the round is shorter (the poll comes sooner).
        self.round = (self.tasks.len(), self.round_share());
        self.round_used.clear();
    }

    /// Up to `n` more of this round's slices; `true` while it has more.
    /// The loop hands their answers over in between, so they're written
    /// while still in cache: all of a round's at once (1000 pages of 8 KB)
    /// cost million's page 16% at 1000 connections.
    fn round_some(&mut self, n: usize) -> std::io::Result<bool> {
        let (left, share) = self.round;
        let app = self.app.clone();
        for _ in 0..n.min(left) {
            self.round.0 -= 1;
            // (Some may have been stopped since the round began.)
            let Some(mut t) = self.tasks.pop_front() else { return Ok(false) };
            if let Some(share) = share {
                let org = &app.tenants[app.procs[t.cell.proc].tenant].org;
                let n = match self.round_used.get_mut(org) {
                    Some(n) => n,
                    None => self.round_used.entry(org.clone()).or_default(),
                };
                if *n >= share {
                    self.tasks.push_back(t);
                    continue;
                }
                *n += 1;
            }
            // A host call that's done at once (a send, the clock, a query
            // that didn't wait) costs the cell no round: it goes on, in
            // its slice's time. Before, each was a trip round the loop
            // (14 us on an M4), so a chunk telling 160 watchers took 160.
            let (proc, started) = (t.cell.proc, Instant::now());
            let outcome = loop {
                let o = t.cell.vm.run(crate::SLICE);
                let Outcome::HostCall { import, args } = o else { break Ok(o) };
                let r = crate::serve(&mut t.cell.vm, import, &args, &mut t.cell.st);
                if r.is_err() || t.cell.st.pending.is_some() || started.elapsed() >= SLICE_TIME {
                    break Err(r);
                }
            };
            self.ran(proc, started, 1);
            // Out of time after a host call, or one that waits: as before.
            let outcome = match outcome {
                Ok(o) => o,
                Err(Ok(())) => {
                    match t.cell.st.pending.take() {
                        Some(op) => self.park(t, op, true),
                        None => self.tasks.push_back(t),
                    }
                    continue;
                }
                Err(Err(trap)) => Outcome::Trap(trap),
            };
            let answer = match outcome {
                Outcome::Yield => {
                    // A compiled cell paused inside a database call: park it.
                    match t.cell.vm.db_pending() {
                        Some(op) => self.park(t, op, false),
                        None => self.tasks.push_back(t),
                    }
                    continue;
                }
                Outcome::HostCall { .. } => unreachable!("served above"),
                // An event cell's callback answers by `respond`, not by return.
                Outcome::Done(_) if t.ev.is_some() => Ok(vec![]),
                Outcome::Done(r) => {
                    let a = crate::response(&t.cell.vm, &r);
                    // Cells that export `release` free the answer once we've read it.
                    if t.cell.vm.begin("release", &[r[0] >> 32, r[0] & 0xffff_ffff]).is_ok() {
                        let _ = crate::finish(&mut t.cell.vm, u32::MAX, &mut t.cell.st);
                    }
                    Ok(a)
                }
                Outcome::Trap(trap) => Err(trap),
            };
            if t.ev.is_some() {
                self.ev_finish(t, answer.err());
                continue;
            }
            let (origin, name) = (t.origin, t.obj.clone());
            if let Some((reply, ws)) = self.finish_task(t, answer) {
                self.release(name.as_deref(), origin, reply, ws)?;
            }
        }
        Ok(self.round.0 > 0)
    }

    fn round_end(&mut self) {
        self.wake_ready();
        self.fetches_left();
    }

    /// An answer is ready (after the output gate): send it, then do the
    /// WebSocket sends that waited with it.
    fn release(&mut self, name: Option<&str>, origin: Origin, reply: Reply, ws: Vec<WsOut>) -> std::io::Result<()> {
        self.answer(origin, reply)?;
        match name {
            Some(n) if !ws.is_empty() => self.up(Up::Ws { name: n.to_string(), out: ws }),
            _ => Ok(()),
        }
    }

    /// The cells' answer to a request: a token's goes up to the node, and
    /// their own kinds (an alarm's, a beat's, a send's, an event cell's, the
    /// core's: `finish_task` told it) are done with here.
    fn answer(&mut self, origin: Origin, reply: Reply) -> std::io::Result<()> {
        match origin {
            Origin::Token(token) => {
                // What's piped to it goes on without its cell.
                if let Some(f) = self.flows.get_mut(&token).filter(|f| f.started && !f.cut && !f.gone && f.from.is_some()) {
                    f.done = true;
                    if let Some((to, _)) = f.read.take() {
                        self.flow_tell(to, Went::Gone);
                    }
                    self.flow_go(token);
                    return Ok(());
                }
                self.cancelled.remove(&token);
                let Some(f) = self.flows.remove(&token) else { return self.up(Up::Answer { token, reply }) };
                for h in f.from.into_iter().chain(f.to) {
                    self.fetch_close(h);
                }
                // An event cell may answer with some of it still to go. (And
                // one that was piped here, and isn't done, never will be.)
                let end = if f.cut || f.write.is_some() || f.from.is_some() { stream::End::Cut } else { stream::End::Whole };
                for to in f.read.map(|r| r.0).into_iter().chain(f.write.map(|w| w.0)) {
                    self.flow_tell(to, Went::Gone);
                }
                // Its answer went as it was written: this is its end. A
                // crash cuts it off, so the client can tell.
                self.up(if f.started { Up::AnswerEnd { token, end } } else { Up::Answer { token, reply } })
            }
            Origin::Alarm { .. } | Origin::Fleet(_) | Origin::Ev | Origin::Discard | Origin::Tick => Ok(()),
            // Never: the node hands the cells tokens.
            _ => {
                #[cfg(test)]
                panic!("a node's origin reached the cells");
                #[cfg(not(test))]
                Ok(())
            }
        }
    }

    /// A request for an event cell: the least busy instance with room takes
    /// it, or a new one starts.
    fn ev_request(&mut self, origin: Origin, proc: usize, req: CellReq) -> std::io::Result<()> {
        let cap = self.app.procs[proc].max_concurrent;
        let pick = self.ev.iter().enumerate().filter_map(|(i, e)| e.as_ref().filter(|e| e.proc == proc && e.reqs.len() < cap).map(|e| (e.reqs.len(), i))).min().map(|(_, i)| i);
        let i = match pick {
            Some(i) => i,
            None => {
                self.ev_gen += 1;
                let inst = EvInst { gen: self.ev_gen, proc, cell: Some(fresh(self.eng, &self.app, &self.code, proc, &self.environ_for(proc))?), reqs: HashMap::new(), tickets: HashMap::new(), queue: VecDeque::new(), running: None };
                self.cells.stats.ev_instances.fetch_add(1, Relaxed);
                match self.ev.iter().position(Option::is_none) {
                    Some(i) => {
                        self.ev[i] = Some(inst);
                        i
                    }
                    None => {
                        self.ev.push(Some(inst));
                        self.ev.len() - 1
                    }
                }
            }
        };
        self.next_ev_req += 1;
        let id = self.next_ev_req;
        self.cells.stats.ev_requests.fetch_add(1, Relaxed);
        let inst = self.ev[i].as_mut().unwrap();
        let streams = matches!(origin, Origin::Token(k) if self.flows.contains_key(&k));
        inst.reqs.insert(id, EvReq { origin, responded: false, streams, open: 0, handles: vec![], start: Instant::now(), stopped: false });
        inst.queue.push_back(EvCall::Request(id, req));
        self.ev_kick(i);
        Ok(())
    }

    /// Start the instance's next callback, if it's free.
    fn ev_kick(&mut self, i: usize) {
        let Some(inst) = self.ev.get_mut(i).and_then(Option::as_mut) else { return };
        if inst.cell.is_none() {
            return;
        }
        let Some(call) = inst.queue.pop_front() else { return };
        let mut cell = inst.cell.take().unwrap();
        let ids: Vec<u64> = inst.reqs.keys().copied().collect();
        callback(&mut cell, ids);
        let started = match call {
            EvCall::Request(id, req) => {
                inst.running = None;
                on_request(&mut cell, id, req)
            }
            EvCall::Event { ticket, req, payload } => {
                inst.running = Some(req);
                let n = payload.len() as u64;
                cell.host().ev_payload = payload;
                cell.vm.begin("on_event", &[ticket, n])
            }
        };
        let t = Task { origin: Origin::Ev, cell, obj: None, db: Default::default(), ws_open: None, ws_drop: vec![], pg: vec![], ev: Some(i), more: vec![] };
        match started {
            Ok(()) => self.tasks.push_back(t),
            Err(e) => {
                self.ev_finish(t, Some(e));
            }
        }
    }

    /// A callback returned: do what it asked, finish requests that are done,
    /// and start the next callback. A trap takes the instance down.
    fn ev_finish(&mut self, t: Task<E>, trap: Option<String>) {
        if t.obj.is_some() {
            return self.many_finish(t, trap);
        }
        let i = t.ev.unwrap();
        // Handles from blocking pg_open last one callback.
        for h in t.pg {
            self.pg_close(h);
        }
        let mut cell = t.cell;
        cell.host().end_line();
        let Some(inst) = self.ev.get_mut(i).and_then(Option::as_mut) else { return };
        if let Some(trap) = trap {
            crashed(&mut cell, |c| format!("event cell trapped: {trap}{}", said(c)));
            return self.ev_crash(i);
        }
        // What it printed is for its next crash's line, not kept for good:
        // a full buffer took no more, and said nothing of a later panic.
        cell.host().out.clear();
        // Plain `send`s (the async ones are in `ev_out`).
        let plain = std::mem::take(&mut cell.host().ws_out);
        let actions = std::mem::take(&mut cell.host().ev_out);
        // Open tickets, capped per instance: each callback may ask for
        // 10,000 things, timers included, and each timer's callback for
        // 10,000 more. Past the cap it's broken, or an attack: it crashes.
        // (Those that are back wait in its queue, and count too: they may
        // come back faster than it takes them.)
        let asks = actions.iter().filter(|a| matches!(a, EvAction::Async { .. })).count();
        if inst.tickets.len() + inst.queue.len() + asks > MAX_EV_TICKETS {
            eprintln!("event cell: over {MAX_EV_TICKETS} things in flight: crashed");
            return self.ev_crash(i);
        }
        inst.cell = Some(cell);
        if let Some(q) = inst.running.take().and_then(|r| inst.reqs.get_mut(&r)) {
            q.open = q.open.saturating_sub(1);
        }
        let (gen, mut replies, mut ops, mut closes, mut sends) = (inst.gen, vec![], vec![], vec![], vec![]);
        // Its streams' part, in order, and all before the answers: those end
        // them. (What comes after its own answer finds no stream.)
        let mut flows = vec![];
        let from = inst.proc;
        sends.extend(plain.into_iter().filter_map(|o| if let WsOut::Message(m) = o { Some(m) } else { None }));
        for a in actions {
            match a {
                EvAction::Respond(req, text) => {
                    if let Some(q) = inst.reqs.get_mut(&req).filter(|q| !q.responded) {
                        q.responded = true;
                        replies.push((q.origin, Reply::from_cell(text)));
                    }
                }
                EvAction::Async { req, ticket, op } => {
                    if let Some(q) = inst.reqs.get_mut(&req) {
                        q.open += 1;
                        inst.tickets.insert(ticket, req);
                        let want = match op {
                            AsyncOp::BodyRead(cap) => Want::Read(cap),
                            AsyncOp::AnswerWrite(b) => Want::Write(b),
                            AsyncOp::Stream(h, op) => {
                                flows.push((None, FlowDo::Fetch(req, Some(ticket), h, op)));
                                continue;
                            }
                            op => {
                                ops.push((req, ticket, op));
                                continue;
                            }
                        };
                        flows.push((q.stream(), if q.streams { FlowDo::Want(ticket, want) } else { FlowDo::Whole(ticket) }));
                    }
                }
                EvAction::Start(req, head) => flows.extend(inst.reqs.get(&req).map(|q| (q.stream(), FlowDo::Start(head)))),
                EvAction::Stream(req, h, op) => flows.push((None, FlowDo::Fetch(req, None, h, op))),
                EvAction::Cut(req) => flows.extend(inst.reqs.get(&req).map(|q| (q.stream(), FlowDo::Cut))),
                EvAction::Cancel(req, ticket) => {
                    // Its own requests' only. One that's back already (its
                    // event waits its turn) isn't in `tickets` any more.
                    if inst.tickets.get(&ticket) == Some(&req) {
                        inst.tickets.remove(&ticket);
                        ops.retain(|&(_, t, _)| t != ticket);
                        if let Some(q) = inst.reqs.get_mut(&req) {
                            q.open = q.open.saturating_sub(1);
                            flows.push((q.stream(), FlowDo::Forget(req, ticket)));
                        }
                    }
                }
                EvAction::Send(m) => sends.push(m),
                EvAction::PgClose(req, h) => {
                    if let Some(q) = inst.reqs.get_mut(&req) {
                        if q.handles.contains(&h) {
                            q.handles.retain(|&x| x != h);
                            closes.push(h);
                        }
                    }
                }
            }
        }
        for (token, what) in flows {
            let to = |ticket| CallTo::Ev(i, gen, ticket);
            match (what, token) {
                (FlowDo::Want(ticket, want), _) => self.flow_want(token, FlowTo::Ev(to(ticket)), want),
                (FlowDo::Whole(ticket), _) => self.defer(to(ticket), vec![WHOLE_EV]),
                (FlowDo::Start(head), Some(k)) => {
                    self.flow_start(k, head);
                }
                (FlowDo::Cut, Some(k)) => self.flow_cut(k),
                (FlowDo::Forget(req, ticket), k) => {
                    let its = self.ev[i].as_ref().and_then(|e| e.reqs.get(&req)).map_or(vec![], |q| q.handles.clone());
                    for k in k.into_iter().chain(its) {
                        self.flow_forget(k, to(ticket));
                    }
                }
                (FlowDo::Fetch(req, ticket, h, op), _) => self.ev_fetch(i, req, ticket.map(to), h, op),
                _ => {}
            }
        }
        for (origin, reply) in replies {
            let _ = self.answer(origin, reply);
        }
        for h in closes {
            self.pg_close(h);
        }
        for (req, ticket, op) in ops {
            self.ev_start(i, gen, req, ticket, op);
        }
        for msg in sends {
            let _ = self.up(Up::Call { to: None, from, msg });
        }
        self.ev_reap(i);
        self.ev_kick(i);
    }

    /// Start an async call for an event cell's request.
    fn ev_start(&mut self, i: usize, gen: u64, req: u64, ticket: u64, op: AsyncOp) {
        let to = CallTo::Ev(i, gen, ticket);
        let proc = self.ev[i].as_ref().map_or(0, |e| e.proc);
        let ask = match op {
            AsyncOp::Timer(ms) => return self.ev_timers.push(Reverse((Instant::now() + Duration::from_millis(ms), i, gen, ticket))),
            AsyncOp::Call(msg) => {
                let _ = self.up(Up::Call { to: Some(to), from: proc, msg });
                return;
            }
            AsyncOp::Fetch(r) => DbAsk::Fetch(r),
            AsyncOp::PgOpen(r) => DbAsk::Open(r),
            AsyncOp::PgQuery(0, r) => DbAsk::Query(r),
            AsyncOp::PgQuery(h, r) => {
                if !self.ev[i].as_ref().and_then(|e| e.reqs.get(&req)).is_some_and(|q| q.handles.contains(&h)) {
                    return self.defer(to, json_err(&format!("pg_query_async: no such handle {h}")));
                }
                DbAsk::QueryOn(h, r)
            }
            AsyncOp::BodyRead(_) | AsyncOp::AnswerWrite(_) | AsyncOp::Stream(..) => unreachable!("a stream's: `ev_finish` did it"),
        };
        self.db_up(to, proc, ask);
    }

    fn db_up(&mut self, to: CallTo, proc: usize, ask: DbAsk) {
        if let DbAsk::Fetch(_) = ask {
            self.fetching.insert(to);
        }
        let _ = self.up(Up::Db { to, proc, ask });
    }

    /// Stop the fetches that nobody waits for now, whatever became of who
    /// did: cancelled, stopped, out of time, crashed.
    fn fetches_left(&mut self) {
        if self.fetching.is_empty() {
            return;
        }
        let mut all = std::mem::take(&mut self.fetching);
        all.retain(|&to| {
            let there = match to {
                CallTo::Park(p) => self.parked.get(&p).is_some_and(|w| self.of(w).is_some()),
                CallTo::Ev(many::MANY, gen, t) => self.many.get(&gen).and_then(|n| self.objects.get(n)?.many.as_ref()).is_some_and(|m| m.waits(gen, t)),
                CallTo::Ev(i, gen, t) => self.ev.get(i).and_then(Option::as_ref).is_some_and(|e| e.gen == gen && e.tickets.contains_key(&t)),
            };
            if !there {
                if let CallTo::Park(p) = to {
                    self.parked.remove(&p);
                }
                let _ = self.up(Up::FetchStop(to));
            }
            there
        });
        self.fetching = all;
    }

    /// An async call is back: queue its event for the instance.
    fn ev_done(&mut self, i: usize, gen: u64, ticket: u64, done: Back) {
        if i == many::MANY {
            return self.many_done(gen, ticket, done);
        }
        let live = self.ev.get(i).and_then(Option::as_ref).is_some_and(|e| e.gen == gen);
        let req = if live { self.ev[i].as_mut().unwrap().tickets.remove(&ticket) } else { None };
        let alive_req = req.filter(|r| self.ev[i].as_ref().is_some_and(|e| e.reqs.contains_key(r)));
        let payload = match done {
            Back::Answer(a) => a,
            Back::Failed(e) => json_err(&e),
            Back::Handle(h, idle) => {
                let Some(r) = alive_req else {
                    // Its request (or instance) is gone: give it straight back.
                    let _ = self.up(Up::DbClose(h));
                    return;
                };
                self.pg_of.insert(h, (None, idle));
                self.ev[i].as_mut().unwrap().reqs.get_mut(&r).unwrap().handles.push(h);
                serde_json::json!({ "handle": h }).to_string().into_bytes()
            }
        };
        let Some(r) = alive_req else { return };
        self.ev[i].as_mut().unwrap().queue.push_back(EvCall::Event { ticket, req: r, payload });
        self.ev_kick(i);
    }

    /// Requests that are answered and have nothing open are done; their
    /// handles close.
    fn ev_reap(&mut self, i: usize) {
        let Some(inst) = self.ev.get_mut(i).and_then(Option::as_mut) else { return };
        let done: Vec<u64> = inst.reqs.iter().filter(|(_, q)| q.responded && q.open == 0).map(|(&id, _)| id).collect();
        let mut closes = vec![];
        for id in done {
            closes.extend(inst.reqs.remove(&id).unwrap().handles);
        }
        for h in closes {
            self.pg_close(h);
        }
        // An idle instance goes, unless it's the first: that one stays warm.
        // ponytail: drops at once; keep it for `idle` if start-up cost shows.
        let inst = self.ev[i].as_ref().unwrap();
        let first = self.ev.iter().position(|e| e.as_ref().is_some_and(|e| e.proc == inst.proc));
        let retired = self.app.procs[inst.proc].retired;
        if (first != Some(i) || retired) && inst.reqs.is_empty() && inst.queue.is_empty() && inst.cell.is_some() {
            self.ev[i] = None;
        }
    }

    /// An instance trapped: its unanswered requests fail, its handles close,
    /// and it's gone (a fresh one starts when needed). Let it crash.
    fn ev_crash(&mut self, i: usize) {
        let Some(inst) = self.ev.get_mut(i).and_then(Option::take) else { return };
        eprintln!("event cell crashed, with {} requests in flight", inst.reqs.len());
        for q in inst.reqs.into_values() {
            if !q.responded {
                self.flow_crashed(q.origin);
                let _ = self.answer(q.origin, Reply::new(500, "{\"error\":\"the cell crashed\"}"));
            }
            for h in q.handles {
                self.pg_close(h);
            }
        }
    }

    /// Timers that are due, and requests past their time, or stopped.
    fn ev_tick(&mut self) {
        let now = Instant::now();
        while self.ev_timers.peek().is_some_and(|Reverse((at, ..))| *at <= now) {
            let Reverse((_, i, gen, ticket)) = self.ev_timers.pop().unwrap();
            self.ev_done(i, gen, ticket, Back::Answer(vec![]));
        }
        for i in 0..self.ev.len() {
            let Some(inst) = self.ev[i].as_mut() else { continue };
            let p = &self.app.procs[inst.proc];
            let (answer_in, lasts) = (p.answer_in(), p.lasts());
            let mut late = vec![];
            let mut over = vec![];
            for (&id, q) in inst.reqs.iter_mut() {
                // What a stream waits for its client isn't the request's
                // time: the node gives up on a client that does nothing. Nor
                // is what its fetches wait for a server that does.
                let waits = |k: &u64| self.flows.get(k).is_some_and(Flow::waited_on);
                if q.stream().is_some_and(|k| waits(&k) || q.handles.iter().any(waits)) {
                    q.start = now;
                }
                if !q.responded && (q.stopped || q.start.elapsed() > answer_in) {
                    q.responded = true;
                    late.push(q.origin);
                }
                if q.stopped || q.start.elapsed() > lasts {
                    over.push(id);
                }
            }
            let mut closes = vec![];
            let any = !over.is_empty();
            if any {
                inst.tickets.retain(|_, r| !over.contains(r));
                // Not begun, or its event is in line: nothing more runs for it.
                inst.queue.retain(|(EvCall::Request(id, _) | EvCall::Event { req: id, .. })| !over.contains(id));
            }
            for id in over {
                closes.extend(inst.reqs.remove(&id).unwrap().handles);
            }
            for origin in late {
                self.flow_crashed(origin);
                let _ = self.answer(origin, Reply::new(504, "{\"error\":\"the cell didn't answer in time\"}"));
            }
            for h in closes {
                self.pg_close(h);
            }
            if any {
                self.ev_reap(i); // it may have been its last
            }
        }
    }

    /// An object leaves memory: its database handles close (rolling back and
    /// releasing locks; Postgres would too once the connection went).
    fn remove_object(&mut self, name: &str) -> Option<Object<E>> {
        self.ticks.remove(name);
        let o = self.objects.remove(name)?;
        for &h in &o.pg {
            self.pg_close(h);
        }
        if let Some(m) = &o.many {
            self.many_forget(m);
        }
        self.anchor(name);
        Some(o)
    }

    /// Close a database handle: its connection is reset and goes back.
    fn pg_close(&mut self, h: u64) {
        if h & FETCH != 0 {
            return self.fetch_close(h);
        }
        let Some((obj, _)) = self.pg_of.remove(&h) else { return };
        if let Some(n) = obj {
            if let Some(o) = self.objects.get_mut(&n) {
                o.pg.retain(|&x| x != h);
            }
            self.anchor(&n);
        }
        let _ = self.up(Up::DbClose(h));
    }

    /// A cell waits on a database call: hand it to the pool and park the
    /// cell (paused, no CPU) until the answer is back. `interp`: it paused at
    /// a host call (the interpreter); else on its fiber (compiled).
    fn park(&mut self, t: Task<E>, op: crate::host::DbOp, interp: bool) {
        self.wait_for(Waiter::Here(Box::new(t), interp), op)
    }

    /// A waiter's request, process, and object, if it's still there.
    fn of<'t>(&'t self, w: &'t Waiter<E>) -> Option<(Origin, usize, Option<&'t String>, &'t Vec<u64>)> {
        match w {
            Waiter::Here(t, _) => Some((t.origin, t.cell.proc, t.obj.as_ref(), &t.pg)),
            Waiter::Job(id) => self.jobs.get(id).map(|j| (j.origin, j.proc, None, &j.pg)),
        }
    }

    fn wait_for(&mut self, w: Waiter<E>, op: crate::host::DbOp) {
        use crate::host::DbOp;
        if matches!(op, DbOp::BodyRead(_) | DbOp::AnswerStart(_) | DbOp::AnswerWrite(_)) {
            return self.flow_op(w, op);
        }
        if let DbOp::Stream(h, op) = op {
            return self.fetch_op(w, h, op);
        }
        let Some((_, proc, obj, pg)) = self.of(&w) else { return };
        // A call to another process: nothing to do with the database.
        if let DbOp::Call(msg) = op {
            self.next_park += 1;
            let park = self.next_park;
            self.parked.insert(park, w);
            let _ = self.up(Up::Call { to: Some(CallTo::Park(park)), from: proc, msg });
            return;
        }
        let fail = |m: String| json_err(&m);
        // May this cell use handle `h`? Its object's, or its request's.
        let owns = |h: u64| match obj {
            Some(n) => self.objects.get(n).is_some_and(|o| o.pg.contains(&h)),
            None => pg.contains(&h),
        };
        let ask = match op {
            DbOp::Call(_) | DbOp::Stream(..) | DbOp::BodyRead(_) | DbOp::AnswerStart(_) | DbOp::AnswerWrite(_) => unreachable!("handled above"),
            DbOp::Open(_) if obj.is_some_and(|n| self.sessions.contains_key(n)) => {
                return self.db_resume(w, 0, fail("pg_open: a socket process uses pooled queries (pg_query with no handle)".into()));
            }
            DbOp::Fetch(req) => DbAsk::Fetch(req),
            DbOp::Open(req) => DbAsk::Open(req),
            DbOp::Query(0, req) => DbAsk::Query(req),
            DbOp::Query(h, req) => {
                if !owns(h) {
                    return self.db_resume(w, 0, fail(format!("pg_query: no such handle {h}")));
                }
                if let Some(o) = self.pg_of.get(&h).and_then(|(n, _)| n.clone()).and_then(|n| self.objects.get_mut(&n)) {
                    o.pg_used = Instant::now();
                }
                DbAsk::QueryOn(h, req)
            }
            DbOp::Close(h) => {
                let (ok, mut w) = (owns(h), w);
                if ok {
                    self.pg_close(h);
                }
                if let Some(pg) = self.pg_mut(&mut w) {
                    pg.retain(|&x| x != h);
                }
                return self.db_resume(w, (!ok) as u64, vec![]);
            }
        };
        self.next_park += 1;
        let park = self.next_park;
        self.parked.insert(park, w);
        self.db_up(CallTo::Park(park), proc, ask);
    }

    /// Its object was dropped while it ran, and may be here again, restored:
    /// another database, which this one has no part in.
    fn outlived(&self, t: &Task<E>) -> bool {
        let Some(name) = t.obj.as_ref().filter(|_| !self.app.procs[t.cell.proc].socket) else { return false };
        self.objects.get(name).is_none_or(|o| !std::ptr::eq(Arc::as_ptr(&o.db), t.db.as_ptr()))
    }

    /// The end of such a request: its cell goes, and its transaction with it.
    /// In a fleet the core failed it as it dropped the object.
    fn finish_outlived(&mut self, t: Task<E>) -> Option<(Reply, Vec<WsOut>)> {
        if let Origin::Fleet(_) = t.origin {
            return None;
        }
        // Still due, if it was an alarm: storage says so when it's looked at.
        if let Some(name) = &t.obj {
            self.again(name, t.origin);
        }
        let reply = Reply::new(500, "{\"error\":\"storage\"}");
        for origin in t.more {
            let _ = self.answer(origin, reply.clone());
        }
        Some((reply, vec![]))
    }

    /// The handles a waiter's request opened.
    fn pg_mut<'t>(&'t mut self, w: &'t mut Waiter<E>) -> Option<&'t mut Vec<u64>> {
        match w {
            Waiter::Here(t, _) => Some(&mut t.pg),
            Waiter::Job(id) => self.jobs.get_mut(id).map(|j| &mut j.pg),
        }
    }

    /// A database call is back: hand the answer to its cell, and run it again.
    fn db_done(&mut self, park: u64, done: Back) {
        // (A job may have been stopped meanwhile.)
        let w = self.parked.remove(&park).filter(|w| self.of(w).is_some());
        let Some(mut w) = w else {
            if let Back::Handle(h, _) = done {
                let _ = self.up(Up::DbClose(h));
            }
            return;
        };
        let gone = match &w {
            Waiter::Here(t, _) => self.outlived(t),
            Waiter::Job(_) => false,
        };
        let (value, out) = match done {
            Back::Answer(a) => (a.len() as u64, a),
            Back::Failed(e) => (0, json_err(&e)),
            Back::Handle(h, _) if gone => {
                let _ = self.up(Up::DbClose(h));
                (0, json_err("the object is gone"))
            }
            Back::Handle(h, idle) => {
                let obj = self.of(&w).and_then(|(_, _, obj, _)| obj.cloned());
                self.pg_of.insert(h, (obj.clone(), idle));
                match &obj {
                    Some(n) => {
                        if let Some(o) = self.objects.get_mut(n) {
                            o.pg.push(h);
                            o.pg_used = Instant::now();
                        }
                        self.anchor(n);
                    }
                    None => {
                        if let Some(pg) = self.pg_mut(&mut w) {
                            pg.push(h);
                        }
                    }
                }
                (h, vec![])
            }
        };
        self.db_resume(w, value, out);
    }

    /// A stream call of a request's cell. It waits in its `Flow` until
    /// `flow_go` finds it can be done.
    fn flow_op(&mut self, w: Waiter<E>, op: crate::host::DbOp) {
        use crate::host::DbOp;
        let token = match self.of(&w) {
            Some((Origin::Token(k), _, None, _)) => k,
            _ => return self.db_resume(w, GONE, vec![]),
        };
        let want = match op {
            DbOp::BodyRead(cap) => Want::Read(cap),
            DbOp::AnswerWrite(b) => Want::Write(b),
            DbOp::AnswerStart(head) => {
                let ok = self.flow_start(token, head);
                return self.db_resume(w, if ok { 0 } else { GONE }, vec![]);
            }
            _ => return self.db_resume(w, GONE, vec![]),
        };
        self.flow_want(Some(token), FlowTo::Cell(w), want);
    }

    /// A paused cell's call on a streaming fetch: `h` must be its request's.
    fn fetch_op(&mut self, mut w: Waiter<E>, h: u64, op: FetchOp) {
        let Some((origin, proc, obj, pg)) = self.of(&w) else { return };
        let (own, may) = (pg.contains(&h), obj.is_none() && pg.len() < MAX_FETCHES);
        let by = if let Origin::Token(k) = origin { Some(k) } else { None };
        let want = match op {
            FetchOp::Open(_) if !may => return self.db_resume(w, 0, vec![]),
            FetchOp::Open(_) => {
                let h = fetch_id();
                if let Some(pg) = self.pg_mut(&mut w) {
                    pg.push(h);
                }
                self.fetch_do(by, proc, h, op);
                return self.db_resume(w, h ^ FETCH, vec![]);
            }
            FetchOp::PipeBody | FetchOp::PipeAnswer => {
                let ok = by.is_some_and(|k| self.fetch_pipe(k, own.then_some(h), op == FetchOp::PipeBody));
                return self.db_resume(w, if ok { 0 } else { GONE }, vec![]);
            }
            FetchOp::End | FetchOp::Close => {
                if let (Some(pg), FetchOp::Close) = (self.pg_mut(&mut w), &op) {
                    pg.retain(|&x| x != h);
                }
                if own {
                    self.fetch_do(by, proc, h, op);
                }
                return self.db_resume(w, if own { 0 } else { GONE }, vec![]);
            }
            FetchOp::Write(b) => Want::Write(b),
            FetchOp::Answer => Want::Head,
            FetchOp::Read(cap) => Want::Read(cap),
        };
        // It can't write while it waits for the answer, so that was all.
        if own && !matches!(want, Want::Write(_)) {
            self.fetch_do(by, proc, h, FetchOp::End);
        }
        // It waits with the parked, where a stop finds it.
        self.next_park += 1;
        let park = self.next_park;
        self.parked.insert(park, w);
        self.flow_want(own.then_some(h), FlowTo::Ev(CallTo::Park(park)), want);
    }

    /// An event cell's, for request `req`.
    fn ev_fetch(&mut self, i: usize, req: u64, to: Option<CallTo>, h: u64, op: FetchOp) {
        let Some(e) = self.ev[i].as_mut() else { return };
        let proc = e.proc;
        let Some(q) = e.reqs.get_mut(&req) else { return };
        let own = q.handles.contains(&h);
        let by = if let Origin::Token(k) = q.origin { Some(k) } else { None };
        let want = match op {
            FetchOp::Write(b) => Want::Write(b),
            FetchOp::Answer => Want::Head,
            FetchOp::Read(cap) => Want::Read(cap),
            FetchOp::PipeBody | FetchOp::PipeAnswer => {
                if let Some(k) = by {
                    self.fetch_pipe(k, own.then_some(h), op == FetchOp::PipeBody);
                }
                return;
            }
            op => {
                match op {
                    FetchOp::Open(_) if q.handles.len() < MAX_FETCHES => q.handles.push(h),
                    FetchOp::Close if own => q.handles.retain(|&x| x != h),
                    FetchOp::End if own => {}
                    _ => return,
                }
                return self.fetch_do(by, proc, h, op);
            }
        };
        if let Some(to) = to {
            self.flow_want(own.then_some(h), FlowTo::Ev(to), want);
        }
    }

    /// What doesn't wait: a fetch opens, its request's body is all written,
    /// or it's done with.
    fn fetch_do(&mut self, by: Option<u64>, proc: usize, h: u64, op: FetchOp) {
        match op {
            FetchOp::Open(msg) => {
                // (Its client may have left already.)
                let gone = by.is_some_and(|t| self.cancelled.contains(&t));
                self.flows.insert(h, Flow { gone, ..Flow::new(Some(by)) });
                if gone {
                    return;
                }
                let _ = self.up(Up::FetchOpen { token: h, by, proc, msg });
            }
            FetchOp::End => {
                // (What's piped to it has an end of its own.)
                if let Some(x) = self.flows.get_mut(&h).filter(|f| f.from.is_none()).and_then(|f| f.fetch.as_mut()) {
                    x.ended = true;
                }
                self.flow_go(h);
            }
            _ => self.fetch_close(h),
        }
    }

    /// A fetch and its request's client are joined, one way: the rest of what
    /// the one sends is the rest of what the other gets, and so is its end.
    /// False: they can't be, and what was to get the rest breaks off.
    fn fetch_pipe(&mut self, client: u64, h: Option<u64>, body: bool) -> bool {
        let (src, dst) = if body { (Some(client), h) } else { (h, Some(client)) };
        let from = src.filter(|k| self.flows.get(k).is_some_and(|f| !f.gone && f.to.is_none() && f.read.is_none()));
        let Some((dst, f)) = dst.and_then(|k| Some((k, self.flows.get_mut(&k)?))) else { return false };
        let ready = f.started && !f.gone && !f.cut && f.from.is_none() && f.write.is_none() && !f.fetch.as_ref().is_some_and(|x| x.ended);
        let Some(src) = from.filter(|_| ready) else {
            f.cut = true;
            if let Some(x) = &mut f.fetch {
                x.ended = true;
            }
            self.flow_go(dst);
            return false;
        };
        f.from = Some(src);
        self.flows.get_mut(&src).unwrap().to = Some(dst);
        self.pump(src);
        true
    }

    /// What has come for `src` goes on to the stream it's piped to, as far as
    /// there's room there.
    fn pump(&mut self, src: u64) {
        loop {
            let Some(dst) = self.flows.get(&src).and_then(|f| f.to) else { return };
            let [Some(f), Some(t)] = self.flows.get_disjoint_mut([&src, &dst]) else { return };
            if t.gone || t.cut || t.fetch.as_ref().is_some_and(|x| x.shut || x.ended) {
                return; // it takes no more
            }
            let end = match f.rx.read(t.tx.room()) {
                _ if f.gone => stream::End::Cut,
                stream::Got::Bytes(b, _) if b.is_empty() => return,
                stream::Got::Bytes(bytes, n) => {
                    t.tx.take(bytes.len());
                    if n > 0 {
                        self.ups.push_back(Up::BodyMore { token: src, n });
                    }
                    self.ups.push_back(Up::AnswerBytes { token: dst, bytes });
                    continue;
                }
                stream::Got::Wait => return,
                stream::Got::End(e) => e,
            };
            t.cut = end == stream::End::Cut;
            if let Some(x) = &mut t.fetch {
                x.ended = true;
                return self.flow_go(dst);
            }
            // The answer is over once its cell is, too.
            if t.done {
                self.pipe_over(dst, end);
            }
            return;
        }
    }

    /// An answer that went on without its cell is over.
    fn pipe_over(&mut self, client: u64, end: stream::End) {
        self.cancelled.remove(&client);
        let Some(f) = self.flows.remove(&client) else { return };
        let _ = self.up(Up::AnswerEnd { token: client, end });
        for h in f.from.into_iter().chain(f.to) {
            self.fetch_close(h);
        }
    }

    /// A fetch is done with, wherever it is: the node stops it. But not while
    /// its answer goes to the client by itself.
    fn fetch_close(&mut self, h: u64) {
        let client = self.flows.get(&h).and_then(|f| f.to).and_then(|k| self.flows.get(&k));
        if client.is_some_and(|c| c.started && !c.cut && !c.gone) {
            return;
        }
        let Some(mut f) = self.flows.remove(&h) else { return };
        // (Its client left: it's stopped already.)
        if !f.gone {
            let _ = self.up(Up::FetchClose(h));
        }
        if let Some(to) = f.fetch.as_mut().and_then(|x| x.asks.take()) {
            self.flow_tell(to, Went::Head(NO_FETCH.into()));
        }
        for to in f.read.map(|r| r.0).into_iter().chain(f.write.map(|w| w.0)) {
            self.flow_tell(to, Went::Gone);
        }
    }

    /// A stream's answer begins. False: there's no stream, or nobody there.
    fn flow_start(&mut self, token: u64, head: Vec<u8>) -> bool {
        let Some(f) = self.flows.get_mut(&token).filter(|f| !f.started && !f.gone) else { return false };
        f.started = true;
        let mut reply = Reply::from_cell(head);
        reply.body.clear();
        let _ = self.up(Up::AnswerStart { token, reply });
        true
    }

    /// `to` waits for `want`, until `flow_go` finds it can be done.
    fn flow_want(&mut self, token: Option<u64>, to: FlowTo<E>, want: Want) {
        let flow = token.and_then(|k| Some((k, self.flows.get_mut(&k)?)));
        let k = match (flow, want) {
            (Some((k, f)), Want::Read(cap)) if cap > 0 && f.read.is_none() && f.to.is_none() => {
                f.read = Some((to, cap));
                k
            }
            (Some((k, f)), Want::Head) if f.fetch.as_ref().is_some_and(|x| x.asks.is_none()) => {
                f.fetch.as_mut().unwrap().asks = Some(to);
                k
            }
            (_, Want::Head) => return self.flow_tell(to, Went::Head(NO_FETCH.into())),
            (Some((k, f)), Want::Write(b)) if f.started && !f.cut && f.write.is_none() && f.from.is_none() && !f.fetch.as_ref().is_some_and(|x| x.ended) => {
                f.write = Some((to, b, 0));
                k
            }
            // Not a stream's (no `stream_mb`, or a `call`), or called out of
            // order.
            _ => return self.flow_tell(to, Went::Gone),
        };
        self.flow_go(k);
    }

    /// Something changed for a stream: what's waited for and can be done
    /// now is done.
    fn flow_go(&mut self, token: u64) {
        let Some(f) = self.flows.get_mut(&token) else { return };
        // Nobody else would end it.
        if f.done && (f.cut || f.gone) {
            return self.pipe_over(token, stream::End::Cut);
        }
        let (mut ups, mut told) = (vec![], vec![]);
        if let Some((to, cap)) = f.read.take() {
            match f.rx.read(cap) {
                _ if f.gone => told.push((to, Went::Gone)),
                stream::Got::Bytes(b, n) => {
                    if n > 0 {
                        ups.push(Up::BodyMore { token, n });
                    }
                    told.push((to, Went::Read(b)));
                }
                stream::Got::Wait => f.read = Some((to, cap)),
                stream::Got::End(e) => told.push((to, if e == stream::End::Whole { Went::End } else { Went::Gone })),
            }
        }
        if let Some((to, b, sent)) = f.write.take() {
            let gone = f.gone || f.fetch.as_ref().is_some_and(|x| x.shut);
            let n = if gone { 0 } else { f.tx.take(b.len() - sent) };
            if n > 0 {
                ups.push(Up::AnswerBytes { token, bytes: b[sent..sent + n].to_vec() });
            }
            if gone {
                told.push((to, Went::Gone));
            } else if sent + n == b.len() {
                told.push((to, Went::Wrote(b.len())));
            } else {
                f.write = Some((to, b, sent + n));
            }
        }
        if let Some(x) = &mut f.fetch {
            if x.ended && !x.shut && !f.gone && f.write.is_none() {
                x.shut = true;
                ups.push(Up::AnswerEnd { token, end: if f.cut { stream::End::Cut } else { stream::End::Whole } });
            }
            if x.head.is_none() && f.gone {
                x.head = Some(CLIENT_GONE.into());
            }
            if let (Some(head), Some(to)) = (&x.head, x.asks.take_if(|_| x.head.is_some())) {
                told.push((to, Went::Head(head.clone())));
            }
        }
        let piped = [f.to.map(|_| token), f.from];
        self.ups.extend(ups);
        for src in piped.into_iter().flatten() {
            self.pump(src);
        }
        for (to, went) in told {
            self.flow_tell(to, went);
        }
    }

    fn flow_tell(&mut self, to: FlowTo<E>, went: Went) {
        match to {
            FlowTo::Ev(CallTo::Park(p)) => {
                if let Some(w) = self.parked.remove(&p).filter(|w| self.of(w).is_some()) {
                    self.flow_tell(FlowTo::Cell(w), went);
                }
            }
            FlowTo::Cell(w) => {
                let (value, out) = match went {
                    Went::Read(b) | Went::Head(b) => (b.len() as u64, b),
                    Went::Wrote(n) => (n as u64, vec![]),
                    Went::End => (0, vec![]),
                    Went::Gone => (GONE, vec![]),
                };
                self.db_resume(w, value, out);
            }
            FlowTo::Ev(to) => self.defer(to, match went {
                Went::Head(b) => b,
                Went::Read(b) => [&[0], &b[..]].concat(),
                Went::Wrote(_) => vec![0],
                Went::End => vec![1],
                Went::Gone => vec![GONE_EV],
            }),
        }
    }

    /// A stream's answer won't be whole.
    fn flow_cut(&mut self, token: u64) {
        if let Some(f) = self.flows.get_mut(&token) {
            f.cut = true;
            self.flow_go(token);
        }
    }

    fn flow_crashed(&mut self, origin: Origin) {
        if let Origin::Token(k) = origin {
            self.flow_cut(k);
        }
    }

    /// An event cell cancelled `ticket`. A read takes nothing, so its bytes
    /// are the next one's. The rest of a write never goes.
    fn flow_forget(&mut self, token: u64, ticket: CallTo) {
        let Some(f) = self.flows.get_mut(&token) else { return };
        if matches!(f.read, Some((FlowTo::Ev(t), _)) if t == ticket) {
            f.read = None;
        }
        if matches!(f.write, Some((FlowTo::Ev(t), ..)) if t == ticket) {
            (f.write, f.cut) = (None, true);
        }
        if let Some(x) = &mut f.fetch {
            x.asks.take_if(|a| matches!(a, FlowTo::Ev(t) if *t == ticket));
        }
    }

    /// The node's word on a stream. One that's done already is nothing.
    fn flow_down(&mut self, token: u64, tell: impl FnOnce(&mut Flow<E>) -> Result<(), stream::Broken>) {
        let Some(f) = self.flows.get_mut(&token) else { return };
        if let Err(e) = tell(f) {
            eprintln!("combd     bug: the node's side of a stream: {}", e.0);
            f.gone = true;
        }
        self.flow_go(token);
    }

    fn db_resume(&mut self, w: Waiter<E>, value: u64, out: Vec<u8>) {
        match w {
            Waiter::Here(mut t, interp) => {
                t.cell.answer(interp, value, out);
                self.tasks.push_back(*t);
            }
            Waiter::Job(id) => {
                if let Some(j) = self.jobs.get(&id) {
                    let _ = j.answers.send((value, out));
                }
            }
        }
    }

    /// A request for a CPU worker: in line for a thread.
    fn job_start(&mut self, origin: Origin, proc: usize, req: CellReq, cfg: crate::app::CpuCfg) -> std::io::Result<()> {
        if self.cpu.threads == 0 {
            return self.answer(origin, Reply::new(503, "{\"error\":\"no CPU threads on this node (COMBD_CPU_THREADS)\"}"));
        }
        self.next_job += 1;
        let (id, gone) = (self.next_job, Arc::<std::sync::atomic::AtomicBool>::default());
        let (answers, rx) = channel();
        let org = self.app.tenants[self.app.procs[proc].tenant].org.clone();
        let ask = cpu::Ask { back: self.me, id, org, proc, app: self.app.clone(), code: self.code.clone(), environ: self.environ_for(proc), req, gone: gone.clone(), answers: rx };
        if !self.cpu.push(ask, cfg.queue) {
            self.overloaded(origin);
            return Ok(());
        }
        self.jobs.insert(id, Job { origin, proc, pg: vec![], gone, answers });
        Ok(())
    }

    /// Word from a job's thread.
    fn job_said(&mut self, say: cpu::Say) -> std::io::Result<()> {
        let (id, answer, said, out, ns) = match say {
            cpu::Say::Op { id, op } => {
                self.wait_for(Waiter::Job(id), op);
                return Ok(());
            }
            cpu::Say::Done { id, answer, said, out, ns } => (id, answer, said, out, ns),
        };
        let Some(j) = self.jobs.remove(&id) else { return Ok(()) };
        self.cells.stats.cpu_jobs.fetch_add(1, Relaxed);
        self.ran_for(j.proc, ns, 1);
        for h in j.pg {
            self.pg_close(h);
        }
        let reply = match answer {
            Ok(a) => {
                for m in out {
                    if let WsOut::Message(msg) = m {
                        let _ = self.up(Up::Call { to: None, from: j.proc, msg });
                    }
                }
                Reply::from_cell(a)
            }
            Err(why) => {
                eprintln!("a CPU worker's job failed: {why}{said}");
                self.flow_crashed(j.origin);
                Reply::new(500, format!("{{\"error\":{why:?}}}"))
            }
        };
        self.answer(j.origin, reply)
    }

    /// Nobody waits for request `token` any more: if it's a CPU worker's, it
    /// leaves the line, or stops.
    fn job_stop(&mut self, token: u64) {
        let Some((&id, j)) = self.jobs.iter_mut().find(|(_, j)| matches!(j.origin, Origin::Token(t) if t == token)) else { return };
        j.gone.store(true, Relaxed);
        // No more answers: that ends a wait.
        j.answers = channel().0;
        if self.cpu.forget(self.me, id) {
            self.jobs.remove(&id);
            let _ = self.answer(Origin::Token(token), Reply::new(499, ""));
        }
    }

    /// Their callers gave up on these, and asked for them to stop then. One
    /// that waits its turn never runs. One at work ends as in a crash: its
    /// cell goes, and what it wrote in its transaction. One of many in a
    /// cell (`ev`, `many`) goes alone, where it waits: nothing more comes
    /// for it, and what its earlier stretches committed stays. A batch is
    /// one transaction, so it goes only if they all do.
    fn stop(&mut self, all: Vec<(Origin, String)>) {
        for (origin, name) in &all {
            if let Origin::Token(t) = origin {
                // Still waiting for its object or session: skipped there.
                // (Else its answer takes it off again.)
                self.cancelled.insert(*t);
                self.job_stop(*t);
            } else if let Some(o) = self.objects.get_mut(name) {
                if let Some(i) = o.waiting.iter().position(|(o, _)| o == origin) {
                    o.waiting.remove(i);
                    self.refuse(name, *origin, stopped());
                }
            }
        }
        let all: HashSet<Origin> = all.into_iter().map(|(o, _)| o).collect();
        let its = |t: &Task<E>| t.ev.is_none() && std::iter::once(&t.origin).chain(&t.more).all(|o| all.contains(o));
        let here = |w: &Waiter<E>| matches!(w, Waiter::Here(t, _) if its(t));
        let (mut gone, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.tasks).into_iter().partition(its);
        self.tasks = kept;
        let parked: Vec<u64> = self.parked.iter().filter(|(_, w)| here(w)).map(|(&k, _)| k).collect();
        gone.extend(parked.into_iter().filter_map(|k| if let Some(Waiter::Here(t, _)) = self.parked.remove(&k) { Some(*t) } else { None }));
        for t in gone {
            let (origin, name) = (t.origin, t.obj.clone());
            if let Some((reply, ws)) = self.finish_task(t, Err("stopped: its caller's time ran out".into())) {
                let _ = self.release(name.as_deref(), origin, reply, ws);
            }
        }
        let mut any = false;
        for q in self.ev.iter_mut().flatten().flat_map(|i| i.reqs.values_mut()).filter(|q| all.contains(&q.origin)) {
            (q.stopped, any) = (true, true);
        }
        if any {
            self.ev_tick();
        }
        if self.many_stop(&all) {
            self.many_late();
        }
    }

    /// A request committed: its handshake joined the socket list, and the
    /// gone sockets it took off are done with.
    fn sockets_committed(&mut self, name: &str, joined: Option<u64>, dropped: &[u64]) {
        let Some(socks) = self.objects.get_mut(name).and_then(|o| o.socks.as_mut()) else { return };
        socks.extend(joined);
        for id in dropped {
            socks.remove(id);
        }
        let socks = socks.clone();
        if let Some(g) = self.ws_gone.get_mut(name) {
            g.retain(|id| socks.contains(id));
            if g.is_empty() {
                self.ws_gone.remove(name);
            }
        }
    }

    /// The cells' side of the line (`line.rs`): what the node tells them.
    fn on_down(&mut self, m: Down) {
        if let Down::Back { to, .. } = &m {
            self.fetching.remove(to);
        }
        match m {
            Down::SockOpen(sock) => {
                self.socks_open.insert(sock);
            }
            Down::SockGone(sock) => {
                self.socks_open.remove(&sock);
            }
            Down::SockLost { name, sock } => self.socket_lost(&name, sock),
            // Closed by the object: it hears nothing back, and the socket
            // leaves its list with the next request.
            Down::SockClosed { name, sock } => {
                self.ws_gone.entry(name).or_default().insert(sock);
            }
            Down::Back { to: CallTo::Park(park), back } => self.db_done(park, back),
            Down::Back { to: CallTo::Ev(i, gen, ticket), back } => self.ev_done(i, gen, ticket, back),
            Down::Body { token, bytes } => self.flow_down(token, |f| f.rx.came(&bytes)),
            Down::BodyEnd { token, end } => self.flow_down(token, |f| {
                // A fetch that's over takes no more of its request either.
                if let Some(x) = &mut f.fetch {
                    x.shut = true;
                }
                f.rx.ended(end)
            }),
            Down::Fetched { token, head } => self.flow_down(token, |f| {
                if let Some(x) = &mut f.fetch {
                    x.head = Some(head);
                }
                Ok(())
            }),
            Down::AnswerMore { token, n } => self.flow_down(token, |f| f.tx.more(n)),
            Down::Cancel(t) => {
                self.cancelled.insert(t);
                self.job_stop(t);
                self.flow_down(t, |f| {
                    // What it hasn't read goes now, not when it next asks.
                    (f.gone, f.rx) = (true, stream::Rx::default());
                    Ok(())
                });
                // And its fetches stop, those that stream. (A whole one goes
                // on, as the request itself does: it may be a payment.)
                let its: Vec<u64> = self.flows.iter().filter(|(_, f)| f.fetch.as_ref().is_some_and(|x| x.by == Some(t))).map(|(&k, _)| k).collect();
                for k in its {
                    let _ = self.up(Up::FetchClose(k));
                    self.flow_down(k, |f| {
                        (f.gone, f.rx) = (true, stream::Rx::default());
                        Ok(())
                    });
                }
            }
            Down::Stop(all) => self.stop(all),
            Down::Seal { name, act, image } => self.seal(name, act, image),
            Down::Restore { name, act, segs, image } => self.restore(name, act, segs, image),
            Down::Drop { name } => self.drop_object(&name),
            Down::Health { pressure, disk_low } => (self.pressure, self.disk_low) = (pressure, disk_low),
            Down::Run { origin, name, req, new } => {
                if session_sock(&name).is_some() && self.app.proc_of(&name).is_none_or(|p| p.socket) {
                    self.session_submit(origin, name, req);
                } else {
                    self.arrive(origin, name, req, new);
                }
            }
            Down::Left { name, bytes } => {
                if let Some(o) = self.objects.get_mut(&name) {
                    o.unproven = o.unproven.saturating_sub(bytes);
                    self.next_waiting(&name);
                }
            }
            Down::Stats => {
                let (waiting, running) = self.cpu.load();
                self.cells.stats.cpu_waiting.store(waiting, Relaxed);
                self.cells.stats.cpu_running.store(running, Relaxed);
                let _ = self.up(Up::Stats(self.cells.stats.counts()));
            }
            Down::Deploy(d) => {
                if let Err(e) = self.deploy(d) {
                    eprintln!("combd     a deploy's first cells: {e}");
                }
            }
            Down::Worker { origin, proc, .. } if proc >= self.app.procs.len() => {
                let _ = self.answer(origin, Reply::new(500, "{\"error\":\"not deployed here\"}"));
            }
            Down::Session { proc, .. } if proc >= self.app.procs.len() => {}
            Down::Worker { origin, proc, req, stream } => {
                if let Err(e) = self.run_worker(origin, proc, req, stream) {
                    eprintln!("can't start a cell: {e}");
                    let _ = self.answer(origin, Reply::new(500, "{\"error\":\"can't start a cell\"}"));
                }
            }
            Down::Session { name, sock, proc } => {
                self.sessions.insert(name, Session { sock, proc, cell: None, frozen: None, state: None, busy: false, running: String::new(), waiting: VecDeque::new(), last_used: Instant::now(), ready: false });
                self.cells.stats.sessions_live.fetch_add(1, Relaxed);
            }
        }
    }

    /// A socket in an object's list is gone without a close: tell the
    /// object once (1006), wherever it runs.
    fn socket_lost(&mut self, name: &str, id: u64) {
        // A session ends with its socket: nothing to tell.
        if session_sock(name).is_some() {
            return;
        }
        // ponytail: forgotten wholesale past 64K, not per socket; a socket
        // lost after that may be told of twice (a second close: harmless).
        if self.ws_lost.len() >= 1 << 16 {
            self.ws_lost.clear();
        }
        if self.ws_gone.get(name).is_some_and(|g| g.contains(&id)) || !self.ws_lost.insert(id) {
            return;
        }
        let _ = self.up(Up::Submit { from: Asked::Lost, name: name.to_string(), req: format!("do WSCLOSE /{id} 1006").into() });
    }

    /// An event for a session: now, or after the ones ahead of it. One
    /// that's gone gets 410; only a socket starts one.
    fn session_submit(&mut self, origin: Origin, name: String, req: CellReq) {
        if self.app.object_proc(&name).is_none() {
            self.remove_session(&name); // its app's gone
        }
        let Some(s) = self.sessions.get_mut(&name) else {
            let _ = self.answer(origin, Reply::new(410, "{\"error\":\"that session is gone\"}"));
            return;
        };
        // `on_close = "drop"`: the socket's gone, so the session is, unwoken.
        // Everyone leaving at once (a deploy, a network blip) is then cheap.
        if req.starts_with("do WSCLOSE ") && !self.app.procs[s.proc].wake_on_close {
            self.remove_session(&name);
            let _ = self.answer(origin, Reply::new(200, "{}"));
            return;
        }
        // Behind (sessions waiting to wake): a short mailbox, so 40,000 of
        // them can't hold a node's memory in queued messages.
        let mailbox = if self.ready.is_empty() { self.app.procs[s.proc].mailbox } else { self.app.procs[s.proc].mailbox.min(BEHIND_MAILBOX) };
        if s.waiting.len() >= mailbox && !req.starts_with("do WSCLOSE ") {
            return self.overloaded(origin);
        }
        s.waiting.push_back((origin, req));
        self.session_next(&name);
    }

    /// Start a session's next event. A hibernating one wakes first, with
    /// what it kept (`do WAKE / <len>`, the bytes by `ws_msg`).
    fn session_next(&mut self, name: &str) {
        loop {
            let Some(s) = self.sessions.get_mut(name) else { return };
            if s.busy {
                return;
            }
            // Asleep, with work: it wakes only if there's room for one more
            // cell at work; else it waits its turn (`wake_ready`).
            if s.cell.is_none() && (s.frozen.is_some() || s.state.is_some()) && !s.waiting.is_empty() && self.tasks.len() + self.parked.len() >= self.set.max_awake {
                if !s.ready {
                    s.ready = true;
                    self.ready.push_back(name.to_string());
                    self.cells.stats.sessions_ready.fetch_add(1, Relaxed);
                    self.cells.stats.sessions_waited.fetch_add(1, Relaxed);
                    self.note_behind();
                }
                return;
            }
            let Some((origin, req)) = s.waiting.pop_front() else { return };
            if matches!(origin, Origin::Token(t) if self.cancelled.contains(&t)) {
                let _ = self.answer(origin, stopped());
                continue;
            }
            let (origin, req, ws_in) = if req.0 == HIBERNATE.as_bytes() {
                if s.cell.is_none() || !s.waiting.is_empty() {
                    continue; // asleep already, or more to do first
                }
                (origin, req, vec![])
            } else if let Some(frozen) = s.frozen.take() {
                // Frozen by the host: the same cell again, where it was.
                self.cells.stats.sessions_hibernated.fetch_sub(1, Relaxed);
                self.cells.stats.sessions_woken.fetch_add(1, Relaxed);
                let proc = s.proc;
                match thawed(self.eng, &self.app, &self.code, proc, &self.environ_for(proc), &frozen) {
                    Ok(cell) => {
                        self.sessions.get_mut(name).unwrap().cell = Some(cell);
                        (origin, req, vec![])
                    }
                    Err(e) => {
                        eprintln!("session {name:?}: can't thaw: {e}");
                        let _ = self.answer(origin, Reply::new(500, "{\"error\":\"the session was lost\"}"));
                        let sock = self.sessions.get(name).map(|s| s.sock);
                        self.remove_session(name);
                        if let Some(sock) = sock {
                            let _ = self.up(Up::Ws { name: name.to_string(), out: vec![WsOut::Close(sock, 1011)] });
                        }
                        return;
                    }
                }
            } else if let Some(state) = s.state.take() {
                s.waiting.push_front((origin, req));
                self.cells.stats.sessions_hibernated.fetch_sub(1, Relaxed);
                self.cells.stats.sessions_woken.fetch_add(1, Relaxed);
                (Origin::Discard, format!("do WAKE / {}", state.len()).into(), state)
            } else {
                (origin, req, vec![])
            };
            if let Err(reply) = self.run_session(name, origin, req, ws_in) {
                // Let it crash: the session goes, and so does its socket.
                let _ = self.answer(origin, reply);
                let sock = self.sessions.get(name).map(|s| s.sock);
                self.remove_session(name);
                if let Some(sock) = sock {
                    let _ = self.up(Up::Ws { name: name.to_string(), out: vec![WsOut::Close(sock, 1011)] });
                }
                return;
            }
            return;
        }
    }

    /// Begin one event on a session: its warm cell, or a fresh one.
    fn run_session(&mut self, name: &str, origin: Origin, mut req: CellReq, mut ws_in: Vec<u8>) -> Result<(), Reply> {
        let (eng, app, code) = (self.eng, self.app.clone(), self.code.clone());
        let Some(proc) = app.object_proc(name) else { return Err(gone_reply()) };
        if let Some(rest) = req.after("do WSBIN ") {
            let (sock, b64) = rest.split_once(' ').unwrap_or((rest, ""));
            ws_in = crate::ws::unbase64(b64).unwrap_or_default();
            req = format!("do WSBIN {sock} {}", ws_in.len()).into();
        }
        let environ = self.environ_for(proc);
        let s = self.sessions.get_mut(name).unwrap();
        let open = self.socks_open.contains(&s.sock);
        let mut cell = match s.cell.take() {
            Some(c) => c,
            None => fresh(eng, &app, &code, proc, &environ).map_err(|e| Reply::new(500, format!("{{\"error\":{:?}}}", e.to_string())))?,
        };
        cell.host().ws_ids = if open { vec![s.sock] } else { vec![] };
        cell.host().ws_out.clear();
        cell.host().out.clear();
        cell.host().ws_in = ws_in;
        let req = as_taken(&mut cell.vm, req);
        if let Err(trap) = crate::start(&mut cell.vm, &req, &mut cell.st) {
            crashed(&mut cell, |_| format!("session {name:?} trapped starting an event: {trap}"));
            return Err(Reply::new(500, ""));
        }
        s.busy = true;
        s.last_used = Instant::now();
        s.running = req.method().to_string();
        self.tasks.push_back(Task { origin, cell, obj: Some(name.to_string()), db: Default::default(), ws_open: None, ws_drop: vec![], pg: vec![], ev: None, more: vec![] });
        Ok(())
    }

    /// A session's event is done. No output gate: it has no storage, so its
    /// answer and sends go now. A `HIBERNATE` answered `200 <state>` puts it
    /// to sleep; a crash, a close, or a refused handshake ends it.
    fn session_finish(&mut self, name: &str, mut cell: Cell<E>, answer: Result<Vec<u8>, String>, mut ws: Vec<WsOut>) -> Option<(Reply, Vec<WsOut>)> {
        let p = &self.app.procs[cell.proc];
        let (hibernate, sleep, state_max) = (p.hibernate, p.sleep, p.state_max);
        let s = self.sessions.get_mut(name)?;
        s.busy = false;
        s.last_used = Instant::now();
        let method = std::mem::take(&mut s.running);
        let (reply, ok) = match answer {
            Ok(a) => (Reply::from_cell(a), true),
            Err(trap) => {
                crashed(&mut cell, |c| format!("session {name:?} trapped: {trap}{}", said(c)));
                (Reply::new(500, format!("{{\"error\":{trap:?}}}")), false)
            }
        };
        let gone = !ok || method == "WSCLOSE" || (method == "WSOPEN" && reply.status != 101);
        let mut freeze = false;
        if ok && method == "HIBERNATE" && reply.status == 200 && reply.body.len() <= state_max {
            // Its cell goes; what it kept is all that's left.
            s.state = Some(reply.body.clone());
            self.cells.stats.sessions_hibernated.fetch_add(1, Relaxed);
        } else if ok {
            if method == "HIBERNATE" && reply.status == 200 {
                eprintln!("session {name:?}: {} bytes of state is over state_kb, so it stays warm", reply.body.len());
            }
            s.cell = Some(cell);
            // `hibernate_ms = 0`, or memory short: asleep after every event.
            // (A burst of new sockets otherwise keeps a cell awake for each
            // until its idle time, or the next sweep: thousands of them,
            // tens of KB each, past a 1 GB node's limit.)
            let short = self.pressure >= 1;
            if (hibernate.is_zero() || short) && !gone && method != "HIBERNATE" && s.waiting.is_empty() && !self.ticks.contains_key(name) {
                match sleep {
                    Sleep::App => s.waiting.push_back((Origin::Discard, HIBERNATE.into())),
                    Sleep::Auto => freeze = true,
                    Sleep::Off => {}
                }
            }
        }
        if !ok && self.socks_open.contains(&s.sock) {
            ws.push(WsOut::Close(s.sock, 1011));
        }
        if gone {
            self.remove_session(name);
        } else if freeze {
            self.freeze_session(name);
        } else {
            self.session_next(name);
        }
        Some((reply, ws))
    }

    /// The host puts an idle session to sleep: it keeps what the cell
    /// changed (up to `state_kb`), and the cell goes. Too big, or an engine
    /// that can't: it stays warm.
    fn freeze_session(&mut self, name: &str) {
        let max = self.sessions.get(name).map_or(0, |s| self.app.procs[s.proc].state_max);
        let Some(s) = self.sessions.get_mut(name).filter(|s| !s.busy && s.waiting.is_empty()) else { return };
        let Some(cell) = s.cell.take() else { return };
        match cell.vm.freeze() {
            Some(f) if f.len() <= max => {
                s.frozen = Some(f);
                self.cells.stats.sessions_hibernated.fetch_add(1, Relaxed);
            }
            _ => s.cell = Some(cell),
        }
    }

    /// A session ends: what waits for it gets 410.
    fn remove_session(&mut self, name: &str) {
        let Some(s) = self.sessions.remove(name) else { return };
        self.cells.stats.sessions_live.fetch_sub(1, Relaxed);
        if s.state.is_some() || s.frozen.is_some() {
            self.cells.stats.sessions_hibernated.fetch_sub(1, Relaxed);
        }
        self.ticks.remove(name);
        for (origin, _) in s.waiting {
            let _ = self.answer(origin, Reply::new(410, "{\"error\":\"that session is gone\"}"));
        }
    }

    /// A request is done: put its cell back (or drop it after a crash), close
    /// its object's transaction, and say what to answer now. `None`: the
    /// answer is held until an fsync covers it.
    ///
    /// A cell that trapped is never used again. Its memory is half an
    /// operation, and the guard-page AOT tier doesn't promise it's exact
    /// at a trap either (LLVM may drop a store around a load that faults).
    fn finish_task(&mut self, t: Task<E>, answer: Result<Vec<u8>, String>) -> Option<(Reply, Vec<WsOut>)> {
        if self.outlived(&t) {
            return self.finish_outlived(t);
        }
        let Task { mut cell, obj, origin, ws_open, ws_drop, pg, more, .. } = t;
        cell.host().end_line();
        // A batch: an answer each, in order. A count that's off fails them all.
        let (answer, rest) = if more.is_empty() {
            (answer, vec![])
        } else {
            match answer.and_then(|a| unframe(&a, 1 + more.len())) {
                Ok(mut all) => {
                    let first = all.remove(0);
                    (Ok(first), more.into_iter().zip(all.into_iter().map(Ok)).collect())
                }
                Err(e) => (Err(e.clone()), more.into_iter().map(|o| (o, Err(e.clone()))).collect::<Vec<(Origin, Result<Vec<u8>, String>)>>()),
            }
        };
        // A beat the request asked for, if it succeeded.
        if let (Some(ms), Some(name), true) = (cell.host().tick.take(), &obj, answer.is_ok()) {
            self.beat(name, ms);
        }
        // A stateless request's handles end with it; a crash ends an
        // object's (rolling back, releasing its locks).
        for h in pg {
            self.pg_close(h);
        }
        if answer.is_err() {
            if let Some(name) = &obj {
                let hs = self.objects.get(name).map(|o| o.pg.clone()).unwrap_or_default();
                for h in hs {
                    self.pg_close(h);
                }
            }
        }
        // WebSocket sends go out only if the request succeeds, and only
        // after its writes are on disk (with the answer).
        let ws = if answer.is_ok() { std::mem::take(&mut cell.host().ws_out) } else { vec![] };
        cell.host().ws_out.clear();
        let Some(name) = obj else {
            return Some((match answer {
                Ok(a) => {
                    for out in ws {
                        if let WsOut::Message(msg) = out {
                            let _ = self.up(Up::Call { to: None, from: cell.proc, msg });
                        }
                    }
                    // `fresh`: the next request starts from the module's image.
                    if !self.app.procs[cell.proc].retired && !self.app.procs[cell.proc].fresh {
                        self.pools[cell.proc].push((cell, Instant::now()));
                    }
                    Reply::from_cell(a)
                }
                Err(trap) => {
                    // Let it crash: this cell is dropped; the pool makes a fresh one when needed.
                    crashed(&mut cell, |c| format!("cell trapped: {trap}{}", said(c)));
                    self.flow_crashed(origin);
                    Reply::new(500, format!("{{\"error\":{trap:?}}}"))
                }
            }, vec![]));
        };
        // A session's, even if it's gone while this ran (its socket closed,
        // with `on_close = "drop"`): `session_finish` lets that go.
        if self.app.procs[cell.proc].socket {
            return self.session_finish(&name, cell, answer, ws);
        }
        if let Origin::Fleet(req) = origin {
            return self.fleet_finish(name, req, cell, answer, ws, ws_open, ws_drop, rest).map(|r| (r, vec![]));
        }
        let o = self.objects.get_mut(&name).expect("object of a running task");
        o.busy = false;
        o.last_used = Instant::now();
        let fired = std::mem::take(&mut cell.host().alarm_dirty) || matches!(origin, Origin::Alarm { .. });
        let doing = o.doing.take();
        let mut ws = ws;
        let mut ok = false;
        let mut dirty = false;
        let mut new_alarm = None;
        let mut wrote = false;
        let mut joined = None;
        let reply = {
            let db = o.db.lock().unwrap();
            match answer {
                Ok(a) if ws_accepted(&a, ws_open).is_some_and(|id| db.update_sockets(Some(id), &[]).is_err()) => {
                    eprintln!("object {name:?}: socket list: can't add");
                    db.rollback();
                    Reply::new(500, "{\"error\":\"storage\"}")
                }
                Ok(a) => {
                    let jobs = jobs::commit(&db, doing.filter(|_| ok_status(&a)), &self.app, cell.proc, &mut ws);
                    let alarm = if fired || jobs { db.wake() } else { None };
                    dirty = fired || (jobs && alarm != o.wake);
                    if dirty {
                        sooner(self.cells, &name, &mut o.indexed, alarm);
                    }
                    match db.commit() {
                        Ok(w) => {
                            o.cell = Some(cell);
                            ok = true;
                            wrote = w;
                            new_alarm = alarm;
                            joined = ws_accepted(&a, ws_open);
                            Reply::from_cell(a)
                        }
                        Err(e) => {
                            // Memory and disk no longer agree, so the cell goes too.
                            eprintln!("object {name:?}: commit failed: {e}");
                            db.rollback();
                            Reply::new(500, "{\"error\":\"storage\"}")
                        }
                    }
                }
                Err(trap) => {
                    crashed(&mut cell, |c| format!("object {name:?} trapped: {trap}{}", said(c)));
                    db.rollback();
                    Reply::new(500, format!("{{\"error\":{trap:?}}}"))
                }
            }
        };
        // Its writes are gone, so what it would have sent is too.
        if !ok {
            ws.clear();
        }
        // The rest of a batch: their own answers if it committed, else the
        // first's failure.
        let rest: Vec<(Origin, Reply)> = rest.into_iter().map(|(o, a)| (o, match a { Ok(a) if ok => Reply::from_cell(a), _ => reply.clone() })).collect();
        if ok {
            self.sockets_committed(&name, joined, &ws_drop);
        }
        if ok && dirty {
            self.next_wake(&name, new_alarm);
        }
        if let Origin::Alarm { tries, .. } = origin {
            self.alarm_done(&name, ok, tries);
        }
        // The output gate: an answer leaves only once every commit up to now
        // is on disk, its own included. Reads wait too, since they may have
        // seen a write that isn't on disk yet.
        let mut out = Some((reply, ws));
        if let Some(o) = self.objects.get_mut(&name) {
            if wrote {
                o.committed += 1;
                self.cells.stats.commits.fetch_add(1, Relaxed);
            }
            if ok && o.committed > o.synced {
                let (reply, ws) = out.take().unwrap();
                o.held.push((o.committed, origin, reply, ws));
                let gen = o.committed;
                o.held.extend(rest.iter().map(|(origin, reply)| (gen, *origin, reply.clone(), vec![])));
                self.kick_sync(&name);
            }
        }
        if out.is_some() {
            for (origin, reply) in rest {
                let _ = self.answer(origin, reply);
            }
        }
        self.next_waiting(&name);
        out
    }

    /// `tick_every`: beat every `ms` from now on (0: stop).
    fn beat(&mut self, name: &str, ms: u64) {
        if ms == 0 {
            self.ticks.remove(name);
        } else {
            let every = Duration::from_millis(ms);
            let count = self.ticks.get(name).map_or(0, |t| t.2);
            self.ticks.insert(name.to_string(), (every, Instant::now() + every, count));
        }
        self.anchor(name);
    }

    /// One node: an object's next wake changed, and that's committed.
    fn next_wake(&mut self, name: &str, at: Option<i64>) {
        if let Some(o) = self.objects.get_mut(name) {
            (o.wake, o.reindex) = (at, true);
            if let Some(t) = o.many.as_ref().and_then(|_| o.db.lock().unwrap().soon()) {
                self.alarms.push(Reverse((t, name.to_string())));
            }
        }
        // (The index hears of a later one, or none, once that's on disk: `synced`.)
        if let Some(at) = at {
            self.alarms.push(Reverse((at, name.to_string())));
        }
    }

    /// A request the host answers by itself, with no cell: a message's
    /// answer or repeat, or messages that are due. Its transaction is open.
    fn finish_alone(&mut self, name: &str, origin: Origin, reply: Reply) {
        let Some(proc) = self.app.object_proc(name) else { return };
        let Some(o) = self.objects.get_mut(name) else { return };
        let mut ws = vec![];
        let db = o.db.lock().unwrap();
        jobs::commit(&db, None::<Note>, &self.app, proc, &mut ws);
        let at = db.wake();
        if self.set.node.is_none() {
            sooner(self.cells, name, &mut o.indexed, at);
        }
        let done = db.commit();
        if let Err(e) = &done {
            eprintln!("object {name:?}: commit failed: {e}");
            db.rollback();
        }
        drop(db);
        let failed = done.is_err();
        let (reply, wrote, mut ws) = match done {
            Ok(w) => (reply, w, ws),
            Err(_) => (Reply::new(500, "{\"error\":\"storage\"}"), false, vec![]),
        };
        if let Origin::Fleet(req) = origin {
            let _ = self.up(Up::Ran { name: name.to_string(), req, reply, wrote: wrote.then_some(at), ws, rest: vec![] });
            return;
        }
        if wrote {
            o.committed += 1;
            self.cells.stats.commits.fetch_add(1, Relaxed);
        }
        if failed {
            self.again(name, origin);
        }
        let Some(o) = self.objects.get_mut(name) else { return };
        let held = o.committed > o.synced;
        if held {
            o.held.push((o.committed, origin, reply.clone(), std::mem::take(&mut ws)));
        }
        // (An alarm that fired is off the heap: put the next one on it, even
        // if it's for the same time, as when there's more due than goes at once.)
        if wrote && (at != o.wake || matches!(origin, Origin::Alarm { .. })) {
            self.next_wake(name, at);
        }
        if held {
            self.kick_sync(name);
        } else {
            let _ = self.release(Some(name), origin, reply, ws);
        }
    }

    /// Start an fsync for an object if it has commits that aren't on disk
    /// and none is running.
    fn kick_sync(&mut self, name: &str) {
        let Some(o) = self.objects.get_mut(name) else { return };
        if o.syncing || o.checkpointing {
            return;
        }
        let (file, db_path, wants) = {
            let db = o.db.lock().unwrap();
            if o.committed <= o.synced && !db.wants_checkpoint() {
                return;
            }
            (db.wal_file(), db.path().to_path_buf(), db.wants_checkpoint())
        };
        // Pause the object for a checkpoint only between requests.
        let ckpt = wants && !o.busy;
        if o.committed <= o.synced && !ckpt {
            return;
        }
        let gen = o.committed;
        match file {
            Ok(file) => {
                o.syncing = true;
                o.checkpointing = ckpt;
                self.cells.stats.fsyncs.fetch_add(1, Relaxed);
                let job = SyncJob { file, db_path, ckpt, obj: name.to_string(), gen, back: self.me, dirs: std::mem::take(&mut o.new_dirs) };
                let _ = self.cells.sync.lock().unwrap().send(job);
            }
            Err(e) => {
                eprintln!("object {name:?}: can't open its WAL to fsync: {e}");
                let _ = self.synced(name, gen, false);
            }
        }
    }

    /// An fsync finished: release the answers it covers.
    fn synced(&mut self, name: &str, gen: u64, ok: bool) -> std::io::Result<()> {
        let Some(o) = self.objects.get_mut(name) else { return Ok(()) };
        o.syncing = false;
        let ready: Vec<(Origin, Reply, Vec<WsOut>)> = if ok {
            o.synced = o.synced.max(gen);
            let synced = o.synced;
            if o.reindex && o.committed <= synced {
                o.reindex = false;
                if o.indexed != o.wake {
                    match self.cells.index.lock().unwrap().set(name, o.wake) {
                        Ok(()) => o.indexed = o.wake,
                        Err(e) => eprintln!("object {name:?}: alarm index: {e}"),
                    }
                }
            }
            let (done, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut o.held).into_iter().partition(|(g, ..)| *g <= synced);
            o.held = rest;
            if o.many.is_some() {
                o.unproven = o.held.iter().flat_map(|h| &h.3).map(WsOut::len).sum();
            }
            done.into_iter().map(|(_, origin, reply, ws)| (origin, reply, ws)).collect()
        } else {
            // After a failed fsync, nothing in memory can be trusted to be on
            // disk (the "fsyncgate" lesson). Fail what's held, and drop the
            // object so the next request reads what's really there.
            eprintln!("object {name:?}: fsync failed, dropping it");
            let o = self.remove_object(name).unwrap();
            self.cells.stats.objects_live.fetch_sub(1, Relaxed);
            let mut failed: Vec<(Origin, Reply, Vec<WsOut>)> =
                o.held.into_iter().map(|(_, origin, ..)| (origin, Reply::new(500, "{\"error\":\"storage\"}"), vec![])).collect();
            failed.extend(o.many.into_iter().flat_map(|m| m.unanswered()).map(|origin| (origin, Reply::new(500, "{\"error\":\"storage\"}"), vec![])));
            failed.extend(o.waiting.into_iter().map(|(origin, _)| (origin, Reply::new(503, "{\"error\":\"storage\"}"), vec![])));
            failed
        };
        for (origin, reply, ws) in ready {
            self.release(Some(name), origin, reply, ws)?;
        }
        self.kick_sync(name);
        if self.objects.get(name).is_some_and(|o| o.many.is_some()) {
            self.next_waiting(name); // held up by what hadn't left
        }
        Ok(())
    }

    /// After an alarm ran: forget its retries, or schedule the next one.
    fn alarm_done(&mut self, name: &str, ok: bool, tries: u32) {
        if ok {
            self.cells.stats.alarms_fired.fetch_add(1, Relaxed);
            self.tries.remove(name);
            return;
        }
        self.cells.stats.alarms_failed.fetch_add(1, Relaxed);
        if tries + 1 < ALARM_TRIES {
            self.tries.insert(name.to_string(), tries + 1);
            let at = now_ms() + (ALARM_BACKOFF_MS << tries);
            self.alarms.push(Reverse((at, name.to_string())));
            return;
        }
        // Out of tries: drop the alarm, as Cloudflare does.
        eprintln!("object {name:?}: alarm failed {ALARM_TRIES} times, dropping it");
        self.tries.remove(name);
        if let Some(o) = self.objects.get(name) {
            let db = o.db.lock().unwrap();
            if db.begin().is_ok() && db.alarm_take().is_ok() && db.commit().is_ok() {
                let next = db.wake();
                let _ = self.cells.index.lock().unwrap().set(name, next);
                if let Some(at) = next {
                    self.alarms.push(Reverse((at, name.to_string())));
                }
            } else {
                db.rollback();
            }
            drop(db);
            if let Some(o) = self.objects.get_mut(name) {
                o.committed += 1;
            }
            self.kick_sync(name);
        }
    }

    /// Run every alarm that's due.
    /// Objects' beats that are due. A beat is skipped, not queued, while the
    /// object is busy, so a slow tick never piles up; an object that's left
    /// memory (or this node) has no beat.
    fn fire_ticks(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self.ticks.iter().filter(|(_, t)| t.1 <= now).map(|(n, _)| n.clone()).collect();
        for name in due {
            let Some(o) = self.objects.get(&name) else {
                self.ticks.remove(&name);
                continue;
            };
            let idle = !o.busy && o.waiting.is_empty() && !o.many.as_ref().is_some_and(|m| m.ticking());
            let t = self.ticks.get_mut(&name).unwrap();
            t.1 = now + t.0;
            if idle {
                t.2 += 1;
                let n = t.2;
                let _ = self.up(Up::Submit { from: Asked::Tick, name, req: format!("do TICK / {n}").into() });
            }
        }
    }

    fn fire_alarms(&mut self) {
        let now = now_ms();
        while self.alarms.peek().is_some_and(|Reverse((at, _))| *at <= now) {
            let Reverse((at, name)) = self.alarms.pop().unwrap();
            let tries = self.tries.get(&name).copied().unwrap_or(0);
            let _ = self.up(Up::Submit { from: Asked::Alarm { at, tries }, name, req: format!("do ALARM / {tries}").into() });
        }
    }

    /// Drop objects from memory that have been idle too long, or the least
    /// recently used ones past the limit.
    fn sweep(&mut self) {
        self.last_sweep = Instant::now();
        self.retire_cells();
        let idle = self.idle_limit();
        self.sweep_cells();
        // Database handles keep an object here until they've been idle for
        // their pool's `session_idle_ms`; then they close, and it can leave.
        let handles = &self.pg_of;
        let idle_for = |o: &Object<E>| o.pg.iter().filter_map(|h| handles.get(h)).map(|(_, idle)| *idle).min();
        let stale: Vec<u64> = self.objects.values().filter(|o| !o.busy && idle_for(o).is_some_and(|d| o.pg_used.elapsed() >= d)).flat_map(|o| o.pg.clone()).collect();
        for h in stale {
            self.pg_close(h);
        }
        let free = |o: &Object<E>| !o.busy && !o.part_way() && o.waiting.is_empty() && !o.syncing && o.held.is_empty() && !o.checkpointing && o.pg.is_empty();
        // A ticking object stays: its beat is its life.
        let ticks = &self.ticks;
        let mut gone: Vec<String> = self.objects.iter().filter(|(n, o)| free(o) && !ticks.contains_key(*n) && o.last_used.elapsed() >= idle).map(|(n, _)| n.clone()).collect();
        let over = self.objects.len().saturating_sub(gone.len()).saturating_sub(self.set.max_objects);
        if over > 0 {
            let mut lru: Vec<(&String, Instant)> =
                self.objects.iter().filter(|(n, o)| free(o) && !gone.contains(n)).map(|(n, o)| (n, o.last_used)).collect();
            lru.sort_by_key(|(_, t)| *t);
            gone.extend(lru.into_iter().take(over).map(|(n, _)| n.clone()));
        }
        for name in gone {
            self.remove_object(&name);
            self.cells.stats.objects_live.fetch_sub(1, Relaxed);
            self.cells.stats.evictions.fetch_add(1, Relaxed);
        }
    }

    /// The cells' side of `full`: tell the node when this loop's sessions
    /// waiting to wake reach `max_awake`, or drop under it.
    fn note_behind(&mut self) {
        let behind = self.ready.len() >= self.set.max_awake;
        if behind != self.behind {
            self.behind = behind;
            let _ = self.up(Up::Behind(behind));
        }
    }

    /// Wake sleeping sessions with work, in order, while there's room.
    fn wake_ready(&mut self) {
        while self.tasks.len() + self.parked.len() < self.set.max_awake {
            let Some(name) = self.ready.pop_front() else { break };
            self.cells.stats.sessions_ready.fetch_sub(1, Relaxed);
            if let Some(s) = self.sessions.get_mut(&name) {
                s.ready = false;
                self.session_next(&name);
            }
        }
        self.note_behind();
    }

    /// How long idle is too long: shorter while memory is short.
    /// How long an idle object stays: shorter while memory is short, but
    /// not a second (letting an object go and bringing it back costs more
    /// than keeping it: on a node, every chunk went and came back in turn).
    fn idle_limit(&self) -> Duration {
        if self.pressure >= 1 { SQUEEZED_IDLE.min(self.set.idle) } else { self.set.idle }
    }

    fn sweep_cells(&mut self) {
        if self.last_publish.elapsed() >= Duration::from_millis(250) {
            self.last_publish = Instant::now();
            self.publish_ran();
        }
        let squeeze = self.pressure >= 1;
        // Warm worker cells are cheap to make again: they go after a second.
        let idle = if squeeze { Duration::from_secs(1).min(self.set.idle) } else { self.set.idle };
        for pool in &mut self.pools {
            trim_idle(pool, idle);
        }
        // Those whose socket is gone (they closed it) go.
        let (procs, ticks, socks) = (&self.app.procs, &self.ticks, &self.socks_open);
        let mut sleepy = vec![];
        let mut ended = vec![];
        for (n, s) in self.sessions.iter().filter(|(_, s)| !s.busy && s.waiting.is_empty()) {
            if !socks.contains(&s.sock) {
                ended.push(n.clone());
            } else if s.cell.is_some() && !ticks.contains_key(n) && (squeeze || s.last_used.elapsed() >= procs[s.proc].hibernate) {
                sleepy.push((n.clone(), procs[s.proc].sleep));
            }
        }
        for n in ended {
            self.remove_session(&n);
        }
        for (n, sleep) in sleepy {
            match sleep {
                Sleep::App => self.session_submit(Origin::Discard, n, HIBERNATE.into()),
                Sleep::Auto => self.freeze_session(&n),
                Sleep::Off => {}
            }
        }
    }

    /// Start the next request queued on an object, skipping closed connections.
    fn next_waiting(&mut self, name: &str) {
        let Some(o) = self.objects.get(name).filter(|o| !o.checkpointing && !o.busy) else { return };
        if o.many.is_some() && self.many_event(name) {
            return;
        }
        self.skip_gone(name);
        while let Some((origin, req)) = self.objects.get(name).is_some_and(|o| o.many.is_none() || !self.many_full(o, name)).then(|| self.objects.get_mut(name)?.waiting.pop_front()).flatten() {
            // Waiting requests are a batch, if the object takes them so: one
            // run, one transaction, an answer each.
            let (req, more) = self.batch_after(name, origin, req);
            let n = 1 + more.len() as u64;
            match self.run_object(name, origin, req, more.clone()) {
                Ok(Runs::Yes) => {
                    if n > 1 {
                        self.cells.stats.batched.fetch_add(n, Relaxed);
                    }
                    return;
                }
                Ok(Runs::No) => {
                    self.fleet_skip(name, origin); // a stale alarm: nothing ran
                }
                Ok(Runs::Done) => {}
                Err(reply) => {
                    for o in std::iter::once(origin).chain(more) {
                        self.refuse(name, o, reply.clone());
                    }
                }
            }
            self.skip_gone(name);
        }
    }

    /// Those next in line for an object that nobody waits for any more
    /// (hung up, or stopped) are out of it.
    fn skip_gone(&mut self, name: &str) {
        let gone = |c: &Self| c.objects.get(name)?.waiting.front().map(|w| w.0).filter(|o| matches!(o, Origin::Token(t) if c.cancelled.contains(t)));
        while let Some(origin) = gone(self) {
            self.objects.get_mut(name).unwrap().waiting.pop_front();
            let _ = self.answer(origin, stopped());
        }
    }

    /// After `first`, the plain requests waiting behind it, up to the
    /// process's `batch`, if its cell takes batches (exports `handle_batch`):
    /// all of them framed, and the others' origins. Else `first` alone.
    /// WebSocket events, alarms, and beats go one at a time.
    fn batch_after(&mut self, name: &str, origin: Origin, first: CellReq) -> (CellReq, Vec<Origin>) {
        let max = self.app.proc_of(name).map_or(1, |p| p.batch);
        let plain = |o: &Origin, r: &CellReq| !matches!(o, Origin::Alarm { .. } | Origin::Tick) && matches!(r.method(), "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") && jobs::note_of(r).is_none();
        self.skip_gone(name);
        let Some(o) = self.objects.get_mut(name) else { return (first, vec![]) };
        let takes = max > 1 && o.many.is_none() && plain(&origin, &first) && o.waiting.front().is_some_and(|(o, r)| plain(o, r)) && o.cell.as_mut().is_some_and(|c| c.vm.has_export("handle_batch"));
        if !takes {
            return (first, vec![]);
        }
        let (mut reqs, mut more) = (vec![first], vec![]);
        while let Some((o, r)) = self.objects.get_mut(name).filter(|o| reqs.len() < max && o.waiting.front().is_some_and(|(o, r)| plain(o, r))).and_then(|o| o.waiting.pop_front()) {
            more.push(o);
            reqs.push(r);
            self.skip_gone(name);
        }
        let Some(cell) = self.objects.get_mut(name).and_then(|o| o.cell.as_mut()) else { unreachable!("it was just here") };
        let reqs: Vec<CellReq> = reqs.into_iter().map(|r| as_taken(&mut cell.vm, r)).collect();
        (CellReq(frame(&reqs)), more)
    }

    /// Connections past their time (`Limits`): a request still arriving
    /// past the read timeout gets 408; a new one that sent nothing, a kept
    /// one idle past keep-alive, or a TLS handshake that drags, just closes.
    /// WebSockets and requests at work are left alone.
    fn ran(&mut self, proc: usize, at: Instant, slices: u64) {
        self.ran_for(proc, at.elapsed().as_nanos() as u64, slices);
    }

    fn ran_for(&mut self, proc: usize, ns: u64, slices: u64) {
        if self.ran.len() <= proc {
            self.ran.resize(proc + 1, (0, 0));
        }
        let r = &mut self.ran[proc];
        r.0 += ns;
        r.1 += slices;
    }

    /// This loop's time per process, into what the node shows (by name, as
    /// a deploy renumbers them).
    fn publish_ran(&mut self) {
        if self.ran.iter().all(|r| r.1 == 0 && r.0 == 0) {
            return;
        }
        let mut procs = self.cells.stats.procs.lock().unwrap();
        for (i, r) in self.ran.iter_mut().enumerate().filter(|(_, r)| r.0 > 0) {
            let Some(p) = self.app.procs.get(i) else { continue };
            let t = &self.app.tenants[p.tenant];
            let e = procs.entry(format!("{}/{}/{}", t.org, t.app, p.name)).or_insert((0, 0, p.engine));
            e.0 += r.0 / 1000;
            e.1 += r.1;
            e.2 = p.engine;
            *r = (0, 0);
        }
    }

    /// The cells' side of `run_cell`.
    fn run_worker(&mut self, origin: Origin, p: usize, req: CellReq, stream: bool) -> std::io::Result<()> {
        if self.app.procs[p].stream_max > 0 {
            if let (Origin::Token(k), true) = (origin, stream) {
                self.flows.insert(k, Flow::new(None));
            }
        }
        if let Some(cfg) = self.app.procs[p].cpu {
            return self.job_start(origin, p, req, cfg);
        }
        if self.ev_mode[p] {
            return self.ev_request(origin, p, req);
        }
        let mut cell = match self.pools[p].pop().map(|(c, _)| c) {
            Some(cell) => cell,
            None => fresh(self.eng, &self.app, &self.code, p, &self.environ_for(p))?,
        };
        cell.host().out.clear();
        let req = as_taken(&mut cell.vm, req);
        if let Err(trap) = crate::start(&mut cell.vm, &req, &mut cell.st) {
            crashed(&mut cell, |_| format!("cell trapped starting a request: {trap}"));
            return self.answer(origin, Reply::new(500, ""));
        }
        self.tasks.push_back(Task { origin, cell, obj: None, db: Default::default(), ws_open: None, ws_drop: vec![], pg: vec![], ev: None, more: vec![] });
        Ok(())
    }

    /// A deploy: load its new programs, and take it. Processes it retired
    /// keep what's running and get nothing new; their warm cells go, and an
    /// object's old cell gives way to a fresh one (its storage stays). The
    /// node loaded it before it went live, so one that won't load here is
    /// a bug: said, and left out (its processes' requests get 500).
    fn deploy(&mut self, d: ForCells) -> std::io::Result<()> {
        let Some(app) = App::from_node(&self.app, d) else {
            eprintln!("combd     bug: a deploy that doesn't follow on from the cells' last");
            return Ok(());
        };
        let (eng, progs) = (self.eng, self.progs);
        let code = match self.code.next(&app, |p| progs.get(eng, p)) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("combd     bug: a deploy the node loaded doesn't load in its cells: {e}");
                return Ok(());
            }
        };
        let from = self.app.procs.len();
        (self.app, self.code) = (Arc::new(app), Arc::new(code));
        let app = self.app.clone();
        for (p, pool) in self.pools.iter_mut().enumerate() {
            if app.procs[p].retired {
                pool.clear();
            }
        }
        self.retire_cells();
        // An instance with nothing to do goes; one at work, once it's done.
        for i in 0..self.ev.len() {
            self.ev_reap(i);
        }
        self.warm(from)
    }

    /// Objects still on an older version's code move to the new one (their
    /// cell goes; the next request starts one) once they're not in the
    /// middle of something: no request running, no open sockets, no beat.
    /// So a deploy never ends a game in play. ponytail: an object that keeps
    /// sockets open forever stays on its old version until they close.
    fn retire_cells(&mut self) {
        let (app, ticks) = (&self.app, &self.ticks);
        for (name, o) in self.objects.iter_mut() {
            let old = o.cell.as_ref().is_some_and(|c| app.procs[c.proc].retired);
            let mid = o.busy || o.part_way() || ticks.contains_key(name) || o.socks.as_ref().is_some_and(|s| !s.is_empty());
            if old && !mid {
                o.cell = None;
            }
        }
    }

    /// New processes (from `from` on): a warm cell each, and whether it's an
    /// event cell.
    fn warm(&mut self, from: usize) -> std::io::Result<()> {
        self.pools.resize_with(self.app.procs.len(), Vec::new);
        self.ev_mode.resize(self.app.procs.len(), false);
        for p in from..self.app.procs.len() {
            if self.app.procs[p].retired {
                continue;
            }
            // A ws process's sessions start their own, and a CPU worker's jobs.
            if self.app.procs[p].socket || self.app.procs[p].cpu.is_some() {
                continue;
            }
            let mut first = fresh(self.eng, &self.app, &self.code, p, &self.environ_for(p))?;
            self.ev_mode[p] = first.vm.has_export("on_request");
            self.pools[p].push((first, Instant::now()));
        }
        Ok(())
    }

    /// Each org's slices this round (`None`: one org, no limit).
    fn round_share(&self) -> Option<usize> {
        if self.app.router.legacy || self.tasks.len() <= ROUND {
            return None;
        }
        let mut orgs: Vec<&str> = self.tasks.iter().map(|t| self.app.tenants[self.app.procs[t.cell.proc].tenant].org.as_str()).collect();
        orgs.sort_unstable();
        orgs.dedup();
        (orgs.len() > 1).then(|| (ROUND / orgs.len()).max(1))
    }

    /// The env vars a process's cells get: its app's (no manifest: the node's).
    /// ... plus the host's own: `COMBD_ORG`, `COMBD_APP`, `COMBD_PROCESS`,
    /// `COMBD_NODE` (an app can't declare `COMBD_` names). And `NO_COLOR`, as
    /// what it prints goes to a log. (An app's own comes first, and wins.)
    fn environ_for(&self, proc: usize) -> Arc<Vec<Vec<u8>>> {
        if self.app.router.legacy {
            return self.set.environ.clone();
        }
        let p = &self.app.procs[proc];
        let t = &self.app.tenants[p.tenant];
        let node = self.set.node.unwrap_or(0);
        let mut e = (*self.code.environ[p.tenant]).clone();
        e.extend([format!("COMBD_ORG={}", t.org), format!("COMBD_APP={}", t.app), format!("COMBD_PROCESS={}", p.name), format!("COMBD_NODE={node}"), format!("COMBD_TIMEOUT_MS={}", p.timeout.as_millis()), "NO_COLOR=1".into()].map(String::into_bytes));
        Arc::new(e)
    }

    fn overloaded(&mut self, origin: Origin) {
        self.cells.stats.mailbox_refused.fetch_add(1, Relaxed);
        let _ = self.answer(origin, Reply::new(503, "{\"error\":\"overloaded\"}"));
    }

    /// The cells' door for an object's request (a session's is
    /// `session_submit`): its mailbox, its storage opened if it isn't yet,
    /// then now or after the ones ahead of it.
    fn arrive(&mut self, origin: Origin, name: String, req: CellReq, new: bool) {
        let Some(mailbox) = self.app.proc_of(&name).map(|p| p.mailbox) else {
            return self.nobodys(&name, origin);
        };
        if new && self.objects.get(&name).is_some_and(|o| o.waiting.len() >= mailbox) {
            return match origin {
                // The core's: it ran, refused, and changed nothing.
                Origin::Fleet(req) => {
                    self.cells.stats.mailbox_refused.fetch_add(1, Relaxed);
                    let _ = self.up(Up::Ran { name, req, reply: Reply::new(503, "{\"error\":\"overloaded\"}"), wrote: None, ws: vec![], rest: vec![] });
                }
                o => self.overloaded(o),
            };
        }
        if !self.objects.contains_key(&name) {
            if self.set.node.is_some() {
                return; // dropped while its request waited; the core failed it
            }
            let path = store::path_for(&self.set.data, &name);
            if !path.exists() {
                if self.disk_low {
                    let _ = self.answer(origin, Reply::new(507, "{\"error\":\"no room for new objects\"}"));
                    return;
                }
                if let Err(why) = crate::policy::new_object(&name) {
                    let _ = self.answer(origin, Reply::new(403, serde_json::json!({ "error": why }).to_string()));
                    return;
                }
            }
            let dirs = if path.exists() { Ok(vec![]) } else { store::make_dirs(&self.set.data, &path) };
            let db = match dirs.and_then(|d| Db::open(&path).map(|db| (db, d)).map_err(std::io::Error::other)) {
                Ok(db) => db,
                Err(e) => {
                    eprintln!("object {name:?}: can't open storage: {e}");
                    return self.refuse(&name, origin, Reply::new(500, "{\"error\":\"storage\"}"));
                }
            };
            self.cells.stats.objects_live.fetch_add(1, Relaxed);
            self.cells.stats.objects_opened.fetch_add(1, Relaxed);
            let at = db.0.wake();
            let mut o = Object::new(db.0);
            o.indexed = at;
            o.new_dirs = db.1;
            self.objects.insert(name.clone(), o);
        }
        let o = &self.objects[&name];
        if o.busy || o.checkpointing || o.many.is_some() && self.many_full(o, &name) {
            self.objects.get_mut(&name).unwrap().waiting.push_back((origin, req));
            return;
        }
        match self.run_object(&name, origin, req, vec![]) {
            Ok(Runs::Yes | Runs::Done) => {}
            Ok(Runs::No) => self.fleet_skip(&name, origin),
            Err(reply) => self.refuse(&name, origin, reply),
        }
    }

    /// An object's request that never ran: its answer. In a fleet the core
    /// must hear that it's over and changed nothing, or its client waits for
    /// good, and the object can't move.
    fn refuse(&mut self, name: &str, origin: Origin, reply: Reply) {
        if let Origin::Fleet(req) = origin {
            let _ = self.up(Up::Ran { name: name.to_string(), req, reply, wrote: None, ws: vec![], rest: vec![] });
        } else {
            self.again(name, origin);
            let _ = self.answer(origin, reply);
        }
    }

    /// One node: an alarm that never got to its cell, or whose end isn't
    /// kept. It's off the heap, so it goes back; storage says what's due.
    fn again(&mut self, name: &str, origin: Origin) {
        if let Origin::Alarm { .. } = origin {
            self.alarms.push(Reverse((now_ms() + ALARM_BACKOFF_MS, name.to_string())));
        }
    }

    /// A request for an object whose app or process is gone: refused, its
    /// storage untouched. A due alarm is looked at again in a while, as the
    /// app may be back.
    fn nobodys(&mut self, name: &str, origin: Origin) {
        match origin {
            // (Not here any more: dropped while it waited; the core failed it.)
            Origin::Fleet(_) if !self.objects.contains_key(name) => {}
            Origin::Alarm { .. } => self.alarms.push(Reverse((now_ms() + GONE_AGAIN_MS, name.to_string()))),
            o => self.refuse(name, o, gone_reply()),
        }
    }

    /// Begin one request on an object: its warm cell (or a fresh one), inside
    /// a transaction. `Ok(No)`: nothing to run (a stale alarm).
    /// `more`: a batch, the requests after the first (`req` holds them all,
    /// framed for `handle_batch`).
    fn run_object(&mut self, name: &str, origin: Origin, mut req: CellReq, more: Vec<Origin>) -> Result<Runs, Reply> {
        let (eng, app, code) = (self.eng, self.app.clone(), self.code.clone());
        let ticking = self.ticks.contains_key(name);
        // (Its app went while the request waited its turn.)
        let Some(proc) = app.object_proc(name) else {
            for o in more {
                self.nobodys(name, o);
            }
            self.nobodys(name, origin);
            return Ok(Runs::Done);
        };
        let environ = self.environ_for(proc);
        // WebSocket events say what they are in their text, the same here
        // and when forwarded from the node that holds the connection.
        let sock_of = |s: &str| s.trim_start_matches('/').parse::<u64>().ok();
        let mut ws_open = None;
        let mut ws_in = vec![];
        if req.starts_with("do WSOPEN ") {
            ws_open = std::str::from_utf8(req.body()).ok().and_then(sock_of);
        } else if let Some(rest) = req.after("do WSCLOSE ") {
            if let Some(id) = rest.split(' ').next().and_then(sock_of) {
                self.ws_gone.entry(name.to_string()).or_default().insert(id);
            }
        } else if let Some(rest) = req.after("do WSBIN ") {
            // Bytes for `ws_msg`; the cell sees their length.
            let (sock, b64) = rest.split_once(' ').unwrap_or((rest, ""));
            ws_in = crate::ws::unbase64(b64).unwrap_or_default();
            req = format!("do WSBIN {sock} {}", ws_in.len()).into();
        }
        let gone: BTreeSet<u64> = self.ws_gone.get(name).cloned().unwrap_or_default();
        let o = self.objects.get_mut(name).unwrap();
        o.last_used = Instant::now();
        o.doing = None;
        // Answered by the host, with no cell.
        let mut alone = None;
        // Taken off the object's list: an alarm, a message given up on.
        let (mut alarm, mut unsent) = (None, None);
        {
            let db = o.db.lock().unwrap();
            if let Err(e) = db.begin() {
                eprintln!("object {name:?}: begin failed: {e}");
                return Err(Reply::new(500, "{\"error\":\"storage\"}"));
            }
            if matches!(origin, Origin::Fleet(_)) && req.starts_with("do ALARM ") {
                // Fleet alarms: run only if storage says one is due now.
                match db.alarm() {
                    // One handler at a time.
                    Some(t) if t <= now_ms() && !db.alarm_at_work() => {
                        let _ = db.alarm_take(); // the handler can set a new one
                        alarm = Some(t);
                    }
                    _ if db.job_next().is_some_and(|t| t <= now_ms()) => alone = Some(Reply::new(200, "")),
                    _ => {
                        db.rollback();
                        return Ok(Runs::No);
                    }
                }
            }
            if let Origin::Alarm { at, .. } = origin {
                // The index and the heap are hints: storage says if it's still due.
                match db.alarm() {
                    Some(t) if t <= now_ms() && !db.alarm_at_work() => {
                        let _ = db.alarm_take(); // the handler can set a new one
                        alarm = Some(t);
                    }
                    _ if db.job_next().is_some_and(|t| t <= now_ms()) => alone = Some(Reply::new(200, "")),
                    _ => {
                        let t = db.soon();
                        db.rollback();
                        if let Some(t) = t.filter(|t| *t != at) {
                            self.alarms.push(Reverse((t, name.to_string())));
                        }
                        return Ok(Runs::No);
                    }
                }
            }
            let kept = if req.starts_with("do JOBDONE ") {
                jobs::settle(&db, &req, now_ms()).map(|s| match s {
                    Settled::Kept => alone = Some(Reply::new(200, "")),
                    Settled::GivenUp(tell, row) => (req, unsent) = (tell, Some(row)),
                    Settled::Answered(tell) => req = tell,
                })
            } else if o.many.as_ref().is_some_and(|m| m.doing(&req)) {
                // A repeat, while the first is part-way: not done yet, and
                // not to be done twice.
                db.rollback();
                return Err(Reply::new(503, "{\"error\":\"still at work on it\"}"));
            } else {
                jobs::note_of(&req).map_or(Ok(()), |n| {
                    db.job_seen(&n).map(|seen| if seen { alone = Some(Reply::new(200, "{\"repeat\":true}")) } else { o.doing = Some(n) })
                })
            };
            if let Err(e) = kept {
                eprintln!("object {name:?}: its messages: {e}");
                db.rollback();
                return Err(Reply::new(500, "{\"error\":\"storage\"}"));
            }
            if o.socks.is_none() {
                o.socks = Some(db.sockets().into_iter().collect());
            }
        }
        if let Some(reply) = alone {
            self.finish_alone(name, origin, reply);
            return Ok(Runs::Done);
        }
        // Gone sockets leave the list in this request's transaction; the
        // rest are the ones it may use (and, for a handshake, its own: sends
        // to it go out after the 101).
        let socks = o.socks.as_ref().unwrap();
        let ws_drop: Vec<u64> = gone.iter().copied().filter(|id| socks.contains(id)).collect();
        let ids: Vec<u64> = socks.iter().copied().filter(|id| !gone.contains(id)).chain(ws_open).collect();
        if !ws_drop.is_empty() {
            let db = o.db.lock().unwrap();
            if let Err(e) = db.update_sockets(None, &ws_drop) {
                eprintln!("object {name:?}: socket list: {e}");
                db.rollback();
                return Err(Reply::new(500, "{\"error\":\"storage\"}"));
            }
        }
        let part_way = o.part_way();
        let mut cell = match o.cell.take() {
            // A cell of the old code (a deploy came since) gives way, but not
            // in the middle of something (open sockets, a beat: a game in
            // play): it finishes on the version it started on.
            Some(c) if !app.procs[c.proc].retired || ticking || !ids.is_empty() || part_way => c,
            _ => match fresh(eng, &app, &code, proc, &environ) {
                Ok(mut c) => {
                    c.host().db = Some(o.db.clone());
                    c.host().id = name.splitn(4, '/').nth(3).unwrap_or(name).into();
                    o.many = app.procs[proc].many().then(|| {
                        self.ev_gen += 1;
                        Box::new(many::Many::new(self.ev_gen, proc, app.procs[proc].max_concurrent))
                    });
                    c
                }
                Err(e) => {
                    o.db.lock().unwrap().rollback();
                    return Err(Reply::new(500, format!("{{\"error\":{:?}}}", e.to_string())));
                }
            },
        };
        cell.host().ws_ids = ids;
        cell.host().ws_out.clear();
        cell.host().out.clear();
        cell.host().ws_in = ws_in;
        if o.many.is_some() {
            let doing = o.doing.take();
            return Ok(self.many_request(name, cell, req, many::Part::new(origin, doing, alarm, unsent, ws_open), ws_drop));
        }
        // (A batch's were each made so before they were framed.)
        let (export, req) = if more.is_empty() { ("handle", as_taken(&mut cell.vm, req)) } else { ("handle_batch", req) };
        if let Err(trap) = crate::start_export(&mut cell.vm, export, &req, &mut cell.st) {
            crashed(&mut cell, |_| format!("object {name:?} trapped starting a request: {trap}"));
            o.db.lock().unwrap().rollback();
            return Err(Reply::new(500, ""));
        }
        o.busy = true;
        let db = Arc::downgrade(&self.objects[name].db);
        self.tasks.push_back(Task { origin, cell, obj: Some(name.to_string()), db, ws_open, ws_drop, pg: vec![], ev: None, more });
        Ok(Runs::Yes)
    }

    /// The cells' side of a drop: the object leaves memory, and its file goes.
    fn drop_object(&mut self, name: &str) {
        if self.remove_object(name).is_some() {
            self.cells.stats.objects_live.fetch_sub(1, Relaxed);
        }
        let path = store::path_for(&self.set.data, name);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Tell the node if an object now holds a database session or a beat,
    /// or no longer does (fleet mode: placement leaves those alone).
    fn anchor(&mut self, name: &str) {
        if self.set.node.is_none() {
            return;
        }
        let on = self.objects.get(name).is_some_and(|o| !o.pg.is_empty()) || self.ticks.contains_key(name);
        if on != self.anchors.contains(name) {
            if on {
                self.anchors.insert(name.to_string());
            } else {
                self.anchors.remove(name);
            }
            let _ = self.up(Up::Anchor { name: name.to_string(), on });
        }
    }

    /// The cells' side of a restore: rebuild its database, then serve.
    fn restore(&mut self, name: String, act: Act, segs: Result<Vec<Vec<u8>>, String>, image: Option<String>) {
        let path = store::path_for(&self.set.data, &name);
        // Its folder; durability here comes from the peers and the bucket.
        if segs.is_ok() {
            let _ = store::make_dirs(&self.set.data, &path);
        }
        if self.remove_object(&name).is_some() {
            self.cells.stats.objects_live.fetch_sub(1, Relaxed);
        }
        let restored = segs.and_then(|segs| store::restore(&path, &segs).map_err(|e| e.to_string()));
        // The image: the file as restored, before anything runs on it.
        let image = match (&restored, image) {
            (Ok(()), Some(key)) => match store::image(&path) {
                Ok(Some(entry)) => Some((key, entry)),
                Ok(None) => None,
                Err(e) => {
                    eprintln!("object {name:?}: no image: {e}");
                    None
                }
            },
            _ => None,
        };
        let alarm = match restored.and_then(|()| Db::open(&path).map_err(|e| e.to_string())) {
            Ok(db) => {
                self.cells.stats.objects_live.fetch_add(1, Relaxed);
                self.cells.stats.objects_opened.fetch_add(1, Relaxed);
                let alarm = db.wake();
                self.objects.insert(name.clone(), Object::new(db));
                Some(alarm)
            }
            Err(e) => {
                eprintln!("object {name:?}: restore failed: {e}");
                None
            }
        };
        let _ = self.up(Up::Restored { name, act, alarm, image });
    }

    /// The cells' side of a seal: the changes committed since the last one,
    /// and an image if asked and nothing's running (else none this time;
    /// the core asks again later). A seal that fails drops the object.
    fn seal(&mut self, name: String, act: Act, image: Option<String>) {
        let Some(o) = self.objects.get_mut(&name) else { return };
        let (changes, image) = {
            let db = o.db.lock().unwrap();
            let c = db.seal();
            // ponytail: read on the loop, the whole file; a big object
            // stalls its loop that long every compact_segs uploads.
            let img = match (&c, image) {
                (Ok(_), Some(key)) if !o.busy => match db.image_now() {
                    Ok(Some(entry)) => Some((key, entry)),
                    Ok(None) => None,
                    Err(e) => {
                        eprintln!("object {name:?}: no image: {e}");
                        None
                    }
                },
                _ => None,
            };
            // Checkpoint right after a seal, never mid-request.
            if c.is_ok() && !o.busy && db.wants_checkpoint() {
                let _ = db.checkpoint_local();
            }
            (c.map_err(|e| e.to_string()), img)
        };
        if let Err(e) = &changes {
            eprintln!("object {name:?}: seal failed: {e}");
            self.remove_object(&name);
            self.cells.stats.objects_live.fetch_sub(1, Relaxed);
        }
        let _ = self.up(Up::Sealed { name, act, changes, image });
    }

    /// A request the core ran is done: commit locally (no fsync: the bucket
    /// is what makes it durable), and tell the node (`Up::Ran`).
    #[allow(clippy::too_many_arguments)]
    fn fleet_finish(&mut self, name: String, req: own::ReqId, mut cell: Cell<E>, answer: Result<Vec<u8>, String>, ws: Vec<WsOut>, ws_open: Option<u64>, ws_drop: Vec<u64>, rest: Vec<(Origin, Result<Vec<u8>, String>)>) -> Option<Reply> {
        let Some(o) = self.objects.get_mut(&name) else { return None };
        o.busy = false;
        o.last_used = Instant::now();
        let (mut committed, mut wrote) = (None, None);
        let (doing, mut ws) = (o.doing.take(), ws);
        let reply = {
            let db = o.db.lock().unwrap();
            match answer {
                Ok(a) if ws_accepted(&a, ws_open).is_some_and(|id| db.update_sockets(Some(id), &[]).is_err()) => {
                    db.rollback();
                    Reply::new(500, "{\"error\":\"storage\"}")
                }
                Ok(a) => match { jobs::commit(&db, doing.filter(|_| ok_status(&a)), &self.app, cell.proc, &mut ws); db.commit() } {
                    Ok(w) => {
                        o.cell = Some(cell);
                        committed = Some(ws_accepted(&a, ws_open));
                        wrote = w.then(|| db.wake());
                        Reply::from_cell(a)
                    }
                    Err(e) => {
                        eprintln!("object {name:?}: commit failed: {e}");
                        db.rollback();
                        Reply::new(500, "{\"error\":\"storage\"}")
                    }
                },
                Err(trap) => {
                    crashed(&mut cell, |c| format!("object {name:?} trapped: {trap}{}", said(c)));
                    db.rollback();
                    Reply::new(500, format!("{{\"error\":{trap:?}}}"))
                }
            }
        };
        if let Some(joined) = committed {
            self.sockets_committed(&name, joined, &ws_drop);
        }
        // The sends wait with the answer, for the core to say it's proven.
        let ok = committed.is_some();
        // The rest of a batch: answers of their own (or the first's failure).
        let rest = rest
            .into_iter()
            .filter_map(|(o, a)| {
                let Origin::Fleet(r) = o else { return None };
                Some((r, match a {
                    Ok(a) if ok => Reply::from_cell(a),
                    _ => reply.clone(),
                }))
            })
            .collect();
        // Said before what waited starts: the host may answer that at once,
        // and the node must hear of what each wrote in order.
        let _ = self.up(Up::Ran { name: name.clone(), req, reply, wrote, ws: if ok { ws } else { vec![] }, rest });
        self.next_waiting(&name);
        None
    }

    /// An alarm request found nothing due: it's done, and changed nothing.
    fn fleet_skip(&mut self, name: &str, origin: Origin) {
        if let Origin::Fleet(req) = origin {
            let _ = self.up(Up::Skipped { name: name.to_string(), req });
        }
    }

    /// Eviction: hand objects that have been idle too long back to the core.
    fn fleet_sweep(&mut self) {
        self.last_sweep = Instant::now();
        self.retire_cells();
        self.sweep_cells();
        let idle = self.idle_limit();
        let gone: Vec<String> = self.objects.iter().filter(|(_, o)| !o.busy && !o.part_way() && o.waiting.is_empty() && o.last_used.elapsed() >= idle).map(|(n, _)| n.clone()).collect();
        if !gone.is_empty() {
            let _ = self.up(Up::Idle(gone));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn idle_pooled_cells_go_but_the_newest_stays() {
        let now = Instant::now();
        let old = now - Duration::from_secs(120);
        let mut pool = vec![(1, old), (2, old), (3, now), (4, now)];
        trim_idle(&mut pool, Duration::from_secs(60));
        assert_eq!(pool.iter().map(|x| x.0).collect::<Vec<_>>(), [3, 4], "the idle ones go");
        let mut pool = vec![(1, old), (2, old)];
        trim_idle(&mut pool, Duration::from_secs(60));
        assert_eq!(pool.iter().map(|x| x.0).collect::<Vec<_>>(), [2], "the newest stays, however old");
    }

    type L<'a> = CellLoop<'a, crate::interp::Interp>;

    /// The module built in `dir` (check.sh builds them).
    pub(crate) fn built(dir: &str) -> Vec<u8> {
        let dir = format!("{}/../{dir}/target/wasm32-unknown-unknown/release", env!("CARGO_MANIFEST_DIR"));
        let path = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("build {dir} first: {e}")).flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm"));
        std::fs::read(path.unwrap()).unwrap()
    }

    /// guest-sdk's cells, driven by hand: no node, no line.
    fn driven(node: Option<u32>, more: &str, f: impl FnOnce(&mut L, &str)) {
        let toml = "[app]\nname = \"x\"\n[http.worker]\nmodule = \"guest\"\nroutes = [\"/sleep/*\"]\ncallers = [\"object\"]\nMORE\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\n".replace("MORE", more);
        driven_app(&crate::interp::Interp { max_pages: 16384 }, node, &toml, &[("guest", built("guest-sdk"))], |c| {
            let proc = c.app.procs.iter().position(|p| p.name == "object").unwrap();
            let name = c.app.object_name(proc, "o");
            f(c, &name);
        });
    }

    /// An app's cells, driven by hand.
    pub(super) fn driven_app<E: Engine>(eng: &E, node: Option<u32>, toml: &str, modules: &[(&str, Vec<u8>)], f: impl FnOnce(&mut CellLoop<E>)) {
        let dir = crate::store::tempdir::Dir::new();
        std::fs::create_dir(dir.0.join("modules")).unwrap();
        for (name, wasm) in modules {
            std::fs::write(crate::manifest::module_path(&dir.0, name), wasm).unwrap();
        }
        std::fs::write(dir.0.join("combd.toml"), toml).unwrap();
        let (app, _) = crate::http::load_app(eng, &dir.0).unwrap_or_else(|e| panic!("{e}"));
        let set = Settings { data: dir.0.join("data"), threads: 1, idle: Duration::from_secs(60), max_awake: 100, max_objects: 100, cpu_threads: 0, environ: Default::default(), node };
        std::fs::create_dir(&set.data).unwrap();
        let (cells, progs, cpu) = (Cells::start(&set.data, Duration::ZERO, |_, _| {}), Progs::new(), Cpu::new(0, vec![]));
        let mut c = CellLoop::new(eng, &set, &cells, &progs, &cpu, 0);
        c.on_down(Down::Deploy(app.for_cells(0)));
        f(&mut c);
    }

    /// Run until nothing can go on by itself; what the cells said.
    pub(super) fn turn<E: Engine>(c: &mut CellLoop<E>) -> Vec<Up> {
        while c.busy() {
            c.round_begin();
            while c.round_some(64).unwrap() {}
            c.round_end();
        }
        c.take_ups().into()
    }

    fn ask(c: &mut L, obj: &str, origin: Origin, req: impl Into<CellReq>) -> Vec<Up> {
        c.on_down(Down::Run { origin, name: obj.into(), req: req.into(), new: true });
        turn(c)
    }

    /// The one `call` in `ups`: where its answer goes.
    fn waits(ups: &[Up]) -> CallTo {
        let all: Vec<_> = ups.iter().filter_map(|u| if let Up::Call { to: Some(to), .. } = u { Some(*to) } else { None }).collect();
        assert_eq!(all.len(), 1, "{ups:?}");
        all[0]
    }

    fn back(c: &mut L, to: CallTo) -> Vec<Up> {
        c.on_down(Down::Back { to, back: Back::Answer(b"{\"status\":200,\"body\":\"\"}".to_vec()) });
        turn(c)
    }

    /// An object dropped and restored while a request of it waited (another
    /// node had it meanwhile): what's left of that request touches nothing
    /// of the new one, not its transaction, and not its cell.
    #[test]
    fn an_old_request_leaves_the_restored_object_alone() {
        driven(Some(0), "", |c, obj| {
            let restore = |c: &mut L, act| {
                c.on_down(Down::Restore { name: obj.into(), act, segs: Ok(vec![]), image: None });
                assert!(matches!(&turn(c)[..], [Up::Restored { alarm: Some(_), .. }]));
            };
            let ran = |ups: &[Up]| ups.iter().filter_map(|u| if let Up::Ran { req, reply, .. } = u { Some((*req, reply.status)) } else { None }).collect::<Vec<_>>();
            restore(c, 1);
            let old = waits(&ask(c, obj, Origin::Fleet(1), "do POST /slow"));
            c.on_down(Down::Drop { name: obj.into() });
            restore(c, 2);
            let new = waits(&ask(c, obj, Origin::Fleet(2), "do POST /slow"));
            let db = c.objects[obj].db.clone();
            let ups = back(c, old);
            assert!(ran(&ups).is_empty(), "the core failed it when it dropped the object: {ups:?}");
            assert!(c.objects[obj].busy, "the new one's request is still at work");
            assert!(db.lock().unwrap().begin().is_err(), "and its transaction open");
            assert_eq!(ran(&back(c, new)), [(2, 200)]);
            assert!(Arc::ptr_eq(c.objects.get_mut(obj).unwrap().cell.as_mut().unwrap().host().db.as_ref().unwrap(), &db), "its own cell stays");
            assert_eq!(ran(&ask(c, obj, Origin::Fleet(3), "do POST /count?as=n")), [(3, 200)]);
            c.on_down(Down::Seal { name: obj.into(), act: 2, image: None });
            assert!(matches!(&turn(c)[..], [Up::Sealed { act: 2, changes: Ok(b), .. }] if !b.is_empty()));
            let ups = ask(c, obj, Origin::Fleet(4), "do GET /kv");
            assert!(matches!(&ups[..], [Up::Ran { reply, .. }] if String::from_utf8_lossy(&reply.body) == "[[\"n\",1],[\"slow\",1]]"), "{ups:?}");
        });
    }

    /// One node: the disk fails (an fsync) while the next request is at
    /// work. The object goes, that request fails, and the cells go on.
    #[test]
    fn an_fsync_fails_while_the_next_request_runs() {
        driven(None, "", |c, obj| {
            ask(c, obj, Origin::Token(1), "do POST /count?as=n");
            let at = waits(&ask(c, obj, Origin::Token(2), "do POST /slow"));
            c.synced(obj, 1, false).unwrap();
            let status = |ups: Vec<Up>| ups.into_iter().filter_map(|u| if let Up::Answer { token, reply } = u { Some((token, reply.status)) } else { None }).collect::<Vec<_>>();
            assert_eq!(status(turn(c)), [(1, 500)]);
            assert_eq!(status(back(c, at)), [(2, 500)]);
            assert!(!c.objects.contains_key(obj));
        });
    }

    /// A stream may go on for as long as its client does: only the time the
    /// handler does nothing counts. Then it's cut off, never ended as whole,
    /// and so is one that's stopped.
    #[test]
    fn an_async_stream_has_its_time_only_while_it_does_nothing() {
        for stopped in [false, true] {
            driven(None, "stream_mb = 1", |c, _| {
                let proc = c.app.procs.iter().position(|p| p.name == "worker").unwrap();
                let origin = Origin::Token(7);
                let late = |c: &mut L| {
                    c.ev[0].as_mut().unwrap().reqs.values_mut().for_each(|q| q.start = Instant::now() - Duration::from_secs(31));
                    c.ev_tick();
                    turn(c)
                };
                c.on_down(Down::Worker { origin, proc, req: "api POST /echo".into(), stream: true });
                assert!(matches!(&turn(c)[..], [Up::AnswerStart { token: 7, .. }]));
                assert!(late(c).is_empty(), "it waits for more of the body");
                // More than the client takes: then it waits for that.
                let mut wrote = 0;
                while wrote < stream::WINDOW {
                    c.on_down(Down::Body { token: 7, bytes: vec![1; 16 << 10] });
                    wrote += turn(c).iter().map(|u| if let Up::AnswerBytes { bytes, .. } = u { bytes.len() } else { 0 }).sum::<usize>();
                }
                c.on_down(Down::Body { token: 7, bytes: vec![1; 9] });
                assert!(turn(c).is_empty() && late(c).is_empty(), "it waits for its client");
                assert!(c.flows[&7].write.is_some());
                if stopped {
                    c.on_down(Down::Stop(vec![(origin, String::new())]));
                    let ups = turn(c);
                    assert!(matches!(&ups[..], [Up::AnswerEnd { token: 7, end: stream::End::Cut }]), "{ups:?}");
                } else {
                    // Its client is gone: it's told, and it's done.
                    c.on_down(Down::Cancel(7));
                    let ups = turn(c);
                    assert!(matches!(&ups[..], [Up::AnswerEnd { token: 7, .. }]), "{ups:?}");
                }
                assert!(c.flows.is_empty() && c.ev[0].as_ref().unwrap().reqs.is_empty());
                // One that does something else for too long, its answer begun.
                c.on_down(Down::Worker { origin: Origin::Token(8), proc, req: "api GET /dawdle".into(), stream: true });
                turn(c);
                let ups = late(c);
                assert!(matches!(&ups[..], [Up::AnswerEnd { token: 8, end: stream::End::Cut }]), "{ups:?}");
                assert!(c.flows.is_empty());
            });
        }
    }

    /// The stream calls themselves, used as the SDK never would: out of
    /// order, two at once, after the answer, and where there's no stream.
    #[test]
    fn async_stream_calls_out_of_order_are_told_so() {
        // `on_request` does `BODY`; `on_event` notes each ticket's first
        // byte, and answers with them once there are three.
        let module = |body: &str| {
            wat::parse_str(r#"(module
                (import "combd" "body_read_async" (func $read (param i64 i32) (result i64)))
                (import "combd" "answer_start_async" (func $start (param i64 i32 i32) (result i32)))
                (import "combd" "answer_write_async" (func $write (param i64 i32 i32) (result i64)))
                (import "combd" "cancel_async" (func $cancel (param i64 i64) (result i32)))
                (import "combd" "respond" (func $respond (param i64 i32 i32) (result i32)))
                (import "combd" "ev_read" (func $ev (param i32 i32) (result i32)))
                (memory (export "memory") 20)
                (data (i32.const 0) "200 ")
                (global $n (mut i32) (i32.const 0))
                (global $r (mut i64) (i64.const 0))
                (func (export "alloc") (param i32) (result i32) (i32.const 1024))
                (func (export "on_request") (param $r i64) (param i32 i32)
                  (global.set $r (local.get $r)) BODY)
                (func (export "on_event") (param i64 i32)
                  (drop (call $ev (i32.const 512) (i32.const 1)))
                  (i32.store8 (i32.add (i32.const 4) (global.get $n)) (i32.add (i32.const 48) (i32.load8_u (i32.const 512))))
                  (global.set $n (i32.add (global.get $n) (i32.const 1)))
                  (if (i32.eq (global.get $n) (i32.const 3)) (then (drop (call $respond (global.get $r) (i32.const 0) (i32.const 7)))))))"#.replace("BODY", body)).unwrap()
        };
        let run = |body: &str, f: &dyn Fn(&mut L, Vec<Up>)| {
            let toml = "[app]\nname = \"x\"\n[http.w]\nmodule = \"m\"\nroutes = [\"/*\"]\nstream_mb = 1\n[http.plain]\nmodule = \"m\"\nroutes = [\"/p\"]\n[durable.object]\nmodule = \"m\"\nroutes = [\"/o/:id\"]\nmax_concurrent = 2\n";
            driven_app(&crate::interp::Interp { max_pages: 64 }, None, toml, &[("m", module(body))], |c| {
                let proc = c.app.procs.iter().position(|p| p.name == "w").unwrap();
                c.on_down(Down::Worker { origin: Origin::Token(1), proc, req: "api GET /".into(), stream: true });
                let ups = turn(c);
                f(c, ups);
                assert!(c.flows.is_empty() && c.ev.iter().flatten().all(|e| e.reqs.is_empty() && e.tickets.is_empty()));
            });
        };
        let answer = |ups: &[Up]| match ups {
            [Up::Answer { reply, .. }] => String::from_utf8_lossy(&reply.body).into_owned(),
            _ => panic!("{ups:?}"),
        };
        // A write with no answer begun, a read into nothing, and a second
        // read while one waits.
        let odd = "(drop (call $write (local.get $r) (i32.const 0) (i32.const 1))) (drop (call $read (local.get $r) (i32.const 0)))
            (drop (call $read (local.get $r) (i32.const 9))) (drop (call $read (local.get $r) (i32.const 9)))";
        run(odd, &|_, ups| assert_eq!(answer(&ups), "222"));
        // The same with no stream to its request, and in an object.
        run(odd, &|c, _| {
            let proc = c.app.procs.iter().position(|p| p.name == "plain").unwrap();
            c.on_down(Down::Worker { origin: Origin::Token(2), proc, req: "api GET /".into(), stream: false });
            assert_eq!(answer(&turn(c)), "333");
            let proc = c.app.procs.iter().position(|p| p.name == "object").unwrap();
            let name = c.app.object_name(proc, "o");
            // (Its answer waits for its commit, so only what it said is seen.)
            let ups = ask(c, &name, Origin::Token(3), "do GET /");
            assert!(ups.iter().all(|u| !matches!(u, Up::AnswerStart { .. } | Up::AnswerBytes { .. })), "{ups:?}");
            assert_eq!(answer(&ups), "333");
        });
        // It answers with some of a write still to go: that's cut off. And
        // what it writes after its answer goes nowhere.
        let begun = "(drop (call $start (local.get $r) (i32.const 0) (i32.const 4)))";
        let big = "(drop (call $write (local.get $r) (i32.const 0) (i32.const 300000)))";
        let end = "(drop (call $respond (local.get $r) (i32.const 0) (i32.const 4)))";
        let sent = |ups: &[Up]| ups.iter().map(|u| if let Up::AnswerBytes { bytes, .. } = u { bytes.len() } else { 0 }).sum::<usize>();
        run(&format!("{begun}{big}{end}"), &|_, ups| {
            assert!(matches!(ups.last(), Some(Up::AnswerEnd { end: stream::End::Cut, .. })) && sent(&ups) == stream::WINDOW, "{ups:?}");
        });
        run(&format!("{begun}{end}{big}"), &|_, ups| {
            assert!(matches!(ups.last(), Some(Up::AnswerEnd { end: stream::End::Whole, .. })) && sent(&ups) == 0, "{ups:?}");
        });
        // A read it cancels takes nothing from the next. A write it cancels
        // leaves a hole.
        let forget = "(drop (call $cancel (local.get $r) (call $read (local.get $r) (i32.const 9))))";
        run(&format!("{forget}(drop (call $read (local.get $r) (i32.const 9)))"), &|c, ups| {
            assert!(ups.is_empty());
            c.on_down(Down::Body { token: 1, bytes: b"abc".to_vec() });
            turn(c);
            assert!(c.flows[&1].read.is_none() && c.flows[&1].rx.held() == 0, "the second read has them");
            c.on_down(Down::Stop(vec![(Origin::Token(1), String::new())]));
            turn(c);
        });
        run(&format!("{begun}(drop (call $cancel (local.get $r) (call $write (local.get $r) (i32.const 0) (i32.const 300000)))){end}"), &|_, ups| {
            assert!(matches!(ups.last(), Some(Up::AnswerEnd { end: stream::End::Cut, .. })), "{ups:?}");
        });
    }

    /// Each event asks for three more that come back at once: with no end to
    /// them, the instance is stopped, not once memory is full.
    #[test]
    fn events_that_multiply_are_stopped() {
        let wasm = wat::parse_str(r#"(module
            (import "combd" "body_read_async" (func $read (param i64 i32) (result i64)))
            (memory (export "memory") 1)
            (global $r (mut i64) (i64.const 0))
            (func $three (drop (call $read (global.get $r) (i32.const 0))) (drop (call $read (global.get $r) (i32.const 0))) (drop (call $read (global.get $r) (i32.const 0))))
            (func (export "alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "on_request") (param $r i64) (param i32 i32) (global.set $r (local.get $r)) (call $three))
            (func (export "on_event") (param i64 i32) (call $three)))"#).unwrap();
        for (path, kind) in [("/", ""), ("/o/a", "do ")] {
            let toml = "[app]\nname = \"x\"\n[http.w]\nmodule = \"m\"\nroutes = [\"/*\"]\n[durable.object]\nmodule = \"m\"\nroutes = [\"/o/:id\"]\nmax_concurrent = 2\n";
            driven_app(&crate::interp::Interp { max_pages: 64 }, None, toml, &[("m", wasm.clone())], |c| {
                let ups = if kind.is_empty() {
                    let proc = c.app.procs.iter().position(|p| p.name == "w").unwrap();
                    c.on_down(Down::Worker { origin: Origin::Token(1), proc, req: format!("api GET {path}").into(), stream: false });
                    turn(c)
                } else {
                    let proc = c.app.procs.iter().position(|p| p.name == "object").unwrap();
                    let name = c.app.object_name(proc, "a");
                    ask(c, &name, Origin::Token(1), "do GET /")
                };
                assert!(matches!(&ups[..], [Up::Answer { reply, .. }] if reply.status == 500), "{ups:?}");
            });
        }
    }

    /// A cell that waits has `timeout_ms` to answer, if that's over 30 s.
    #[test]
    fn a_waiting_request_has_its_process_time() {
        for (more, at, late) in [("", 29, false), ("", 31, true), ("timeout_ms = 5000", 29, false), ("timeout_ms = 60000", 59, false), ("timeout_ms = 60000", 61, true)] {
            driven(None, more, |c, _| {
                let proc = c.app.procs.iter().position(|p| p.name == "worker").unwrap();
                c.on_down(Down::Worker { origin: Origin::Token(7), proc, req: "api GET /sleep/20000".into(), stream: false });
                let ups = turn(c);
                assert!(ups.is_empty(), "{ups:?}");
                let ago = |c: &mut L, s| c.ev[0].as_mut().unwrap().reqs.values_mut().for_each(|q| q.start = Instant::now() - Duration::from_secs(s));
                ago(c, at);
                c.ev_tick();
                assert_eq!(matches!(&turn(c)[..], [Up::Answer { token: 7, reply }] if reply.status == 504), late, "{more:?}, {at} s");
                // And as long again as 30 s for the work after it.
                assert_eq!(c.ev[0].as_ref().unwrap().reqs.len(), 1);
                ago(c, if more.contains("60000") { 91 } else { 61 });
                c.ev_tick();
                assert!(c.ev[0].as_ref().unwrap().reqs.is_empty());
            });
        }
    }

    /// One node: an alarm whose object can't be opened, just now, is still due.
    #[test]
    fn an_alarm_that_cant_start_comes_again() {
        driven(None, "", |c, obj| {
            let path = store::path_for(&c.set.data, obj);
            std::fs::create_dir_all(&path).unwrap(); // not a database
            let now = now_ms();
            ask(c, obj, Origin::Alarm { at: now, tries: 0 }, "do ALARM / 0");
            assert!(!c.objects.contains_key(obj));
            assert!(c.alarms.iter().any(|Reverse((at, n))| n == obj && *at > now && *at < now + 10_000), "{:?}", c.alarms);
        });
    }

    /// One node: the alarm index never says later than what's safely on
    /// disk. A sooner wake goes in before the commit; a later one, or none,
    /// once the fsync is back.
    #[test]
    fn the_index_moves_later_only_after_the_fsync() {
        driven(None, "", |c, obj| {
            let index = |c: &L| c.cells.index.lock().unwrap().all().unwrap().first().map(|a| a.1);
            let post = |c: &mut L, s: u64| {
                let ups = ask(c, obj, Origin::Token(1), CellReq::new("do POST /post".to_string(), format!("[{{\"to\":\"object\",\"id\":\"b\",\"path\":\"/count\",\"delay_ms\":{}}}]", s * 1000).as_bytes()));
                assert!(ups.is_empty(), "held for the fsync: {ups:?}");
                c.objects[obj].wake.unwrap()
            };
            let sync = |c: &mut L| {
                let gen = c.objects[obj].committed;
                c.synced(obj, gen, true).unwrap();
                turn(c);
            };
            let far = post(c, 1000);
            assert_eq!(index(c), Some(far));
            sync(c);
            let near = post(c, 500);
            assert!(near < far);
            assert_eq!(index(c), Some(near), "sooner: before the commit");
            sync(c);
            ask(c, obj, Origin::Token(2), "do POST /unsend?id=2");
            assert_eq!((index(c), c.objects[obj].wake), (Some(near), Some(far)), "later: not yet");
            sync(c);
            assert_eq!(index(c), Some(far));
            ask(c, obj, Origin::Token(3), "do POST /unsend?id=1");
            assert_eq!(index(c), Some(far));
            sync(c);
            assert_eq!(index(c), None);
        });
    }

    /// A fleet's node hears of what each request wrote in the order they ran,
    /// also when the host answers the second by itself.
    #[test]
    fn what_ran_is_said_in_order() {
        driven(Some(0), "", |c, obj| {
            c.on_down(Down::Restore { name: obj.into(), act: 1, segs: Ok(vec![]), image: None });
            turn(c);
            let at = waits(&ask(c, obj, Origin::Fleet(1), "do POST /slow"));
            assert!(ask(c, obj, Origin::Fleet(2), "do JOBDONE /9 200").is_empty(), "it waits its turn");
            let ran: Vec<_> = back(c, at).iter().filter_map(|u| if let Up::Ran { req, .. } = u { Some(*req) } else { None }).collect();
            assert_eq!(ran, [1, 2]);
        });
    }
}

mod many;
#[cfg(test)]
mod stops;
#[cfg(test)]
mod streams;

/// This build: a hash of the running binary. A child of another build (the
/// binary changed under a running node) won't run.
pub fn build_id() -> String {
    use sha2::Digest;
    std::fs::read(own_exe()).map(|b| sha2::Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect()).unwrap_or_default()
}

/// The running binary. On Linux, `/proc/self/exe` is the one running, even
/// once an update has replaced its file.
fn own_exe() -> PathBuf {
    if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().unwrap_or_default()
    }
}

/// What a deploy must be to go live, checked where the cells are (the node
/// loads no program): each new module loads, a `memory_kb` under what its
/// module starts with is refused with why (not at its first request), and
/// what's worth knowing about a ws process the host freezes is said.
pub fn check<E: Engine>(eng: &E, progs: &Progs<E::Program>, app: &App) -> Result<(), String> {
    let code = Code::empty().next(app, |p| progs.get(eng, p))?;
    for p in app.procs.iter().filter(|p| !p.retired) {
        if let (true, Sleep::Auto, Some(note)) = (p.socket, p.sleep, eng.note(&code.progs[p.prog])) {
            eprintln!("combd     warning: {}/{}: {note}", app.tenants[p.tenant].key(), p.name);
        }
        if p.many() && !eng.spawn(&code.progs[p.prog])?.has_export("on_request") {
            return Err(format!("{}/{}: max_concurrent on a durable object is for a module that can wait (`on_request`, combd-sdk's cell_async!): this one takes one request at a time", app.tenants[p.tenant].key(), p.name));
        }
        if p.cpu.is_some() && eng.spawn(&code.progs[p.prog])?.has_export("on_request") {
            return Err(format!("{}/{}: cpu = true is for a module with `handle`: this one (`on_request`, combd-sdk's cell_async!) takes many requests at once, on an event loop", app.tenants[p.tenant].key(), p.name));
        }
        crate::builtin::check(&app.progs[p.prog].wasm).map_err(|e| format!("{}/{}: {e}", app.tenants[p.tenant].key(), p.name))?;
        if let Some(pages) = p.memory_pages {
            let mut vm = eng.spawn(&code.progs[p.prog])?;
            vm.cap_memory(pages).map_err(|e| format!("{}/{}: {e}", app.tenants[p.tenant].key(), p.name))?;
        }
    }
    Ok(())
}

/// The node's hold on its cells, wherever they run: each loop's end of its
/// line, the control socket (deploy checks; while it's open, they run), and
/// the cells now, which the node's keeper starts again when they die
/// (`http::keep_cells`).
pub struct Link {
    pub ends: Vec<mio::net::UnixStream>,
    ctl: Mutex<std::os::unix::net::UnixStream>,
    now: Mutex<Now>,
    /// What they were told first (`line::Start`, encoded), to start again.
    start: Vec<u8>,
    child: bool,
}

/// The cells running now: which start of them it is (one more each time),
/// and whether a loop asked to stop them (`Link::kill`).
struct Now {
    run: Running,
    inst: u64,
    stop: bool,
}

enum Running {
    Child(std::process::Child),
    /// On threads (tests): the thread, and the cells' ends of their
    /// sockets, to cut, as a process that dies cuts its own.
    Threads(std::thread::JoinHandle<()>, Vec<std::os::unix::net::UnixStream>),
}

impl Link {
    /// Will `app` go live? The cells load what's new in it and say.
    pub fn check(&self, app: &App) -> Result<(), String> {
        use std::io::{Read, Write};
        let mut b = vec![];
        crate::line::Ctl::Check(app.for_cells(0)).encode(&mut b);
        let mut ctl = self.ctl.lock().unwrap();
        let gone = |e: std::io::Error| format!("the cells didn't answer a check: {e}");
        ctl.write_all(&(b.len() as u32).to_le_bytes()).and_then(|()| ctl.write_all(&b)).map_err(gone)?;
        let mut n = [0u8; 4];
        ctl.read_exact(&mut n).map_err(gone)?;
        let mut b = vec![0; u32::from_le_bytes(n) as usize];
        ctl.read_exact(&mut b).map_err(gone)?;
        crate::line::Ctl::decode_answer(&b).ok_or_else(|| "the cells' answer to a check doesn't decode".to_string())?
    }

    /// Which start of the cells runs now (0 first; each line a loop has
    /// comes from one).
    #[cfg(test)]
    pub fn inst(&self) -> u64 {
        self.now.lock().unwrap().inst
    }

    /// A loop found start `inst`'s line closed or broken: stop them, if
    /// they're still the ones running (`wait` does it, and says they died).
    pub fn kill(&self, inst: u64) {
        let mut now = self.now.lock().unwrap();
        if now.inst == inst {
            now.stop = true;
        }
    }

    /// Wait until the cells die (stopping them, if asked), and say how; or
    /// `None` once `quit` is set.
    pub fn wait(&self, quit: &std::sync::atomic::AtomicBool) -> Option<String> {
        while !quit.load(Relaxed) {
            {
                let mut now = self.now.lock().unwrap();
                let stop = std::mem::take(&mut now.stop);
                match &mut now.run {
                    Running::Child(c) => {
                        if stop {
                            let _ = c.kill();
                        }
                        if let Ok(Some(status)) = c.try_wait() {
                            use std::os::unix::process::ExitStatusExt;
                            // `SIGSYS`: seccomp's, for a call off the lockdown's list.
                            let why = if status.signal() == Some(rustix::process::Signal::SYS.as_raw()) { ", killed by its lockdown for a system call it may not make" } else { "" };
                            return Some(format!("{status}{why}"));
                        }
                    }
                    Running::Threads(t, theirs) => {
                        if stop {
                            for s in theirs.iter() {
                                let _ = s.shutdown(std::net::Shutdown::Both);
                            }
                        }
                        if t.is_finished() {
                            return Some("their threads stopped".into());
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// Start the cells again, as they were first (`start`): each loop's new
    /// end of its line, and which start this is.
    pub fn again(&self) -> std::io::Result<(Vec<mio::net::UnixStream>, u64)> {
        let (ends, ctl, run) = spawn(&self.start, self.child)?;
        *self.ctl.lock().unwrap() = ctl;
        let mut now = self.now.lock().unwrap();
        now.run = run;
        now.inst += 1;
        now.stop = false;
        Ok((ends, now.inst))
    }
}

/// Start a node's cells: in a process of their own (`combd cells`), or, if
/// not `child`, on threads here. Either way they're reached over sockets,
/// and make their own engine from `start.engine` (`Engine::child`).
pub fn start(start: crate::line::Start, child: bool) -> std::io::Result<Link> {
    let mut b = vec![];
    start.encode(&mut b);
    let (ends, ctl, run) = spawn(&b, child)?;
    Ok(Link { ends, ctl: Mutex::new(ctl), now: Mutex::new(Now { run, inst: 0, stop: false }), start: b, child })
}

fn spawn(start: &[u8], child: bool) -> std::io::Result<(Vec<mio::net::UnixStream>, std::os::unix::net::UnixStream, Running)> {
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    let spec = crate::line::Start::decode(start).ok_or_else(|| std::io::Error::other("a start that doesn't decode"))?;
    let (ctl, ctl_cells) = UnixStream::pair()?;
    let (mut ends, mut theirs) = (vec![], vec![]);
    for _ in 0..spec.set.threads {
        let (a, b) = UnixStream::pair()?;
        a.set_nonblocking(true)?;
        ends.push(mio::net::UnixStream::from_std(a));
        theirs.push(b);
    }
    if !child {
        let cut = theirs.iter().chain([&ctl_cells]).map(UnixStream::try_clone).collect::<std::io::Result<_>>()?;
        let t = std::thread::Builder::new().name("cells".into()).spawn(move || {
            if let Err(e) = serve_spec(spec, theirs, ctl_cells, false) {
                eprintln!("combd     cells: {e}");
            }
        })?;
        return Ok((ends, ctl, Running::Threads(t, cut)));
    }
    // An empty environment, nothing open but the control socket (as its
    // stdin), which brings its loops' sockets and then what it's told first.
    let mut ctl_w = ctl;
    let child = std::process::Command::new(own_exe()).arg("cells").env_clear().stdin(std::process::Stdio::from(OwnedFd::from(ctl_cells))).spawn()?;
    println!("combd     cells in process {}", child.id());
    let fds: Vec<_> = theirs.iter().map(|s| s.as_fd()).collect();
    let mut space = vec![std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
    let mut anc = rustix::net::SendAncillaryBuffer::new(&mut space);
    anc.push(rustix::net::SendAncillaryMessage::ScmRights(&fds));
    rustix::net::sendmsg(&ctl_w, &[std::io::IoSlice::new(&[0])], &mut anc, rustix::net::SendFlags::empty())?;
    // Ours stay open until the child says it has them: a socket that's
    // only in flight can be flushed by the kernel meanwhile (macOS, when
    // another socket closes: a restarted child's lines read as closed).
    let mut got = [0u8; 1];
    ctl_w.set_read_timeout(Some(Duration::from_secs(30)))?;
    ctl_w.read_exact(&mut got).map_err(|e| std::io::Error::other(format!("the cells' process didn't take its sockets: {e}")))?;
    ctl_w.set_read_timeout(None)?;
    drop(theirs);
    ctl_w.write_all(&(start.len() as u32).to_le_bytes())?;
    ctl_w.write_all(start)?;
    Ok((ends, ctl_w, Running::Child(child)))
}

/// `combd cells`: a node's cells, in a process of their own (`start`).
pub fn child() -> ! {
    let code = match child_run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("combd     cells: {e}");
            1
        }
    };
    std::process::exit(code)
}

fn child_run() -> std::io::Result<()> {
    use std::io::Read;
    use std::os::fd::AsFd;
    let mut ctl = std::os::unix::net::UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    // Its loops' sockets (as many as a node has loops: 1024 at most here).
    let mut space = vec![std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1024))];
    let mut anc = rustix::net::RecvAncillaryBuffer::new(&mut space);
    let mut one = [0u8; 1];
    // (macOS has no `CMSG_CLOEXEC`; the child starts no programs anyway.)
    #[cfg(target_os = "linux")]
    let flags = rustix::net::RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = rustix::net::RecvFlags::empty();
    rustix::net::recvmsg(&ctl, &mut [std::io::IoSliceMut::new(&mut one)], &mut anc, flags)?;
    let mut ends = vec![];
    for m in anc.drain() {
        if let rustix::net::RecvAncillaryMessage::ScmRights(fds) = m {
            ends.extend(fds.map(std::os::unix::net::UnixStream::from));
        }
    }
    std::io::Write::write_all(&mut ctl, &[1])?;
    let mut n = [0u8; 4];
    ctl.read_exact(&mut n)?;
    let mut b = vec![0; u32::from_le_bytes(n) as usize];
    ctl.read_exact(&mut b)?;
    let start = crate::line::Start::decode(&b).ok_or_else(|| std::io::Error::other("a start that doesn't decode"))?;
    if start.build != build_id() {
        return Err(std::io::Error::other("another build than the node's: its binary changed under it"));
    }
    if let Some(d) = &start.aot_dir {
        std::env::set_var("COMBD_AOT_DIR", d);
    }
    serve_spec(start, ends, ctl, true)
}

/// The cells, with the engine `start.engine` says. In a `child`, locked
/// down first.
fn serve_spec(start: crate::line::Start, ends: Vec<std::os::unix::net::UnixStream>, ctl: std::os::unix::net::UnixStream, child: bool) -> std::io::Result<()> {
    if ends.len() != start.set.threads {
        return Err(std::io::Error::other(format!("{} sockets for {} loops", ends.len(), start.set.threads)));
    }
    // `<kind>:<n>:<rest>`, the rest (a folder) as it is, colons and all.
    let engine = start.engine.clone();
    let parts: Vec<&str> = engine.splitn(3, ':').collect();
    let bad = || std::io::Error::other(format!("an engine the cells can't make: {engine}"));
    let num = |i: usize| parts.get(i).and_then(|n| n.parse::<u64>().ok()).ok_or_else(bad);
    if child {
        let builds = parts.get(2).filter(|b| parts[0] == "both" && !b.is_empty()).map(Path::new);
        lockdown(&start, parts[0] != "interp", builds)?;
    }
    match parts[0] {
        "interp" => serve(&crate::interp::Interp { max_pages: num(1)? as u32 }, start, ends, ctl),
        #[cfg(feature = "aot-lite")]
        "aot" => serve(&crate::aot::Aot, start, ends, ctl),
        #[cfg(feature = "aot-lite")]
        "both" => {
            let builds = parts.get(2).filter(|b| !b.is_empty()).map(PathBuf::from);
            serve(&crate::both::Both { interp: crate::interp::Interp { max_pages: num(1)? as u32 }, aot: crate::aot::Aot, builds }, start, ends, ctl)
        }
        #[cfg(feature = "wasmtime")]
        "wasmtime" => serve(&crate::wt::Wt::new(num(1)?, num(2).ok().map(|n| n as u32)), start, ends, ctl),
        _ => Err(bad()),
    }
}

/// The child's walls (`combd_wall`), up before it makes its engine or loads
/// a module: its objects' folder read and written, compiled builds only
/// read, and memory made executable only for an engine that loads machine
/// code (`exec`).
fn lockdown(start: &crate::line::Start, exec: bool, builds: Option<&Path>) -> std::io::Result<()> {
    if !start.lock {
        println!("combd     cells not locked down (COMBD_LOCKDOWN=off)");
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        println!("combd     cells not locked down: landlock and seccomp are Linux's");
        return Ok(());
    }
    // SQLite seeds its randomness from `/dev/urandom` (else, quietly, from
    // the time and pid).
    let ro: Vec<&Path> = start.aot_dir.iter().map(PathBuf::as_path).chain(builds).chain([Path::new("/dev/urandom")]).collect();
    let walls = combd_wall::Walls { rw: vec![&start.set.data], ro, exec };
    let locked = combd_wall::lock(&walls).map_err(|e| std::io::Error::other(format!("locking down: {e} (COMBD_LOCKDOWN=off runs the cells without it)")))?;
    println!("combd     cells locked down: landlock {} and seccomp", locked.landlock);
    Ok(())
}

/// The cells: a loop for each line, and deploy checks on the control
/// socket, until the node closes it (and its lines).
fn serve<E>(eng: &E, start: crate::line::Start, ends: Vec<std::os::unix::net::UnixStream>, mut ctl: std::os::unix::net::UnixStream) -> std::io::Result<()>
where
    E: Engine + Sync,
    E::Program: Sync + Send,
{
    use std::io::{Read, Write};
    let (mut loops, mut to, mut says) = (vec![], vec![], vec![]);
    for s in ends {
        let poll = Poll::new()?;
        let waker = Arc::new(mio::Waker::new(poll.registry(), WAKE)?);
        let (tx, rx) = std::sync::mpsc::channel();
        s.set_nonblocking(true)?;
        let (say, said) = std::sync::mpsc::channel();
        loops.push((poll, rx, said, mio::net::UnixStream::from_std(s)));
        says.push((say, waker.clone()));
        to.push((tx, waker));
    }
    let cells = Cells::start(&start.set.data, start.sync_delay, move |back, done| {
        let (tx, waker): &(std::sync::mpsc::Sender<Done>, Arc<mio::Waker>) = &to[back];
        let _ = tx.send(done);
        let _ = waker.wake();
    });
    let progs = Progs::new();
    let cpu = Cpu::new(start.set.cpu_threads, says);
    let (set, cells, progs, cpu) = (&start.set, &cells, &progs, &cpu);
    std::thread::scope(|sc| {
        for n in 0..cpu.threads {
            std::thread::Builder::new().name(format!("cpu-{n}")).spawn_scoped(sc, move || cpu::work(eng, cpu)).expect("CPU thread");
        }
        for (me, (poll, rx, said, s)) in loops.into_iter().enumerate() {
            std::thread::Builder::new()
                .name(format!("cells-{me}"))
                .spawn_scoped(sc, move || {
                    let mut c = CellLoop::new(eng, set, cells, progs, cpu, me);
                    match c.run(End::new(s, usize::MAX), poll, rx, said) {
                        // The node's gone mid-write: as good as closed.
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => {}
                        Err(e) => eprintln!("cells loop stopped: {e}"),
                        Ok(()) => {}
                    }
                })
                .expect("cells thread");
        }
        // Deploy checks, one at a time, until the node closes the socket.
        let mut n = [0u8; 4];
        while ctl.read_exact(&mut n).is_ok() {
            let mut b = vec![0; u32::from_le_bytes(n) as usize];
            if ctl.read_exact(&mut b).is_err() {
                break;
            }
            let answer = match crate::line::Ctl::decode(&b) {
                Some(crate::line::Ctl::Check(d)) => App::from_node(&App::empty(), d).ok_or_else(|| "a check of an app that doesn't hold together".to_string()).and_then(|app| check(eng, progs, &app)),
                None => Err("a check that doesn't decode".into()),
            };
            let mut out = vec![];
            crate::line::Ctl::encode_answer(&answer, &mut out);
            if ctl.write_all(&(out.len() as u32).to_le_bytes()).and_then(|()| ctl.write_all(&out)).is_err() {
                break;
            }
        }
        cpu.close();
    });
    Ok(())
}
