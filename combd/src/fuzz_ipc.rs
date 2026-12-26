//! Fuzzing the line from the node's side: the cells' process runs anyone's
//! code, so the node reads what a hostile one could write. `combd fuzz-ipc
//! N [seed]` runs a node whose cells are fake: each loop's line goes here
//! instead, and N messages go back up it, made from what the node sent
//! (its tokens, names, sockets, calls, activations) or made up, right and
//! wrong, while clients ask the node for things. It checks:
//! - the node never panics,
//! - it never stalls: its own check (`/_combd/ping`) answers within `SLOW`
//!   all along,
//! - each loop keeps reading its line,
//! - in a fleet, nothing is in the bucket under a key the cells made up,
//! - and last, bytes that don't decode close only the line they came on
//!   (a real node's cells are stopped then, and start again), and the node
//!   goes on. So does a word a stream's state doesn't allow (seeds 3, 7, 11,
//!   ..., which have a route whose bodies are streams).
//!
//! What a cordon may name (its own tenants' objects, sockets, and
//! handles) is checked once there's more than one (plan.md, step 5).

use crate::msg::{CellReq, Reply};
use crate::app::App;
use crate::cells::Counts;
use crate::engine::Kind;
use crate::host::WsOut;
use crate::http::{self, Origin};
use crate::line::{Asked, CallTo, DbAsk, Down, Up};
use crate::sim::Rng;
use crate::stream::End;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The node's own check answers within this, however hostile its cells.
pub const SLOW: Duration = Duration::from_millis(500);
/// How long to wait for what must happen, however busy the machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// Where fake cells say an object's image goes in the bucket: the node must
/// put it under the key it asked for, or not at all.
const STRAY: &str = "stray/";

/// What the node has said to its cells, to make messages it will take
/// for real ones.
#[derive(Default)]
struct Seen {
    tokens: Vec<u64>,
    names: Vec<String>,
    socks: Vec<u64>,
    calls: Vec<CallTo>,
    acts: Vec<u64>,
    /// The fleet core's requests (`Origin::Fleet`), which `Ran` answers.
    reqs: Vec<u64>,
    procs: Vec<usize>,
    /// Requests the node said to stop.
    stops: u64,
    /// The streams under way: the line each is on, and its token.
    flows: Vec<(usize, u64, Flow)>,
}

/// A stream as its cell has it: what of its body came and isn't read, and
/// what of its answer went and isn't taken.
#[derive(Default, Clone)]
struct Flow {
    unread: usize,
    started: bool,
    out: usize,
}

/// The next word on some stream of line `k`: any its state allows (one it doesn't
/// closes the line, as it should: see the end of `run`). `None`: there's
/// none, or nothing to say.
fn flow_up(r: &mut Rng, seen: &mut Seen, k: usize) -> Option<Up> {
    if r.chance(0.1) {
        // A stream there never was, or that's over.
        let token = 1 << 60 | num(r);
        return Some(Up::AnswerBytes { token, bytes: bytes(r) });
    }
    let mine: Vec<usize> = (0..seen.flows.len()).rev().filter(|&i| seen.flows[i].0 == k).take(8).collect();
    let i = *mine.get(r.below(mine.len().max(1) as u64) as usize)?;
    let (_, token, f) = &mut seen.flows[i];
    let token = *token;
    match r.below(8) {
        0..=2 if f.unread > 0 => {
            let n = 1 + r.below(f.unread as u64) as usize;
            f.unread -= n;
            Some(Up::BodyMore { token, n })
        }
        3 if !f.started => {
            f.started = true;
            Some(Up::AnswerStart { token, reply: Reply { body: vec![], ..reply(r) } })
        }
        4..=6 if f.started => {
            let mut bytes = bytes(r);
            bytes.truncate(crate::stream::WINDOW - f.out);
            f.out += bytes.len();
            Some(Up::AnswerBytes { token, bytes })
        }
        7 if f.started => {
            seen.flows.remove(i);
            Some(Up::AnswerEnd { token, end: if r.chance(0.7) { End::Whole } else { End::Cut } })
        }
        // Or it answers whole, whatever has come.
        7 if r.chance(0.2) => {
            seen.flows.remove(i);
            Some(Up::Answer { token, reply: reply(r) })
        }
        _ => None,
    }
}

