//! Host functions a cell can import: combd's own, plus a small, safe slice of
//! WASI preview 1. Every engine calls these same functions.
//!
//! No files, no network, no sleeping. Output goes to a capped buffer. The clock
//! is coarse on purpose (timing attacks). Anything else answers "not supported".

use crate::line::{CallTo, DbAsk};
use crate::engine::Import;
use crate::store::{Db, MAX_RESULT};
use std::sync::{Arc, Mutex};
use std::io::Read;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What the host keeps for one cell.
#[derive(Default, Clone)]
pub struct HostState {
    pub counter: i64,
    /// The app's env vars (`NAME=value`), for WASI's `environ_get`.
    pub environ: Arc<Vec<Vec<u8>>>,
    /// The last of stdout and stderr (at most `MAX_OUT`), for a crash's line.
    pub out: Vec<u8>,
    /// Where they go as they're written (`applog.rs`), and a line not whole yet.
    pub log: Option<Arc<crate::applog::Log>>,
    pub line: Vec<u8>,
    /// A Durable Object's storage. Cells without it get an error from `sql`.
    pub db: Option<Arc<Mutex<Db>>>,
    /// Its id, as its callers write it (`object_id`).
    pub id: String,
    /// The answer to the last `sql` call, until `sql_read` takes it.
    pub sql_out: Vec<u8>,
    /// The cell changed its alarm in this request.
    pub alarm_dirty: bool,
    /// `tick_every`: the beat this request asked for (0: stop).
    pub tick: Option<u64>,
    /// Host time this request has used so far (`MAX_HOST_TIME`).
    pub host_time: Duration,
    /// How much of the host call it's in went to a log that was slow to take
    /// its lines: not the cell's time. (How much it prints is `applog`'s.)
    pub log_time: Duration,
    /// WebSockets: the object's sockets this request may use, and what it
    /// asked to send or close (the host does it after the output gate).
    pub ws_ids: Vec<u64>,
    pub ws_out: Vec<WsOut>,
    /// The binary message this event carries (`ws_msg` copies it out).
    pub ws_in: Vec<u8>,
    /// Postgres: a call the event loop must do while the cell waits, and the
    /// answer to the last one, until `pg_read` takes it. Only engines that
    /// can pause a cell inside a host call set `can_park`.
    pub pending: Option<DbOp>,
    pub pg_out: Vec<u8>,
    pub can_park: bool,
    /// How many results the waiting import declared (0 or 1).
    pub pending_results: u32,
    /// Event cells: the requests this instance may act for, what this
    /// callback asked for (the loop does it when the callback returns), and
    /// the data that came with the event being handled.
    pub ev_reqs: Vec<u64>,
    pub ev_out: Vec<EvAction>,
    /// The bytes `ev_out` holds: capped as a classic cell's sends are
    /// (`MAX_WS_OUT`), or one callback could queue gigabytes.
    pub ev_bytes: usize,
    pub ev_payload: Vec<u8>,
    pub next_ticket: u64,
    /// A shared database's (`db.rs`): whether it had its migrations.
    pub db_ready: Option<crate::db::Ready>,
    /// A CPU worker's: when to stop it.
    pub stop: Option<Stop>,
}

/// What an object asks of its host with its request's writes: its cell by an
/// import, one of combd's own directly (`builtin.rs`; not while it holds
/// `db`'s lock).
impl HostState {
    /// It returned, or crashed: what it left without a newline is a line.
    pub fn end_line(&mut self) {
        if let Some(log) = &self.log {
            crate::applog::end(log, &mut self.line);
        }
    }

    pub fn set_alarm(&mut self, at: Option<i64>) -> Result<(), String> {
        let db = self.db.as_ref().ok_or("alarm_set: this cell has no storage")?;
        db.lock().unwrap().set_alarm(at).map_err(|e| format!("alarm_set: {e}"))?;
        self.alarm_dirty = true;
        Ok(())
    }

    /// Its id. `None`: too many wait.
    pub fn send_durable(&self, msg: &[u8]) -> Result<Option<u64>, String> {
        let db = self.db.as_ref().ok_or("send_durable: this cell has no storage: only an object can")?;
        if msg.len() > crate::jobs::MAX_MSG {
            return Err("send_durable: over 1 MB".into());
        }
        let due = crate::jobs::first_due(msg, now_ms())?;
        db.lock().unwrap().job_add(msg, due).map_err(|e| format!("send_durable: {e}"))
    }
}

/// When a CPU worker's job must end (`cpu.rs`).
#[derive(Clone, Debug)]
pub struct Stop {
    /// Nobody waits for its answer any more.
    pub gone: Arc<std::sync::atomic::AtomicBool>,
}

impl Stop {
    pub fn check(&self) -> Result<(), String> {
        if self.gone.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("stopped: nobody waits for it any more".into());
        }
        Ok(())
    }
}

