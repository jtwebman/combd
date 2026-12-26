//! Async handlers' streams in any order: many at once on an instance, with
//! bytes, room for more, ends, hang-ups, stops and crashes as they come.
//! The node's side is here, by its rules (`stream::Tx`, `Rx`). What must
//! hold: each byte comes back once and in its place, no more than the window
//! is ever on its way, only a whole answer ends as whole, and nothing is
//! left. (Through real nodes: `tests/streams.rs`.)

use super::tests::{built, driven_app, turn};
use super::*;
use crate::sim::Rng;
use crate::stream::{End, Got, Rx, Tx};

const APP: &str = "[app]\nname = \"x\"\n[http.w]\nmodule = \"sdk\"\nroutes = [\"/*\"]\nstream_mb = 1\nmax_concurrent = 5\n";

/// A streaming fetch's other end: it takes a whole body, then sends it back.
struct Server {
    h: u64,
    tx: Tx,
    rx: Rx,
    /// What it took, and how much of that it sent back.
    got: usize,
    back: usize,
    /// It took all of a body that ended as whole.
    whole: bool,
    over: bool,
    /// The cells are done with it.
    closed: bool,
}

/// One request that sends back what it's sent.
struct Echo {
    /// By a fetch, once it's opened (`/relay`).
    server: Option<Server>,
    token: u64,
    /// Its body: byte `i` is `at(i)`, `len` in all.
    len: usize,
    /// It says hello and crashes instead.
    dies: bool,
    sent: usize,
    ended: bool,
    tx: Tx,
    rx: Rx,
    /// Bytes of the answer the client took.
    took: usize,
    started: bool,
    /// Its client hung up; it was stopped.
    left: bool,
    stopped: bool,
    /// How its answer ended, if it has.
    over: Option<End>,
}

fn at(token: u64, i: usize) -> u8 {
    (i as u64 * 31 + (i >> 8) as u64 + token) as u8
}

struct World<'c, 'a, E: Engine> {
    c: &'c mut CellLoop<'a, E>,
    all: Vec<Echo>,
    /// Somebody on some instance crashed it: others there were cut off.
    crashed: bool,
}

impl<E: Engine> World<'_, '_, E> {
    /// The cells go on until they wait, and the node hears what they say.
    fn go(&mut self) {
        let due = std::mem::take(&mut self.c.ev_timers).into_iter().map(|Reverse((_, i, gen, t))| Reverse((Instant::now(), i, gen, t))).collect();
        self.c.ev_timers = due;
        self.c.ev_tick();
        for up in turn(self.c) {
            let at = |s: &Echo, h: u64| s.server.as_ref().is_some_and(|s| s.h == h);
            match &up {
                Up::FetchOpen { token, by, .. } => {
                    let e = self.all.iter_mut().find(|e| Some(e.token) == *by).unwrap();
                    assert!(e.server.is_none());
                    e.server = Some(Server { h: *token, tx: Tx::default(), rx: Rx::default(), got: 0, back: 0, whole: false, over: false, closed: false });
                    continue;
                }
                Up::FetchClose(token) | Up::BodyMore { token, .. } | Up::AnswerBytes { token, .. } | Up::AnswerEnd { token, .. } if token & FETCH != 0 => {
                    let s = self.all.iter_mut().find(|e| at(e, *token)).unwrap().server.as_mut().unwrap();
                    assert!(!s.closed, "{up:?} after it was closed");
                    match &up {
                        Up::FetchClose(_) => s.closed = true,
                        Up::BodyMore { n, .. } => s.tx.more(*n).unwrap_or_else(|b| panic!("{}", b.0)),
                        Up::AnswerBytes { bytes, .. } => s.rx.came(bytes).unwrap_or_else(|b| panic!("{}", b.0)),
                        Up::AnswerEnd { end, .. } => s.rx.ended(*end).unwrap_or_else(|b| panic!("{}", b.0)),
                        _ => unreachable!(),
                    }
                    continue;
                }
                _ => {}
            }
            let (Up::AnswerStart { token, .. } | Up::AnswerBytes { token, .. } | Up::AnswerEnd { token, .. } | Up::BodyMore { token, .. } | Up::Answer { token, .. }) = up else { panic!("{up:?}") };
            let e = self.all.iter_mut().find(|e| e.token == token).unwrap();
            assert!(e.over.is_none(), "{token}: {up:?} after its end");
            match up {
                Up::AnswerStart { .. } => assert!(!std::mem::replace(&mut e.started, true)),
                Up::AnswerBytes { bytes, .. } => {
                    assert!(e.started);
                    e.rx.came(&bytes).unwrap_or_else(|b| panic!("{token}: {}", b.0));
                }
                Up::BodyMore { n, .. } => e.tx.more(n).unwrap_or_else(|b| panic!("{token}: {}", b.0)),
                Up::AnswerEnd { end, .. } => e.over = Some(end),
                // It never ran, or crashed before it began.
                _ => e.over = Some(End::Cut),
            }
        }
    }