pub struct Stats {
    pub sent: u64,
    pub answered: u64,
    pub streamed: u64,
    pub stopped: u64,
    pub slowest: Duration,
    pub problems: Vec<String>,
}

static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Read one framed message (its length, then it), as the node sends them.
fn read_frame(s: &mut UnixStream) -> Option<Vec<u8>> {
    let mut n = [0u8; 4];
    s.read_exact(&mut n).ok()?;
    let mut b = vec![0; u32::from_le_bytes(n) as usize];
    s.read_exact(&mut b).ok()?;
    Some(b)
}

fn learn(seen: &Mutex<Seen>, k: usize, m: &Down) {
    let mut g = seen.lock().unwrap();
    let s = &mut *g;
    let mut name = |n: &String| {
        if s.names.len() < 1000 && !s.names.contains(n) {
            s.names.push(n.clone());
        }
    };
    match m {
        Down::Run { origin, name: n, .. } => {
            name(n);
            match origin {
                Origin::Token(t) => s.tokens.push(*t),
                Origin::Fleet(r) => s.reqs.push(*r),
                _ => {}
            }
        }
        Down::Stop(all) => s.stops += all.len() as u64,
        Down::Worker { origin, proc, stream, .. } => {
            s.procs.push(*proc);
            if let Origin::Token(t) = origin {
                s.tokens.push(*t);
                if *stream {
                    s.flows.push((k, *t, Flow::default()));
                    let over = s.flows.len().saturating_sub(200);
                    s.flows.drain(..over);
                }
            }
        }
        Down::Session { name: n, sock, proc } => {
            name(n);
            s.socks.push(*sock);
            s.procs.push(*proc);
        }
        Down::SockOpen(id) | Down::SockGone(id) => s.socks.push(*id),
        Down::SockLost { name: n, sock } | Down::SockClosed { name: n, sock } => {
            name(n);
            s.socks.push(*sock);
        }
        Down::Back { to, .. } => s.calls.push(*to),
        Down::Seal { name: n, act, .. } | Down::Restore { name: n, act, .. } => {
            name(n);
            s.acts.push(*act);
        }
        Down::Drop { name: n } => name(n),
        Down::Body { token, bytes } => {
            if let Some((.., f)) = s.flows.iter_mut().find(|f| (f.0, f.1) == (k, *token)) {
                f.unread += bytes.len();
            }
        }
        Down::AnswerMore { token, n } => {
            if let Some((.., f)) = s.flows.iter_mut().find(|f| (f.0, f.1) == (k, *token)) {
                f.out = f.out.saturating_sub(*n);
            }
        }
        _ => {}
    }
    for v in [&mut s.tokens, &mut s.socks, &mut s.acts, &mut s.reqs] {
        if v.len() > 1000 {
            v.drain(..500);
        }
    }
}

fn pick<T: Clone>(r: &mut Rng, known: &[T], made: impl FnOnce(&mut Rng) -> T) -> T {
    if !known.is_empty() && r.chance(0.7) {
        known[r.below(known.len() as u64) as usize].clone()
    } else {
        made(r)
    }
}

fn num(r: &mut Rng) -> u64 {
    match r.below(5) {
        0 => 0,
        1 => u64::MAX,
        2 => r.below(10),
        3 => 1 << r.below(64),
        _ => r.next(),
    }
}

fn bytes(r: &mut Rng) -> Vec<u8> {
    let n = match r.below(10) {
        0 => 0,
        1 => 1 << 20,
        _ => r.below(200) as usize,
    };
    (0..n).map(|_| r.next() as u8).collect()
}

fn text(r: &mut Rng) -> String {
    const SOME: &[&str] = &["", "o", "acme/shop/room/r1", "../../etc/passwd", "room1", "a/b", "\u{0}", "do GET / x", "{\"to\":\"main\",\"path\":\"/\"}", "{\"db\":\"main\",\"sql\":\"select 1\"}", "{\"to\":\"main\",\"ws\":\"x\",\"ids\":[1,2,3]}"];
    match r.below(4) {
        0 => "x".repeat(r.below(5000) as usize),
        1 => String::from_utf8_lossy(&bytes(r)).into_owned(),
        _ => SOME[r.below(SOME.len() as u64) as usize].to_string(),
    }
}