/// What an event cell's callback asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum EvAction {
    /// Request `req`'s streaming fetch (its handle) is to do one that doesn't
    /// wait: `Open`, `End`, `Close`.
    Stream(u64, u64, FetchOp),
    /// Answer request `req` (`"200 {...}"`, as a classic cell returns).
    Respond(u64, Vec<u8>),
    /// Start something for request `req`; `on_event(ticket, len)` comes back.
    Async { req: u64, ticket: u64, op: AsyncOp },
    /// Done with a Postgres handle of request `req`.
    PgClose(u64, u64),
    /// `send` to another process: fire and forget.
    Send(Vec<u8>),
    /// Nobody waits for a ticket any more: its place goes to another, and
    /// what comes of it is dropped.
    Cancel(u64, u64),
    /// Request `req`'s answer begins, with this status and these headers.
    Start(u64, Vec<u8>),
    /// Its answer, which has begun, won't be whole.
    Cut(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum AsyncOp {
    /// A streaming fetch's (its handle), that waits: `Write`, `Answer`, `Read`.
    Stream(u64, FetchOp),
    PgOpen(Vec<u8>),
    PgQuery(u64, Vec<u8>),
    Timer(u64),
    /// `call` another process (`DbOp::Call`'s JSON).
    Call(Vec<u8>),
    /// An HTTP request to the outside (`fetch.rs`).
    Fetch(Vec<u8>),
    /// A stream's (`stream_mb`): the next of its request's body, at most
    /// this many bytes; more of its answer's.
    BodyRead(usize),
    AnswerWrite(Vec<u8>),
}

/// What a cell does with a fetch that streams (`fetch.rs`).
#[derive(Clone, Debug, PartialEq)]
pub enum FetchOp {
    /// Begin it: a request's JSON, a newline, and its body.
    Open(Vec<u8>),
    /// More of its request's body, and that's all of it.
    Write(Vec<u8>),
    End,
    /// Its answer's status and headers.
    Answer,
    /// The next of its answer's body, at most this many bytes.
    Read(usize),
    Close,
    /// The rest of the client's body is its request's body; the rest of its
    /// answer is the client's answer. Without the cell, to the end.
    PipeBody,
    PipeAnswer,
}

/// The id of a new streaming fetch. A cell has it without its top bit.
pub fn fetch_id() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    crate::line::FETCH | LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// What one callback may ask for, so a loop in a cell can't flood the host.
const MAX_EV_OUT: usize = 10_000;

/// A Postgres call. The cell waits (paused, no CPU) while the host does it.
#[derive(Clone, Debug, PartialEq)]
pub enum DbOp {
    /// A streaming fetch's, on its handle (0: `Open`, which gives one).
    Stream(u64, FetchOp),
    /// Call another process: `{"to", "id"?, "method"?, "path"?, "body"?,
    /// "timeout_ms"?}`. The result is the answer's length, for `pg_read`:
    /// `{"status", "body"}`, or `{"error"}` (denied, timeout).
    Call(Vec<u8>),
    /// An HTTP request to the outside, and its answer (`fetch.rs`).
    Fetch(Vec<u8>),
    /// Pin a connection: `{"db": binding}`. The result is a handle (0: no;
    /// why is in `pg_read`).
    Open(Vec<u8>),
    /// One statement, `{"db", "q", "p"}`: on a pinned handle, or pooled
    /// (handle 0). The result is the answer's length, for `pg_read`.
    Query(u64, Vec<u8>),
    /// Done with a handle: it rolls back, releases its locks, and goes back.
    Close(u64),
    /// Streams (`stream_mb`): the next bytes of the request, at most this many.
    BodyRead(usize),
    /// The answer's status and headers, sent now, as `handle` returns them.
    AnswerStart(Vec<u8>),
    /// More of the answer's body.
    AnswerWrite(Vec<u8>),
}

/// A WebSocket action a cell asked for.
#[derive(Clone, Debug, PartialEq)]
/// What a request sends out, once it has succeeded (for an object: once
/// its writes are on disk): WebSocket messages, and messages to processes.
pub enum WsOut {
    Send(u64, String),
    Binary(u64, Vec<u8>),
    Close(u64, u16),
    /// `send` to another process (its JSON).
    Message(Vec<u8>),
    /// A durable send, on its way (again): `jobs.rs`.
    Job(crate::jobs::Job),
    /// A source's object ran here: its node may read (`source.rs`).
    Source,
    /// What an object waits on while it takes other requests
    /// (`max_concurrent`): a `call`, a query, a `fetch`, and where its
    /// answer goes.
    Call(CallTo, Vec<u8>),
    Db(CallTo, DbAsk),
}

impl WsOut {
    pub fn id(&self) -> u64 {
        match self {
            WsOut::Send(id, _) | WsOut::Binary(id, _) | WsOut::Close(id, _) => *id,
            WsOut::Message(_) | WsOut::Job(_) | WsOut::Source | WsOut::Call(..) | WsOut::Db(..) => 0,
        }
    }
    pub fn len(&self) -> usize {
        match self {
            WsOut::Send(_, m) => m.len(),
            WsOut::Binary(_, b) | WsOut::Message(b) | WsOut::Call(_, b) => b.len(),
            WsOut::Db(_, DbAsk::Open(b) | DbAsk::Query(b) | DbAsk::QueryOn(_, b) | DbAsk::Fetch(b)) => b.len(),
            WsOut::Job(j) => j.msg.len(),
            WsOut::Close(..) | WsOut::Source => 0,
        }
    }
}

/// What one request may queue to send, in all. A broadcast loop copies its
/// message once per socket; this keeps that bounded.
pub const MAX_WS_OUT: usize = 16 << 20;

/// The host time one request may use. The cell's fuel counts its own
/// instructions, not ours, so a cell looping over `sql` would otherwise cost
/// it almost nothing; past this, its host calls crash it.
pub const MAX_HOST_TIME: Duration = Duration::from_secs(1);

const MAX_OUT: usize = 64 * 1024;
/// Buffers per `fd_write`, as POSIX's usual IOV_MAX.
const MAX_IOVS: u32 = 1024;
const MAX_RANDOM: u32 = 64 * 1024;
/// Clocks are rounded down to this many nanoseconds (1 ms).
const CLOCK_GRAIN: u64 = 1_000_000;

/// Guest memory, as the host sees it.
pub trait Mem {
    fn read(&self, ptr: u32, len: u32) -> Option<Vec<u8>>;
    fn write(&mut self, ptr: u32, bytes: &[u8]) -> bool;
}

const OK: u64 = 0;
const EBADF: u64 = 8;
const EFAULT: u64 = 21;
const EINVAL: u64 = 28;
const ENOSYS: u64 = 52;
const ENOTCAPABLE: u64 = 76;

/// Run import `imp`. `Err` means the cell must crash.
///
/// A cell declares the types of its own imports, so `args` may be shorter
/// than the function really takes: never index it directly (a cell that
/// imported `sql` with no parameters used to panic the host).
pub fn call(imp: &Import, args: &[u64], mem: &mut dyn Mem, st: &mut HostState) -> Result<Vec<u64>, String> {
    if st.host_time > MAX_HOST_TIME {
        return Err(format!("this request used more than {MAX_HOST_TIME:?} of host time"));
    }
    let t = Instant::now();
    let r = run(imp, args, mem, st);
    st.host_time += t.elapsed().saturating_sub(std::mem::take(&mut st.log_time));
    r
}

fn run(imp: &Import, args: &[u64], mem: &mut dyn Mem, st: &mut HostState) -> Result<Vec<u64>, String> {
    let arg = |i: usize| args.get(i).copied().ok_or_else(|| format!("{}.{}: too few arguments", imp.module, imp.name));
    let r = match (imp.module.as_str(), imp.name.as_str()) {
        ("combd", "counter_incr") => {
            st.counter += 1;
            st.counter as u64
        }
        // Storage: `sql(ptr, len)` runs one statement and returns the answer's
        // length; `sql_read(ptr)` copies the answer into the cell.
        ("combd", "sql") => {
            let len = (arg(1)? as u32).min(MAX_RESULT as u32 + 1);
            let req = mem.read(arg(0)? as u32, len).ok_or("sql: bad pointer")?;
            st.sql_out = match &st.db {
                Some(db) => {
                    let db = db.lock().unwrap();
                    let out = db.exec_json(&req);
                    // SQLite rolls the whole transaction back on some errors
                    // (out of space, interrupted). The request's earlier
                    // writes are gone, so it can't go on: crash it, and it
                    // fails as a whole, as the database now says.
                    if !db.in_transaction() {
                        return Err("sql: the request's transaction was rolled back (out of space, or too slow)".into());
                    }
                    out
                }
                None => br#"{"error":"this cell has no storage"}"#.to_vec(),
            };
            st.sql_out.len() as u64
        }
        ("combd", "sql_read") => {
            let out = std::mem::take(&mut st.sql_out);
            if !mem.write(arg(0)? as u32, &out) {
                return Err("sql_read: bad pointer".into());
            }
            0
        }
        // The objects combd ships (`builtin.rs`): `builtin(config, config_len,
        // req, req_len)` is the answer's length, for `sql_read`.
        ("combd", "builtin") => {
            let read = |p: u64, l: u64| mem.read(p as u32, l as u32).ok_or("builtin: bad pointer");
            let (config, req) = (read(arg(0)?, arg(1)?)?, read(arg(2)?, arg(3)?)?);
            st.sql_out = crate::builtin::run(st, &config, &req)?;
            st.sql_out.len() as u64
        }
        // Wall clock in ms, as coarse as the WASI clock.
        ("combd", "now_ms") => now_ms() as u64,
        // Alarms: `alarm_set(at_ms)` (0 or less clears it), `alarm_get()` (-1: none).
        // They change the object's storage, so they commit with the request.
        ("combd", "alarm_set") => {
            let at = arg(0)? as i64;
            st.set_alarm((at > 0).then_some(at))?;
            0
        }
        // `tick_every(ms)`: an object's beat, in memory: `TICK / <n>` every
        // `ms` (10 ms to 60 s; 0 stops it). Nothing is written to disk, so
        // a crash or a move to another node stops it until the object asks
        // again. For game loops, not for work that must happen: that's
        // `alarm_set`.
        ("combd", "tick_every") => {
            if st.db.is_none() {
                return Err("tick_every: only an object can tick".into());
            }
            let ms = arg(0)?;
            st.tick = Some(if ms == 0 { 0 } else { ms.clamp(10, 60_000) });
            0
        }
        ("combd", "alarm_get") => {
            let db = st.db.as_ref().ok_or("alarm_get: this cell has no storage")?;
            db.lock().unwrap().alarm().unwrap_or(-1) as u64
        }
        // WebSockets: `ws_send(id, ptr, len)` queues a text message,
        // `ws_close(id, code)` closes one, `ws_list(ptr, cap)` writes the
        // object's socket ids (u64, little-endian) and returns how many there
        // are. 0 is OK; 1: no such socket; 2: too big, or not UTF-8.
        // (No early `return Ok(..)` here: the result must go through the
        // check at the end, which matches the import's declared type.)
        // `ws_send_binary` is the same, for bytes; `ws_msg(ptr)` copies this
        // event's binary message (its length is in the event) into the cell.
        ("combd", name @ ("ws_send" | "ws_send_binary")) => {
            let (id, len) = (arg(0)?, arg(2)? as u32);
            let queued: usize = st.ws_out.iter().map(WsOut::len).sum();
            if !st.ws_ids.contains(&id) {
                1
            } else if len as usize > crate::ws::MAX_MESSAGE || queued + len as usize > MAX_WS_OUT {
                2
            } else {
                let bytes = mem.read(arg(1)? as u32, len).ok_or("ws_send: bad pointer")?;
                if name == "ws_send_binary" {
                    st.ws_out.push(WsOut::Binary(id, bytes));
                    0
                } else {
                    match String::from_utf8(bytes) {
                        Ok(m) => {
                            st.ws_out.push(WsOut::Send(id, m));
                            0
                        }
                        Err(_) => 2,
                    }
                }
            }
        }
        ("combd", "ws_msg") => {
            let msg = std::mem::take(&mut st.ws_in);
            if !mem.write(arg(0)? as u32, &msg) {
                return Err("ws_msg: bad pointer".into());
            }
            0
        }
        ("combd", "ws_close") => {
            let id = arg(0)?;
            // Codes a server may send: 1000, or 3000 to 4999 (RFC 6455).
            let code = arg(1)? as u32;
            let code = if code == 1000 || (3000..5000).contains(&code) { code as u16 } else { 1000 };
            if st.ws_ids.contains(&id) {
                st.ws_out.push(WsOut::Close(id, code));
                0
            } else {
                1
            }
        }
        ("combd", "ws_list") => {
            let (ptr, cap) = (arg(0)? as u32, arg(1)? as u32);
            let ids: Vec<u8> = st.ws_ids.iter().take(cap as usize).flat_map(|i| i.to_le_bytes()).collect();
            if !mem.write(ptr, &ids) {
                return Err("ws_list: bad pointer".into());
            }
            st.ws_ids.len() as u64
        }
        // Postgres (`pg.rs`): `pg_open(ptr, len)`, `pg_query(handle, ptr,
        // len)`, `pg_close(handle)` wait for the host; `pg_read(ptr)` copies
        // the last answer out.
        // Processes: `call(ptr, len)` waits for the answer (its length is
        // the result; `pg_read` copies it), and so does `fetch`; `send(ptr, len)` queues a message
        // that goes out only if this request succeeds (1: queued, 0: too much).
        ("combd", "send") => {
            let len = arg(1)? as usize;
            let queued: usize = st.ws_out.iter().map(WsOut::len).sum();
            if len > 1 << 20 || queued + len > MAX_WS_OUT {
                0
            } else {
                st.ws_out.push(WsOut::Message(mem.read(arg(0)? as u32, len as u32).ok_or("send: bad pointer")?));
                1
            }
        }
        // `send_durable(ptr, len)`: the same message, kept in the object's
        // storage with this request's writes, and sent until it's answered
        // with a 2xx (`jobs.rs`). Its id is the result; 0: too many wait.
        ("combd", "send_durable") => {
            let len = arg(1)?;
            if len > crate::jobs::MAX_MSG as u64 {
                return Err("send_durable: over 1 MB".into());
            }
            let msg = mem.read(arg(0)? as u32, len as u32).ok_or("send_durable: bad pointer")?;
            st.send_durable(&msg)?.unwrap_or(0)
        }
        // `object_id(ptr, cap)`: this object's own id, cut to `cap` bytes.
        // Its whole length; 0: not an object.
        ("combd", "object_id") => {
            let n = st.id.len().min(arg(1)? as u32 as usize);
            if !mem.write(arg(0)? as u32, &st.id.as_bytes()[..n]) {
                return Err("object_id: bad pointer".into());
            }
            st.id.len() as u64
        }
        // `unsend(id)`: take back one that hasn't gone yet. 1: it never will;
        // 0: too late.
        ("combd", "unsend") => {
            let db = st.db.as_ref().ok_or("unsend: this cell has no storage: only an object can")?;
            let id = arg(0)? as i64;
            let gone = db.lock().unwrap().job_cancel(id).map_err(|e| format!("unsend: {e}"))?;
            gone as u64
        }
        ("combd", name @ ("pg_open" | "pg_query" | "pg_close" | "call" | "fetch")) => {
            if !st.can_park {
                return Err(format!("{name}: this engine can't wait on the host yet"));
            }
            // It would wait inside a transaction, with others' requests held up.
            if st.db.is_some() && !st.ev_reqs.is_empty() {
                return Err(format!("{name}: an object with max_concurrent waits with {name}_async (combd-sdk's `task`)"));
            }
            let req = |p: u64, l: u64| -> Result<Vec<u8>, String> {
                if l > if matches!(name, "fetch" | "pg_query") { crate::fetch::MAX_ASK as u64 } else { 1 << 20 } {
                    return Err(format!("{name}: request too large"));
                }
                mem.read(p as u32, l as u32).ok_or_else(|| format!("{name}: bad pointer"))
            };
            st.pending = Some(match name {
                "pg_open" => DbOp::Open(req(arg(0)?, arg(1)?)?),
                "pg_query" => DbOp::Query(arg(0)?, req(arg(1)?, arg(2)?)?),
                "call" => DbOp::Call(req(arg(0)?, arg(1)?)?),
                "fetch" => DbOp::Fetch(req(arg(0)?, arg(1)?)?),
                _ => DbOp::Close(arg(0)?),
            });
            0 // the real result comes when the host is done
        }
        // Streams, for a process with `stream_mb`. Each waits as a query
        // does. `body_read(cap)`: how many bytes came (`pg_read` copies them
        // out), 0 at the body's end, -1 if it was cut off. `answer_start(ptr,
        // len)`, then `answer_write(ptr, len)` as often as it takes; -1: the
        // client is gone.
        ("combd", name @ ("body_read" | "answer_start" | "answer_write")) => {
            if !st.can_park {
                return Err(format!("{name}: this engine can't wait on the host yet"));
            }
            // A stream may go on for as long as bytes move, so its host time
            // starts over (a worker's: an object's transaction is limited).
            if st.db.is_none() {
                st.host_time = Duration::ZERO;
            }
            st.pending = Some(if name == "body_read" {
                DbOp::BodyRead(arg(0)? as u32 as usize)
            } else {
                let len = arg(1)? as u32;
                if len > 1 << 20 {
                    return Err(format!("{name}: more than 1 MiB at once"));
                }
                let b = mem.read(arg(0)? as u32, len).ok_or_else(|| format!("{name}: bad pointer"))?;
                if name == "answer_start" { DbOp::AnswerStart(b) } else { DbOp::AnswerWrite(b) }
            });
            0 // the real result comes when the host is done
        }
        // A fetch that streams. `fetch_open(ptr, len)`: a handle, its
        // request's as a database's is (0: it can't have one). `fetch_write(h,
        // ptr, len)`: more of the request's body, and `fetch_end(h)`: all of
        // it; `fetch_answer(h)`: the same, and the answer's head, for `pg_read`;
        // `fetch_read(h, cap)`: as `body_read`; `fetch_close(h)`: done with.
        // `pipe_body(h)`: the rest of the client's body goes there, and its
        // end; `pipe_answer(h)`: the rest of its answer goes to the client
        // (after `answer_start`), and goes on when the cell is done.
        // -1: it's over, or there's no such fetch.
        ("combd", name @ ("fetch_open" | "fetch_write" | "fetch_end" | "fetch_answer" | "fetch_read" | "fetch_close" | "pipe_body" | "pipe_answer")) => {
            if !st.can_park {
                return Err(format!("{name}: this engine can't wait on the host yet"));
            }
            let read = |p: u64, l: u64, max: usize| {
                if l as u32 as usize > max {
                    return Err(format!("{name}: too much at once"));
                }
                mem.read(p as u32, l as u32).ok_or_else(|| format!("{name}: bad pointer"))
            };
            // (As for a client's stream, above.)
            if st.db.is_none() && matches!(name, "fetch_write" | "fetch_answer" | "fetch_read") {
                st.host_time = Duration::ZERO;
            }
            st.pending = Some(match name {
                "fetch_open" => DbOp::Stream(0, FetchOp::Open(read(arg(0)?, arg(1)?, crate::fetch::MAX_ASK)?)),
                _ => DbOp::Stream(arg(0)? | crate::line::FETCH, match name {
                    "fetch_write" => FetchOp::Write(read(arg(1)?, arg(2)?, 1 << 20)?),
                    "fetch_end" => FetchOp::End,
                    "fetch_answer" => FetchOp::Answer,
                    "fetch_read" => FetchOp::Read(arg(1)? as u32 as usize),
                    "pipe_body" => FetchOp::PipeBody,
                    "pipe_answer" => FetchOp::PipeAnswer,
                    _ => FetchOp::Close,
                }),
            });
            0 // the real result comes when the host is done
        }
        // `pg_read(ptr, cap)`: at most `cap` bytes; returns how many.
        ("combd", "pg_read") => {
            let out = std::mem::take(&mut st.pg_out);
            let n = out.len().min(arg(1)? as usize);
            if !mem.write(arg(0)? as u32, &out[..n]) {
                return Err("pg_read: bad pointer".into());
            }
            n as u64
        }
        // Event cells (one instance, many requests at once, like Node):
        // `respond(req, ptr, len)` answers a request, now or later, and work
        // may go on after it (waitUntil). Anything that waits returns a
        // ticket at once, and `on_event(ticket, len)` comes back with its
        // data, read by `ev_read(ptr, cap)`. A ticket of 0: unknown request.
        // `cancel_async(req, ticket)`: it needn't come back.
        // Streams (`stream_mb`): `body_read_async(req, cap)` and
        // `answer_write_async(req, ptr, len)`, one of each at a time. Their
        // data starts with how it went: 0, done (the body's bytes follow);
        // 1, that was all of the body; 2, the client is gone.
        // `answer_start_async(req, ptr, len)` begins the answer, `respond`
        // ends it, and `answer_cut_async(req)` says it won't be whole.
        // A fetch that streams: `fetch_open_async(req, ptr, len)` gives its
        // handle at once, and `fetch_end_async(req, h)` and
        // `fetch_close_async(req, h)` don't wait. `fetch_write_async(req, h,
        // ptr, len)` and `fetch_read_async(req, h, cap)` are as the body's,
        // and `fetch_answer_async(req, h)`'s data is as `fetch_async`'s.
        // `pipe_body_async(req, h)` and `pipe_answer_async(req, h)` don't
        // wait: what can't be piped breaks off.
        ("combd", name @ ("body_read_async" | "answer_start_async" | "answer_write_async" | "answer_cut_async" | "respond" | "pg_open_async" | "pg_query_async" | "pg_close_async" | "timer_async" | "call_async" | "send_async" | "fetch_async" | "cancel_async" | "fetch_open_async" | "fetch_write_async" | "fetch_end_async" | "fetch_answer_async" | "fetch_read_async" | "fetch_close_async" | "pipe_body_async" | "pipe_answer_async")) => {
            let req = arg(0)?;
            if !st.ev_reqs.contains(&req) {
                0
            } else if st.ev_out.len() >= MAX_EV_OUT {
                return Err(format!("{name}: too many at once"));
            } else {
                let len = match name {
                    "pg_query_async" | "fetch_write_async" => arg(3)?,
                    "respond" | "pg_open_async" | "call_async" | "send_async" | "fetch_async" | "fetch_open_async" | "answer_start_async" | "answer_write_async" => arg(2)?,
                    _ => 0,
                };
                if st.ev_bytes.saturating_add(len as usize) > MAX_WS_OUT {
                    return Err(format!("{name}: too much at once"));
                }
                st.ev_bytes += len as usize;
                let read = |p: u64, l: u64, max: usize| -> Result<Vec<u8>, String> {
                    if l as usize > max {
                        return Err(format!("{name}: too large"));
                    }
                    mem.read(p as u32, l as u32).ok_or_else(|| format!("{name}: bad pointer"))
                };
                let ticket = |op: AsyncOp, st: &mut HostState| {
                    st.next_ticket += 1;
                    st.ev_out.push(EvAction::Async { req, ticket: st.next_ticket, op });
                    st.next_ticket
                };
                match name {
                    "respond" => {
                        let answer = read(arg(1)?, arg(2)?, crate::store::MAX_RESULT)?;
                        st.ev_out.push(EvAction::Respond(req, answer));
                        1
                    }
                    "pg_open_async" => ticket(AsyncOp::PgOpen(read(arg(1)?, arg(2)?, 1 << 20)?), st),
                    "pg_query_async" => ticket(AsyncOp::PgQuery(arg(1)?, read(arg(2)?, arg(3)?, crate::fetch::MAX_ASK)?), st),
                    "call_async" => ticket(AsyncOp::Call(read(arg(1)?, arg(2)?, 1 << 20)?), st),
                    "fetch_async" => ticket(AsyncOp::Fetch(read(arg(1)?, arg(2)?, crate::fetch::MAX_ASK)?), st),
                    "body_read_async" => ticket(AsyncOp::BodyRead(arg(1)? as u32 as usize), st),
                    "answer_write_async" => ticket(AsyncOp::AnswerWrite(read(arg(1)?, arg(2)?, 1 << 20)?), st),
                    "answer_start_async" => {
                        st.ev_out.push(EvAction::Start(req, read(arg(1)?, arg(2)?, 1 << 20)?));
                        1
                    }
                    "answer_cut_async" => {
                        st.ev_out.push(EvAction::Cut(req));
                        1
                    }
                    "cancel_async" => {
                        st.ev_out.push(EvAction::Cancel(req, arg(1)?));
                        1
                    }
                    "send_async" => {
                        st.ev_out.push(EvAction::Send(read(arg(1)?, arg(2)?, 1 << 20)?));
                        1
                    }
                    // (An object's bodies are whole, both ways.)
                    "fetch_open_async" if st.db.is_some() => 0,
                    "fetch_open_async" => {
                        let (msg, h) = (read(arg(1)?, arg(2)?, crate::fetch::MAX_ASK)?, fetch_id());
                        st.ev_out.push(EvAction::Stream(req, h, FetchOp::Open(msg)));
                        h ^ crate::line::FETCH
                    }
                    "fetch_write_async" | "fetch_answer_async" | "fetch_read_async" => {
                        let op = match name {
                            "fetch_write_async" => FetchOp::Write(read(arg(2)?, arg(3)?, 1 << 20)?),
                            "fetch_read_async" => FetchOp::Read(arg(2)? as u32 as usize),
                            _ => FetchOp::Answer,
                        };
                        ticket(AsyncOp::Stream(arg(1)? | crate::line::FETCH, op), st)
                    }
                    "fetch_end_async" | "fetch_close_async" | "pipe_body_async" | "pipe_answer_async" => {
                        let op = match name {
                            "fetch_end_async" => FetchOp::End,
                            "pipe_body_async" => FetchOp::PipeBody,
                            "pipe_answer_async" => FetchOp::PipeAnswer,
                            _ => FetchOp::Close,
                        };
                        st.ev_out.push(EvAction::Stream(req, arg(1)? | crate::line::FETCH, op));
                        1
                    }
                    "pg_close_async" => {
                        st.ev_out.push(EvAction::PgClose(req, arg(1)?));
                        1
                    }
                    _ => ticket(AsyncOp::Timer(arg(1)?.min(30_000)), st),
                }
            }
        }
        ("combd", "ev_read") => {
            let n = st.ev_payload.len().min(arg(1)? as usize);
            if !mem.write(arg(0)? as u32, &st.ev_payload[..n]) {
                return Err("ev_read: bad pointer".into());
            }
            n as u64
        }
        ("env", "abort") => return Err("abort".into()),
        ("wasi_snapshot_preview1", "proc_exit") => return Err(format!("exit {}", arg(0)? as i32)),
        ("wasi_snapshot_preview1", name) => wasi(name, args, mem, st).ok_or_else(|| format!("wasi {name}: too few arguments"))?,
        (m, n) => return Err(format!("unknown import {m}.{n}")),
    };
    Ok(if imp.results == 0 { vec![] } else { vec![r] })
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn put(mem: &mut dyn Mem, ptr: u32, bytes: &[u8]) -> u64 {
    if mem.write(ptr, bytes) { OK } else { EFAULT }
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

/// `None`: too few arguments.
fn wasi(name: &str, a: &[u64], mem: &mut dyn Mem, st: &mut HostState) -> Option<u64> {
    // Every function below reads at most its first four arguments.
    let n = match name {
        "fd_write" | "fd_read" => 4,
        "clock_time_get" => 3,
        "random_get" | "clock_res_get" | "args_sizes_get" | "environ_sizes_get" | "environ_get" => 2,
        _ => 0,
    };
    (a.len() >= n).then(|| wasi_run(name, a, mem, st))
}

fn wasi_run(name: &str, a: &[u64], mem: &mut dyn Mem, st: &mut HostState) -> u64 {
    let arg = |i: usize| a[i] as u32;
    match name {
        "fd_write" => {
            if arg(0) != 1 && arg(0) != 2 {
                return EBADF;
            }
            if arg(2) > MAX_IOVS {
                return EINVAL;
            }
            let Some(iovs) = mem.read(arg(1), arg(2) * 8) else { return EFAULT };
            let mut total = 0u32;
            for iov in iovs.chunks_exact(8) {
                // At most `MAX_OUT / 2` a call, as WASI allows (the caller
                // writes the rest with another): the cell's fuel doesn't pay
                // for host time, and a buffer can be all of memory.
                let len = u32_at(iov, 4).min((MAX_OUT / 2) as u32 - total);
                let Some(bytes) = mem.read(u32_at(iov, 0), len) else { return EFAULT };
                if st.out.len() + bytes.len() > MAX_OUT {
                    st.out.drain(..st.out.len() - MAX_OUT / 2);
                }
                st.out.extend_from_slice(&bytes);
                if let Some(log) = &st.log {
                    st.log_time += crate::applog::print(log, &mut st.line, &bytes);
                }
                total += len;
            }
            put(mem, arg(3), &total.to_le_bytes())
        }
        // stdin is always empty.
        "fd_read" if arg(0) == 0 => put(mem, arg(3), &0u32.to_le_bytes()),
        "random_get" => {
            if arg(1) > MAX_RANDOM {
                return EINVAL;
            }
            let mut b = vec![0u8; arg(1) as usize];
            match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)) {
                Ok(()) => put(mem, arg(0), &b),
                Err(_) => ENOSYS,
            }
        }
        "clock_time_get" => {
            static START: OnceLock<Instant> = OnceLock::new();
            let ns = match arg(0) {
                0 => SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
                1..=3 => START.get_or_init(Instant::now).elapsed().as_nanos() as u64,
                _ => return EINVAL,
            };
            put(mem, arg(2), &(ns / CLOCK_GRAIN * CLOCK_GRAIN).to_le_bytes())
        }
        "clock_res_get" => put(mem, arg(1), &CLOCK_GRAIN.to_le_bytes()),
        "args_sizes_get" => match put(mem, arg(0), &0u32.to_le_bytes()) {
            OK => put(mem, arg(1), &0u32.to_le_bytes()),
            err => err,
        },
        // Each var is `NAME=value\0`; `environ_get(ptrs, buf)` writes one
        // pointer per var into `ptrs`, and the strings into `buf`.
        "environ_sizes_get" => {
            let size: usize = st.environ.iter().map(|e| e.len() + 1).sum();
            match put(mem, arg(0), &(st.environ.len() as u32).to_le_bytes()) {
                OK => put(mem, arg(1), &(size as u32).to_le_bytes()),
                err => err,
            }
        }
        "environ_get" => {
            let (mut ptrs, mut buf) = (arg(0), arg(1));
            for e in st.environ.iter() {
                let mut z = e.clone();
                z.push(0);
                if put(mem, ptrs, &buf.to_le_bytes()) != OK || put(mem, buf, &z) != OK {
                    return EFAULT;
                }
                ptrs = ptrs.wrapping_add(4);
                buf = buf.wrapping_add(z.len() as u32);
            }
            OK
        }
        "sched_yield" => OK,
        // No folder was opened for it. (Said another way, as "not
        // supported", libc's first look at any file ends the program.)
        "fd_prestat_get" | "fd_prestat_dir_name" => EBADF,
        "args_get" => OK,
        n if n.starts_with("path_") => ENOTCAPABLE,
        _ => ENOSYS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads give `len` zero bytes; writes land nowhere.
    struct Fake;
    impl Mem for Fake {
        fn read(&self, _: u32, len: u32) -> Option<Vec<u8>> {
            Some(vec![0; len as usize])
        }
        fn write(&mut self, _: u32, _: &[u8]) -> bool {
            true
        }
    }

    /// An event cell's callback can queue only as many bytes as a classic
    /// cell can send (`MAX_WS_OUT`), not 10,000 messages of a megabyte each
    /// (it once could: one callback took a node's memory).
    #[test]
    fn a_callback_queues_at_most_max_ws_out() {
        let send_async = Import { module: "combd".into(), name: "send_async".into(), results: 1 };
        let mut st = HostState { ev_reqs: vec![1], ..HostState::default() };
        let per = 1u64 << 20;
        let mut queued = 0;
        while call(&send_async, &[1, 0, per], &mut Fake, &mut st).is_ok() {
            queued += per as usize;
            assert!(queued <= MAX_WS_OUT, "queued {queued} bytes");
        }
        assert_eq!(queued, MAX_WS_OUT);
        // A statement may be as big as a request to the outside, and counts
        // the same.
        let query = Import { module: "combd".into(), name: "pg_query_async".into(), results: 1 };
        let most = crate::fetch::MAX_ASK as u64;
        st.ev_bytes = 0;
        assert!(call(&query, &[1, 0, 0, most + 1], &mut Fake, &mut st).unwrap_err().contains("too large"));
        st.ev_bytes = 0;
        assert!(call(&query, &[1, 0, 0, most], &mut Fake, &mut st).is_ok());
        assert!(call(&query, &[1, 0, 0, most], &mut Fake, &mut st).unwrap_err().contains("too much at once"));
        let wait = Import { name: "pg_query".into(), ..query };
        let mut plain = HostState { can_park: true, ..HostState::default() };
        assert!(call(&wait, &[0, 0, most], &mut Fake, &mut plain).is_ok());
        assert!(call(&wait, &[0, 0, most + 1], &mut Fake, &mut plain).unwrap_err().contains("too large"));
        // The next callback starts from nothing (the loop resets `ev_bytes`).
        st.ev_bytes = 0;
        assert!(call(&send_async, &[1, 0, per], &mut Fake, &mut st).is_ok());
    }
}