    /// The client takes up to `n` bytes.
    fn take(&mut self, i: usize, n: usize) {
        let e = &mut self.all[i];
        let Got::Bytes(b, told) = e.rx.read(n) else { return };
        if e.dies {
            return;
        }
        for (k, b) in b.iter().enumerate() {
            assert_eq!(*b, at(e.token, e.took + k), "{}: byte {}", e.token, e.took + k);
        }
        e.took += b.len();
        assert!(e.took <= e.sent);
        if told > 0 && e.over.is_none() {
            self.c.on_down(Down::AnswerMore { token: e.token, n: told });
        }
    }

    /// Its server takes up to `n` bytes, or sends as many; or breaks off.
    fn serve(&mut self, i: usize, n: usize, breaks: bool) {
        let e = &mut self.all[i];
        let Some(s) = e.server.as_mut().filter(|s| !s.closed && !s.over) else { return };
        let token = s.h;
        if breaks {
            (s.over, e.stopped) = (true, true);
            if !s.whole {
                self.c.on_down(Down::Fetched { token, head: b"{\"error\":\"it broke\",\"kind\":\"failed\",\"sent\":true}".to_vec() });
            }
            return self.c.on_down(Down::BodyEnd { token, end: End::Cut });
        }
        if s.whole {
            let n = s.tx.take(n.min(s.got - s.back));
            let bytes: Vec<u8> = (s.back..s.back + n).map(|k| at(e.token, k)).collect();
            s.back += n;
            if n > 0 {
                self.c.on_down(Down::Body { token, bytes });
            } else if s.back == s.got {
                s.over = true;
                self.c.on_down(Down::BodyEnd { token, end: End::Whole });
            }
            return;
        }
        match s.rx.read(n) {
            Got::Bytes(b, told) => {
                assert!(b.iter().enumerate().all(|(k, b)| *b == at(e.token, s.got + k)), "{}: at {}", e.token, s.got);
                s.got += b.len();
                if told > 0 {
                    self.c.on_down(Down::AnswerMore { token, n: told });
                }
            }
            Got::End(End::Whole) => {
                assert!(e.ended && s.got == e.len, "{}: {} of {} looked whole to its server", e.token, s.got, e.len);
                s.whole = true;
                self.c.on_down(Down::Fetched { token, head: b"{\"status\":200,\"headers\":[],\"url\":\"\"}\n".to_vec() });
            }
            // It won't be whole, so there's nothing to answer.
            Got::End(End::Cut) => {
                s.over = true;
                self.c.on_down(Down::Fetched { token, head: br#"{"error":"cut off","kind":"failed","sent":true}"#.to_vec() });
                self.c.on_down(Down::BodyEnd { token, end: End::Cut });
            }
            Got::Wait => {}
        }
    }

    /// The client sends up to `n` bytes, or its body's end.
    fn send(&mut self, i: usize, n: usize) {
        let e = &mut self.all[i];
        if e.over.is_some() || e.ended || e.left {
            return;
        }
        let n = e.tx.take(n.min(e.len - e.sent));
        if n > 0 {
            let bytes = (e.sent..e.sent + n).map(|k| at(e.token, k)).collect();
            e.sent += n;
            self.c.on_down(Down::Body { token: e.token, bytes });
        } else if e.sent == e.len {
            e.ended = true;
            self.c.on_down(Down::BodyEnd { token: e.token, end: End::Whole });
        }
    }
}

fn run<E: Engine>(w: &mut World<E>, r: &mut Rng, ops: u64) {
    // Half the runs have no crash, so there everyone's answer is whole.
    let crashes = r.chance(0.5);
    let proc = w.c.app.procs.iter().position(|p| p.name == "w").unwrap();
    (w.all, w.crashed) = (vec![], false);
    let mut next = w.c.next_ev_req * 1000 + 1;
    let size = |r: &mut Rng| [1, 1000, 70_000, 300_000][r.below(4) as usize];
    for _ in 0..ops {
        let live: Vec<usize> = (0..w.all.len()).filter(|&i| w.all[i].over.is_none()).collect();
        let one = if live.is_empty() { None } else { Some(live[r.below(live.len() as u64) as usize]) };
        match (r.below(26), one) {
            (0..=2, _) if live.len() < 12 => {
                let path = if crashes && r.chance(0.1) { "/x" } else { ["/echo", "/again", "/relay", "/pipe?plain=1", "/pipe?plain=1&first=1"][r.below(5) as usize] };
                w.crashed |= path == "/x";
                let most = [10, 5000, 1 << 20][r.below(3) as usize];
                let len = r.below(most) as usize;
                w.all.push(Echo { server: None, token: next, len, dies: path == "/x", sent: 0, ended: false, tx: Tx::default(), rx: Rx::default(), took: 0, started: false, left: false, stopped: false, over: None });
                w.c.on_down(Down::Worker { origin: Origin::Token(next), proc, req: format!("api POST {path}").into(), stream: true });
                next += 1;
            }
            (3..=10, Some(i)) => {
                let n = size(r);
                w.send(i, n);
            }
            (11..=17, Some(i)) => {
                let n = size(r);
                w.take(i, n);
            }
            (20..=25, Some(i)) => {
                let (n, breaks) = (size(r), crashes && r.chance(0.02));
                w.serve(i, n, breaks);
            }
            // (`/again` crashes if its client leaves.)
            (18, Some(i)) if crashes && !w.all[i].left && r.chance(0.3) => {
                (w.all[i].left, w.crashed) = (true, true);
                w.c.on_down(Down::Cancel(w.all[i].token));
            }
            (19, Some(i)) if r.chance(0.3) => {
                w.all[i].stopped = true;
                w.c.on_down(Down::Stop(vec![(Origin::Token(w.all[i].token), String::new())]));
            }
            _ => {}
        }
        if r.chance(0.7) {
            w.go();
        }
    }
    // The rest goes, and all of it comes back.
    for turns in 0.. {
        w.go();
        if w.all.iter().all(|e| e.over.is_some()) {
            break;
        }
        assert!(turns < 10_000, "{:?}", w.all.iter().filter(|e| e.over.is_none()).map(|e| (e.token, e.len, e.sent, e.took)).collect::<Vec<_>>());
        for i in 0..w.all.len() {
            w.send(i, usize::MAX);
            w.serve(i, usize::MAX, false);
            w.take(i, usize::MAX);
        }
    }
    for i in 0..w.all.len() {
        w.take(i, usize::MAX);
        let (e, crashed) = (&w.all[i], w.crashed);
        let whole = e.ended && e.took == e.len;
        match e.over {
            Some(End::Whole) => assert!(whole || e.left, "{}: {} of {} looked whole", e.token, e.took, e.len),
            _ => assert!(crashed || e.stopped, "{}: cut off at {} of {}", e.token, e.took, e.len),
        }
    }
    assert!(w.all.iter().all(|e| e.server.as_ref().is_none_or(|s| s.closed)), "a fetch was left open");
    let c = &w.c;
    assert!(c.flows.is_empty() && c.tasks.is_empty() && c.parked.is_empty() && c.deferred.is_empty(), "{} flows left", c.flows.len());
    assert!(c.ev.iter().flatten().all(|e| e.reqs.is_empty() && e.tickets.is_empty() && e.queue.is_empty()));
}

/// `COMBD_STREAMS`: how many seeds, and `COMBD_STREAMS_FROM` the first. A
/// failure says its seed.
fn random<E: Engine>(eng: &E, toml: &str, seeds: u64) {
    let num = |k: &str, or| std::env::var(k).ok().and_then(|n| n.parse().ok()).unwrap_or(or);
    let (from, n) = (num("COMBD_STREAMS_FROM", 1), num("COMBD_STREAMS", seeds));
    let modules = [("sdk", built("guest-sdk"))];
    for seed in from..from + n {
        let one = std::panic::AssertUnwindSafe(|| {
            driven_app(eng, None, toml, &modules, |c| {
                let (mut r, mut w) = (Rng::new(seed), World { c, all: vec![], crashed: false });
                for _ in 0..5 {
                    let ops = 20 + r.below(300);
                    run(&mut w, &mut r, ops);
                }
            });
        });
        if let Err(e) = std::panic::catch_unwind(one) {
            eprintln!("STREAMS seed {seed}");
            std::panic::resume_unwind(e);
        }
    }
}

#[test]
fn async_streams_in_any_order() {
    random(&crate::interp::Interp { max_pages: 16384 }, APP, 15);
}

/// The same, compiled. Slow (it compiles), so: `--features aot-lite --
/// --include-ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn async_streams_in_any_order_compiled() {
    let (dir, wasm) = (crate::store::tempdir::Dir::new(), built("guest-sdk"));
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    crate::build::build(&wasm, &here.join("aot"), &here.join("target/aot-builds"), &dir.0.join(format!("{}.so", crate::builds::module_id(&wasm))), None, None).unwrap();
    let eng = crate::both::Both { builds: Some(dir.0.clone()), ..crate::both() };
    random(&eng, &format!("{APP}\n[modules.sdk]\nengine = \"compiled\"\n"), 15);
}

/// What a request waits for a server isn't its own time, but only once it
/// has asked: one that waits for the answer to half a question gets a 504.
#[test]
fn a_fetch_waits_only_for_what_it_asked() {
    let app = "[app]\nname = \"x\"\n[http.w]\nmodule = \"sdk\"\nroutes = [\"/a/*\"]\nmax_concurrent = 5\n";
    for (path, asked) in [("/take", true), ("/forgets", false)] {
        driven_app(&crate::interp::Interp { max_pages: 16384 }, None, app, &[("sdk", built("guest-sdk"))], |c| {
            c.on_down(Down::Worker { origin: Origin::Token(1), proc: 0, req: format!("api GET {path}").into(), stream: false });
            let h = turn(c).iter().find_map(|u| if let Up::FetchOpen { token, .. } = u { Some(*token) } else { None }).unwrap();
            c.ev[0].as_mut().unwrap().reqs.values_mut().for_each(|q| q.start = Instant::now() - Duration::from_secs(61));
            c.ev_tick();
            let ups = turn(c);
            if asked {
                return assert!(ups.is_empty(), "{ups:?}");
            }
            assert!(ups.iter().any(|u| matches!(u, Up::Answer { token: 1, reply } if reply.status == 504)), "{ups:?}");
            assert!(ups.iter().any(|u| matches!(u, Up::FetchClose(t) if *t == h)), "{ups:?}");
            assert!(c.flows.is_empty());
        });
    }
}

/// A request that's stopped while it waits on a fetch, in each way it can
/// wait: the fetch is closed, and nothing is left. A fetch's answer that
/// comes after is nothing.
#[test]
fn a_stopped_request_closes_its_fetches() {
    let app = "[app]\nname = \"x\"\n[http.w]\nmodule = \"sdk\"\nroutes = [\"/a/*\"]\nmax_concurrent = 5\n[http.p]\nmodule = \"plain\"\nroutes = [\"/b/*\"]\n";
    driven_app(&crate::interp::Interp { max_pages: 16384 }, None, app, &[("sdk", built("guest-sdk")), ("plain", built("guest-relay"))], |c| {
        let mut token = 0;
        for proc in ["w", "p"] {
            let proc = c.app.procs.iter().position(|p| p.name == proc).unwrap();
            // For the answer's head, and its bytes.
            for (path, head, bytes) in [("/take", false, 0), ("/take", true, 0), ("/take", true, 100)] {
                token += 1;
                c.on_down(Down::Worker { origin: Origin::Token(token), proc, req: format!("api GET {path}").into(), stream: false });
                let ups = turn(c);
                let h = ups.iter().find_map(|u| if let Up::FetchOpen { token, .. } = u { Some(*token) } else { None }).unwrap();
                if head {
                    c.on_down(Down::Fetched { token: h, head: b"{\"status\":200,\"headers\":[],\"url\":\"\"}\n".to_vec() });
                }
                if bytes > 0 {
                    c.on_down(Down::Body { token: h, bytes: vec![1; bytes] });
                }
                turn(c);
                c.on_down(Down::Stop(vec![(Origin::Token(token), String::new())]));
                let ups = turn(c);
                assert!(ups.iter().any(|u| matches!(u, Up::FetchClose(t) if *t == h)), "{path} {head} {bytes}: {ups:?}");
                c.on_down(Down::Body { token: h, bytes: vec![1; 5] });
                c.on_down(Down::BodyEnd { token: h, end: End::Whole });
                c.ev_tick();
                turn(c);
                assert!(c.flows.is_empty() && c.tasks.is_empty() && c.parked.is_empty() && c.deferred.is_empty(), "{path} {head} {bytes}");
                assert!(c.ev.iter().flatten().all(|e| e.reqs.is_empty()));
            }
        }
    });
}