fn reply(r: &mut Rng) -> Reply {
    let status = [200, 101, 0, 503, 999, u16::MAX][r.below(6) as usize];
    let body = if r.chance(0.5) { bytes(r) } else { text(r).into_bytes() };
    if r.chance(0.3) { Reply::with_head(status, &text(r).replace('\0', ""), body) } else { Reply::new(status, body) }
}

fn call_to(r: &mut Rng) -> CallTo {
    if r.chance(0.5) {
        CallTo::Park(num(r))
    } else {
        CallTo::Ev(num(r) as usize, num(r), num(r))
    }
}

fn db_ask(r: &mut Rng) -> DbAsk {
    match r.below(4) {
        0 => DbAsk::Open(text(r).into_bytes()),
        1 => DbAsk::Query(text(r).into_bytes()),
        2 => DbAsk::Fetch(text(r).into_bytes()),
        _ => DbAsk::QueryOn(num(r), text(r).into_bytes()),
    }
}

fn ws_out(r: &mut Rng, seen: &Seen) -> Vec<WsOut> {
    (0..r.below(4))
        .map(|_| {
            let id = pick(r, &seen.socks, num);
            match r.below(7) {
                0 => WsOut::Send(id, text(r)),
                1 => WsOut::Binary(id, bytes(r)),
                2 => WsOut::Close(id, r.next() as u16),
                3 => WsOut::Call(call_to(r), text(r).into_bytes()),
                4 => WsOut::Db(call_to(r), db_ask(r)),
                5 => WsOut::Source,
                _ => WsOut::Message(text(r).into_bytes()),
            }
        })
        .collect()
}

/// A message the cells could send: each kind, its fields from what the
/// node said or made up.
fn up(r: &mut Rng, seen: &Seen) -> Up {
    let name = |r: &mut Rng| pick(r, &seen.names, text);
    let proc = |r: &mut Rng| pick(r, &seen.procs, |r| num(r) as usize);
    let req = |r: &mut Rng| pick(r, &seen.reqs, num);
    let act = |r: &mut Rng| pick(r, &seen.acts, num);
    let image = |r: &mut Rng| r.chance(0.3).then(|| (format!("{STRAY}{}", r.next()), bytes(r)));
    match r.below(24) {
        0..=3 => Up::Answer { token: pick(r, &seen.tokens, num), reply: reply(r) },
        4 => Up::Call { to: r.chance(0.5).then(|| pick(r, &seen.calls, call_to)), from: proc(r), msg: text(r).into_bytes() },
        5 => Up::Ws { name: name(r), out: ws_out(r, seen) },
        6 => {
            let rest = (0..r.below(3)).map(|_| (req(r), reply(r))).collect();
            let wrote = r.chance(0.5).then(|| r.chance(0.5).then(|| num(r) as i64));
            Up::Ran { name: name(r), req: req(r), reply: reply(r), wrote, ws: ws_out(r, seen), rest }
        }
        7 => Up::Skipped { name: name(r), req: req(r) },
        8 => Up::Sealed { name: name(r), act: act(r), changes: if r.chance(0.7) { Ok(bytes(r)) } else { Err(text(r)) }, image: image(r) },
        9 => Up::Restored { name: name(r), act: act(r), alarm: r.chance(0.5).then(|| r.chance(0.5).then(|| num(r) as i64)), image: image(r) },
        10 => {
            let from = match r.below(3) {
                0 => Asked::Tick,
                1 => Asked::Alarm { at: num(r) as i64, tries: num(r) as u32 },
                _ => Asked::Lost,
            };
            Up::Submit { from, name: name(r), req: if r.chance(0.5) { text(r).into() } else { CellReq(bytes(r)) } }
        }
        11 => Up::Idle((0..r.below(5)).map(|_| name(r)).collect()),
        12 => Up::Anchor { name: name(r), on: r.chance(0.5) },
        13 => Up::Behind(r.chance(0.5)),
        14 => Up::Db { to: pick(r, &seen.calls, call_to), proc: proc(r), ask: db_ask(r) },
        17 => {
            let wrote = r.chance(0.5).then(|| r.chance(0.5).then(|| num(r) as i64));
            Up::Part { name: name(r), wrote, ws: ws_out(r, seen) }
        }
        15 => Up::DbClose(num(r)),
        19 => Up::FetchStop(pick(r, &seen.calls, call_to)),
        // Streaming fetches, a few ids of them, so some are there.
        20 => Up::FetchOpen { token: crate::line::FETCH | r.below(4), by: r.chance(0.5).then(|| r.below(20)), proc: proc(r), msg: if r.chance(0.5) { b"{\"method\":\"POST\",\"url\":\"http://127.0.0.1:1/\",\"stream\":true}".to_vec() } else { text(r).into_bytes() } },
        21 => Up::FetchClose(crate::line::FETCH | r.below(4)),
        22 => Up::AnswerBytes { token: crate::line::FETCH | r.below(4), bytes: bytes(r) },
        23 => if r.chance(0.5) { Up::BodyMore { token: crate::line::FETCH | r.below(4), n: num(r) as usize } } else { Up::AnswerEnd { token: crate::line::FETCH | r.below(4), end: if r.chance(0.5) { crate::stream::End::Whole } else { crate::stream::End::Cut } } },
        16 => Up::Stats(Counts { objects_live: num(r), procs: (0..r.below(3)).map(|_| (text(r), num(r), num(r), Kind::Compiled)).collect(), ..Default::default() }),
        // One that's let through, to a worker or an object: nobody may ever
        // answer it, and it gives up soon, with a stop or without.
        18 if r.chance(0.7) => {
            let msg = serde_json::json!({ "to": if r.chance(0.7) { "main" } else { "up" }, "id": format!("o{}", r.below(7)), "path": "/x", "timeout_ms": r.below(40), "stop_on_timeout": r.chance(0.8) });
            Up::Call { to: Some(pick(r, &seen.calls, call_to)), from: r.below(2) as usize, msg: msg.to_string().into_bytes() }
        }
        _ => Up::Call { to: None, from: proc(r), msg: format!("{{\"to\":{:?},\"path\":\"/\"}}", text(r)).into_bytes() },
    }
}

/// A request on the node: its answer's status, or 0 if none came in time,
/// and how long it took once connected. Connecting is the kernel's part, not
/// the node's, and on a busy machine it can take seconds; a node that has
/// stalled still gets connections, and leaves them without an answer.
fn ask(port: u16, method: &str, path: &str, wait: Duration) -> (u16, Duration) {
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return (0, Duration::ZERO) };
    let t = Instant::now();
    let _ = s.set_read_timeout(Some(wait));
    let _ = write!(s, "{method} {path} HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    (out.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0), t.elapsed())
}

/// A client of a streaming route: its body in chunks, some of them broken or
/// never finished; it takes what comes of the answer, or leaves.
fn streamed(port: u16, i: u64) {
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return };
    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(100)));
    let mut r = Rng::new(i);
    let _ = write!(s, "POST /up/{i} HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n");
    for _ in 0..r.below(6) {
        let b = bytes(&mut r);
        let says = if r.chance(0.9) { b.len() } else { num(&mut r) as usize };
        if b.is_empty() || write!(s, "{says:x}\r\n").and_then(|()| s.write_all(&b)).and_then(|()| s.write_all(b"\r\n")).is_err() {
            break;
        }
    }
    if r.chance(0.7) {
        let _ = s.write_all(b"0\r\n\r\n");
    }
    let mut b = vec![0; 64 << 10];
    for _ in 0..r.below(8) {
        if !matches!(s.read(&mut b), Ok(n) if n > 0) {
            break;
        }
    }
}

/// `fleet`: a node in a fleet of one, on the bucket `COMBD_S3` names, so
/// what only a fleet's cells say reaches what handles it.
pub fn run(n: u64, seed: u64, wasm: &[u8], fleet: bool) -> Stats {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        PANICS.lock().unwrap().push(format!("{p}"));
        default_hook(p);
    }));
    let mut st = Stats { sent: 0, answered: 0, streamed: 0, stopped: 0, slowest: Duration::ZERO, problems: vec![] };
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let data = std::env::temp_dir().join(format!("combd-fuzz-ipc-{}-{seed}", std::process::id()));
    let threads = 2;
    let mut cfg = http::Config { data: data.clone(), threads, cells_child: false, lockdown: false, ..http::Config::from_env() };
    let mut bucket = None;
    if fleet {
        let Some(base) = crate::s3::S3::from_env() else {
            st.problems.push("a fleet needs a bucket: set COMBD_S3, COMBD_S3_KEY, and COMBD_S3_SECRET".into());
            return st;
        };
        let s3 = crate::s3::S3 { bucket: format!("combd-fuzz-ipc-{}-{seed}", std::process::id()), ..base };
        // Made and tested here, where a bucket that's only slow to answer is
        // asked again; the node then finds it passed (`S3::check`).
        let t = Instant::now();
        while let Err(e) = s3.make_bucket().map_err(|e| e.to_string()).and_then(|()| s3.check()) {
            if !e.contains("timed out") || t.elapsed() > PATIENCE {
                st.problems.push(format!("the bucket: {e}"));
                return st;
            }
        }
        bucket = Some(crate::s3::S3 { bucket: s3.bucket.clone(), ..s3.clone() });
        crate::wire::make_certs(&data.join("certs"), 1).unwrap();
        let wire_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        cfg.fleet = Some(crate::fleet::FleetCfg {
            node: 0,
            lease_ms: 1000,
            replicas: 0,
            s3,
            peers: [(0, format!("127.0.0.1:{wire_port}"))].into(),
            wire_port,
            wire_certs: Some(data.join("certs")),
            insecure: false,
            upload_ms: 0,
            upload_bytes: 1 << 20,
            read_lease: true,
            regions: Default::default(),
            place_ms: 0,
            areas: Default::default(),
        });
    }
    let (mut node_ends, mut ours) = (vec![], vec![]);
    for _ in 0..threads {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_write_timeout(Some(PATIENCE)).unwrap();
        node_ends.push(mio::net::UnixStream::from_std(a));
        ours.push(b);
    }
    // Even seeds: no app yet, as a fleet node before its first deploy.
    // And every other odd one has a route whose bodies are streams.
    let streams = seed % 4 == 3;
    let app = if seed % 2 == 0 { App::empty() } else { if streams { App::streaming(wasm, 8 << 20) } else { App::single(wasm, 4) } };
    std::thread::spawn(move || http::serve_linked(&http::Live::new(app), port, cfg, None, node_ends));
    let seen = Arc::new(Mutex::new(Seen::default()));
    // Each line, once the node has closed it.
    let closed: Vec<Arc<AtomicBool>> = (0..threads).map(|_| Arc::default()).collect();
    for (k, (s, closed)) in ours.iter().zip(&closed).enumerate() {
        let (mut s, seen, closed) = (s.try_clone().unwrap(), seen.clone(), closed.clone());
        std::thread::spawn(move || {
            while let Some(b) = read_frame(&mut s) {
                if let Some(m) = Down::decode(&b) {
                    learn(&seen, k, &m);
                }
            }
            closed.store(true, Relaxed);
        });
    }
    let start = Instant::now();
    while ask(port, "GET", "/_combd/ping", SLOW).0 != 200 {
        if start.elapsed() > PATIENCE {
            st.problems.push("the node never answered".into());
            return st;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Clients: requests the fake cells may or may not answer, and the
    // node's own check, timed.
    let stop = Arc::new(AtomicBool::new(false));
    let slowest = Arc::new(Mutex::new(Duration::ZERO));
    for k in 0..4 {
        let (stop, slowest) = (stop.clone(), slowest.clone());
        std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(Relaxed) {
                i += 1;
                if k == 0 {
                    let (code, took) = ask(port, "GET", "/_combd/ping", PATIENCE);
                    let mut s = slowest.lock().unwrap();
                    *s = (*s).max(if code == 200 { took } else { Duration::MAX });
                    drop(s);
                    std::thread::sleep(Duration::from_millis(20));
                } else if k == 1 && streams {
                    streamed(port, i);
                } else {
                    ask(port, "POST", &format!("/do/o{}/incr", i % 7), Duration::from_millis(300));
                }
            }
        });
    }
    let mut r = Rng::new(seed);
    let mut b = vec![];
    for i in 0..n {
        let k = r.below(threads as u64) as usize;
        let word = if streams && r.chance(0.6) { flow_up(&mut r, &mut seen.lock().unwrap(), k) } else { None };
        st.streamed += word.is_some() as u64;
        let m = word.unwrap_or_else(|| up(&mut r, &seen.lock().unwrap()));
        b.clear();
        m.encode(&mut b);
        let s = &mut ours[k];
        if s.write_all(&(b.len() as u32).to_le_bytes()).and_then(|()| s.write_all(&b)).is_err() {
            let mut m = format!("{m:?}");
            m.truncate(m.floor_char_boundary(300));
            st.problems.push(format!("seed {seed}, message {i}: loop {k} stopped reading its line, after {m}"));
            break;
        }
        st.sent += 1;
        st.answered += matches!(m, Up::Answer { .. }) as u64;
        if i % 64 == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        if !PANICS.lock().unwrap().is_empty() {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(200));
    st.stopped = seen.lock().unwrap().stops;
    if streams && st.sent > 5000 && st.stopped == 0 {
        st.problems.push(format!("seed {seed}: no call was ever stopped"));
    }
    // Last, what doesn't decode: loop 0 closes its line, the others keep
    // theirs, and the node still answers its check.
    let junk: Vec<u8> = (0..64).map(|_| r.next() as u8).collect();
    let _ = ours[0].write_all(&(junk.len() as u32).to_le_bytes()).and_then(|()| ours[0].write_all(&junk));
    let junked = Instant::now();
    while !closed[0].load(Relaxed) && junked.elapsed() < PATIENCE {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    let shut: Vec<bool> = closed.iter().map(|c| c.load(Relaxed)).collect();
    if shut.first() != Some(&true) || shut[1..].contains(&true) {
        st.problems.push(format!("seed {seed}: after junk on line 0, the lines closed are {shut:?}"));
    }
    // And a word on a stream that its state doesn't allow (here, room for
    // bytes it was never sent) closes the line it came on.
    if streams {
        // (Its cells may have said last that they're behind: then it's full,
        // and takes no streams.)
        b.clear();
        Up::Behind(false).encode(&mut b);
        let _ = ours[1].write_all(&(b.len() as u32).to_le_bytes()).and_then(|()| ours[1].write_all(&b));
        let t = Instant::now();
        while !closed[1].load(Relaxed) && t.elapsed() < PATIENCE {
            let Ok(mut c) = std::net::TcpStream::connect(("127.0.0.1", port)) else { continue };
            seen.lock().unwrap().flows.clear();
            let _ = write!(c, "POST /up/last HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n");
            std::thread::sleep(Duration::from_millis(100));
            for &(_, token, _) in seen.lock().unwrap().flows.iter().filter(|f| f.0 == 1) {
                b.clear();
                Up::BodyMore { token, n: usize::MAX }.encode(&mut b);
                let _ = ours[1].write_all(&(b.len() as u32).to_le_bytes()).and_then(|()| ours[1].write_all(&b));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !closed[1].load(Relaxed) {
            st.problems.push(format!("seed {seed}: a stream's rules were broken, and line 1 stayed open"));
        }
    }
    stop.store(true, Relaxed);
    let up = (0..20).any(|_| ask(port, "GET", "/_combd/ping", SLOW).0 == 200);
    if !up {
        st.problems.push(format!("seed {seed}: the node stopped answering its check after a loop's junk"));
    }
    if let Some(b) = bucket {
        match b.list(STRAY) {
            Ok(keys) if keys.is_empty() => {}
            r => st.problems.push(format!("seed {seed}: the cells chose a key in the bucket: {r:?}")),
        }
    }
    st.slowest = *slowest.lock().unwrap();
    if st.slowest > SLOW {
        st.problems.push(format!("seed {seed}: the node's check took {:?}", st.slowest));
    }
    st.problems.extend(PANICS.lock().unwrap().drain(..).map(|p| format!("seed {seed}: panic: {p}")));
    let _ = std::fs::remove_dir_all(&data);
    st
}
