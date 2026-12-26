//! `stop_on_timeout`: a request whose caller gave up ends, whatever kind it
//! is, and leaves nothing half done. The cells, driven by hand: one of each
//! kind, and then `random`: all of them at once, requests, answers, stops,
//! hang-ups, crashes and moves in any order. (Through real nodes:
//! `tests/stops.rs`. CPU workers: `tests/cpu.rs`.)

use super::tests::{built, driven_app, turn};
use super::*;
use crate::jobs::Job as Sent;
use crate::sim::Rng;
use serde_json::{json, Value};

const APP: &str = r#"
[app]
name = "x"
[http.plain]
module = "waits"
routes = ["/plain"]
[http.busy]
module = "sdk"
routes = ["/busy"]
max_concurrent = 3
[durable.one]
module = "sdk"
routes = ["/one/:id/*"]
[durable.batch]
module = "classic"
routes = ["/batch/:id/*"]
batch = 3
[durable.many]
module = "many"
routes = ["/many/:id/*"]
max_concurrent = 3
[ws.sess]
module = "waits"
routes = ["/sess"]
hibernate = "off"
"#;

/// A classic module. By its path's first letter: `w` waits on a `call`, `p`
/// takes a database session and then waits, `x` crashes after its wait;
/// anything else answers at once.
fn waits() -> Vec<u8> {
    wat::parse_str(
        r#"(module
        (import "combd" "call" (func $call (param i32 i32) (result i32)))
        (import "combd" "pg_open" (func $open (param i32 i32) (result i64)))
        (memory (export "memory") 2)
        (data (i32.const 0) "200 done")
        (data (i32.const 100) "{}")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "handle") (param $p i32) (param $len i32) (result i64)
          (local $c i32)
          (block $found (loop $l
            (br_if $found (i32.eq (i32.load8_u (local.get $p)) (i32.const 47)))
            (local.set $p (i32.add (local.get $p) (i32.const 1)))
            (br $l)))
          (local.set $c (i32.load8_u offset=1 (local.get $p)))
          (if (i32.eq (local.get $c) (i32.const 112)) (then (drop (call $open (i32.const 100) (i32.const 2)))))
          (if (i32.ne (local.get $c) (i32.const 113)) (then (drop (call $call (i32.const 100) (i32.const 2)))))
          (if (i32.eq (local.get $c) (i32.const 120)) (then (unreachable)))
          (i64.const 8)))"#,
    )
    .unwrap()
}

fn classic() -> Vec<u8> {
    built("guest")
}

pub(crate) fn modules() -> Vec<(&'static str, Vec<u8>)> {
    vec![("waits", waits()), ("sdk", built("guest-sdk")), ("many", built("guest-many")), ("classic", classic())]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Plain,
    Busy,
    One,
    Batch,
    Many,
    Sess,
}
use Kind::*;

#[derive(Debug)]
struct Req {
    kind: Kind,
    /// Its object or session.
    name: String,
    origin: Origin,
    /// What its marks in the object start with; and the message it is.
    key: String,
    message: bool,
    /// It crashes, if it gets that far.
    dies: bool,
    /// Its answers' statuses: one, at the end.
    got: Vec<u16>,
    stopped: bool,
    /// Its object was dropped with this in it: the core failed it.
    void: bool,
}

/// The node's side: what it asked, what the cells wait for, and what they said.
struct World<'c, 'a, E: Engine> {
    c: &'c mut CellLoop<'a, E>,
    fleet: bool,
    reqs: Vec<Req>,
    waits: Vec<(CallTo, Option<DbAsk>)>,
    /// Database sessions they have.
    open: HashSet<u64>,
    next: u64,
    act: u64,
    fetch_stops: usize,
}

impl<'c, 'a, E: Engine> World<'c, 'a, E> {
    fn new(c: &'c mut CellLoop<'a, E>, fleet: bool) -> Self {
        let mut w = World { c, fleet, reqs: vec![], waits: vec![], open: HashSet::new(), next: 0, act: 0, fetch_stops: 0 };
        for kind in [One, Batch, Many] {
            for id in ["a", "b"] {
                w.restore(&w.name(kind, id));
            }
        }
        w
    }

    fn proc(&self, kind: Kind) -> usize {
        let name = format!("{kind:?}").to_lowercase();
        self.c.app.procs.iter().rposition(|p| p.name == name).unwrap()
    }

    fn name(&self, kind: Kind, id: &str) -> String {
        self.c.app.object_name(self.proc(kind), id)
    }

    fn restore(&mut self, name: &str) {
        if self.fleet {
            self.act += 1;
            self.c.on_down(Down::Restore { name: name.into(), act: self.act, segs: Ok(vec![]), image: None });
        }
    }

    /// Ask `kind` for `path` (`*`: its marks). `id`: its object, or socket.
    fn ask(&mut self, kind: Kind, id: &str, method: &str, path: &str, message: Option<u64>) -> usize {
        self.next += 1;
        let n = self.next;
        let key = message.map_or(format!("r{n}"), |m| format!("m{m}"));
        let path = path.replace('*', &key);
        let durable = matches!(kind, One | Batch | Many);
        let origin = if durable && self.fleet { Origin::Fleet(n) } else { Origin::Token(n) };
        let mut name = String::new();
        let req = |what: &str, body: &str| {
            let head = message.map_or(String::new(), |id| Sent { id, low: 1, tries: 1, msg: vec![] }.head("local/x/one/z"));
            CellReq::with_head(format!("{what} {method} {path}"), &head, body.as_bytes())
        };
        match kind {
            Plain | Busy => {
                let proc = self.proc(kind);
                self.c.on_down(Down::Worker { origin, proc, req: req("api", "{}"), stream: false });
            }
            One | Batch | Many => {
                name = self.name(kind, id);
                self.c.on_down(Down::Run { origin, name: name.clone(), req: req("do", if method == "GET" { "" } else { "{}" }), new: true });
            }
            Sess => {
                let sock: u64 = id.parse().unwrap();
                name = self.name(kind, &format!("~{sock}"));
                if !self.c.sessions.contains_key(&name) {
                    let proc = self.proc(kind);
                    self.c.on_down(Down::Session { name: name.clone(), sock, proc });
                }
                self.c.on_down(Down::Run { origin, name: name.clone(), req: req("do", ""), new: true });
            }
        }
        let dies = path.starts_with("/x") || path.starts_with("/panic");
        self.reqs.push(Req { kind, name, origin, key, message: message.is_some(), dies, got: vec![], stopped: false, void: false });
        self.reqs.len() - 1
    }

    /// All the cells can do by themselves; `once`: a round of it.
    fn go(&mut self, once: bool) {
        let ups: Vec<Up> = if once {
            self.c.round_begin();
            while self.c.round_some(64).unwrap() {}
            self.c.round_end();
            self.c.take_ups().into()
        } else {
            turn(self.c)
        };
        for up in ups {
            match up {
                Up::Answer { token, reply } => self.got(Origin::Token(token), reply),
                Up::Ran { name, req, reply, ws, rest, .. } => {
                    for (req, reply) in std::iter::once((req, reply)).chain(rest) {
                        self.got(Origin::Fleet(req), reply);
                    }
                    self.outs(&name, ws);
                }
                Up::Part { name, ws, .. } => {
                    let bytes = ws.iter().map(WsOut::len).sum();
                    self.outs(&name, ws);
                    self.c.on_down(Down::Left { name, bytes });
                }
                Up::Ws { name, out } => self.outs(&name, out),
                Up::Call { to: Some(to), .. } => self.waits.push((to, None)),
                Up::Db { to, ask, .. } => self.waits.push((to, Some(ask))),
                Up::FetchStop(to) => {
                    self.waits.retain(|(t, _)| *t != to);
                    self.fetch_stops += 1;
                }
                Up::DbClose(h) => assert!(self.open.remove(&h), "handle {h} closed twice"),
                _ => {}
            }
        }
    }

    fn outs(&mut self, name: &str, ws: Vec<WsOut>) {
        for out in ws {
            match out {
                WsOut::Call(to, _) => self.waits.push((to, None)),
                WsOut::Db(to, ask) => self.waits.push((to, Some(ask))),
                WsOut::Close(..) => assert!(!self.c.sessions.contains_key(name), "{name}: its socket closed, and it's still here"),
                _ => {}
            }
        }
    }

    fn got(&mut self, origin: Origin, reply: Reply) {
        let r = self.reqs.iter_mut().find(|r| r.origin == origin).unwrap_or_else(|| panic!("an answer to {origin:?}, which nobody asked"));
        r.got.push(reply.status);
        assert!(r.got.len() == 1 && !r.void, "answered again, or after its object went: {r:?}");
    }

    /// The same app again: what runs stays on the old one's processes.
    fn deploy(&mut self) {
        let app = &self.c.app;
        let mut d = app.for_cells(app.progs.len());
        let new: Vec<_> = d.procs.iter().filter(|p| !p.retired).cloned().collect();
        d.procs.iter_mut().for_each(|p| p.retired = true);
        d.procs.extend(new);
        self.c.on_down(Down::Deploy(d));
    }

    /// What wait `i` was for is here.
    fn back(&mut self, i: usize) {
        let (to, ask) = self.waits.swap_remove(i);
        let back = match ask {
            None => Back::Answer(json!({ "status": 200, "body": "1" }).to_string().into_bytes()),
            Some(DbAsk::Open(_)) => {
                self.next += 1;
                self.open.insert(self.next);
                Back::Handle(self.next, Duration::from_secs(1000))
            }
            Some(_) => Back::Answer(json!({ "rows": [[7]] }).to_string().into_bytes()),
        };
        self.c.on_down(Down::Back { to, back });
    }

    /// The disk is done with what it was given.
    fn sync(&mut self) {
        let all: Vec<(String, u64)> = self.c.objects.iter().filter(|(_, o)| o.syncing || o.checkpointing).map(|(n, o)| (n.clone(), o.committed)).collect();
        for (obj, gen) in all {
            if self.c.objects[&obj].syncing {
                self.c.synced(&obj, gen, true).unwrap();
            }
            if self.c.objects.get(&obj).is_some_and(|o| o.checkpointing) {
                self.c.fsynced(Done::Checkpointed { obj });
            }
        }
    }

    fn stop(&mut self, all: &[usize]) {
        let of = |r: &Req| (r.origin, if let Origin::Fleet(_) = r.origin { r.name.clone() } else { String::new() });
        let v = all.iter().map(|&i| of(&self.reqs[i])).collect();
        all.iter().for_each(|&i| self.reqs[i].stopped = true);
        self.c.on_down(Down::Stop(v));
    }

    /// Is it still at work, or could it be yet?
    fn at_work(&self, origin: Origin) -> bool {
        let task = |t: &Task<E>| t.origin == origin && t.more.is_empty();
        let waiter = |w: &Waiter<E>| matches!(w, Waiter::Here(t, _) if task(t));
        self.c.tasks.iter().any(task)
            || self.c.parked.values().any(waiter)
            || self.c.ev.iter().flatten().any(|i| i.reqs.values().any(|q| q.origin == origin))
            || self.c.objects.values().filter_map(|o| o.many.as_ref()).any(|m| m.origins().any(|o| o == origin))
            || matches!(origin, Origin::Fleet(_)) && self.c.objects.values().any(|o| o.waiting.iter().any(|(o, _)| *o == origin))
    }

    /// Everything they wait for comes, until there's nothing left to do.
    fn settle(&mut self) {
        for _ in 0..10_000 {
            self.go(false);
            self.sync();
            if !self.c.ev_timers.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
                self.go(true);
                continue;
            }
            if self.waits.is_empty() && !self.c.busy() && self.c.ups.is_empty() && !self.c.objects.values().any(|o| o.syncing || o.checkpointing) {
                return;
            }
            if !self.waits.is_empty() {
                self.back(0);
            }
        }
        panic!("it never settles");
    }

    /// An object's marks, by key.
    fn marks(&mut self, kind: Kind, id: &str) -> HashMap<String, u64> {
        let i = self.ask(kind, id, "GET", "/kv", None);
        let origin = self.reqs[i].origin;
        let ups = turn(self.c);
        let body = ups.iter().find_map(|u| match u {
            Up::Answer { token, reply } if Origin::Token(*token) == origin => Some(reply.body.clone()),
            Up::Ran { req, reply, .. } if Origin::Fleet(*req) == origin => Some(reply.body.clone()),
            _ => None,
        });
        self.reqs.remove(i);
        let v: Value = serde_json::from_slice(&body.unwrap_or_else(|| panic!("{kind:?} {id} doesn't answer: {ups:?}"))).unwrap();
        v.as_array().unwrap().iter().map(|r| (r[0].as_str().unwrap().to_string(), r[1].as_u64().unwrap())).collect()
    }

    /// Nothing is left of any request, and everything still works.
    fn clean(&mut self) {
        self.settle();
        let c = &self.c;
        assert!(c.tasks.is_empty() && c.parked.is_empty() && c.jobs.is_empty() && c.flows.is_empty() && c.fetching.is_empty() && c.many.is_empty(), "left at work: {} tasks, {} parked, {} flows, {} many", c.tasks.len(), c.parked.len(), c.flows.len(), c.many.len());
        for i in c.ev.iter().flatten() {
            assert!(i.cell.is_some() && i.reqs.is_empty() && i.tickets.is_empty() && i.queue.is_empty(), "left in an instance");
        }
        assert!(c.ev.iter().flatten().count() <= 1, "an idle instance stays");
        for (n, o) in &c.objects {
            assert!(!o.busy && o.waiting.is_empty() && o.pg.is_empty() && !o.part_way(), "left in {n}");
        }
        for (n, s) in &c.sessions {
            assert!(!s.busy && s.waiting.is_empty(), "left in {n}");
        }
        assert!(self.open.is_empty(), "left open: {:?}", self.open);
        let bad = self.reqs.iter().find(|r| r.got.len() != 1 && !r.void);
        assert!(bad.is_none(), "never answered: {bad:?}");
        let i = [(Plain, "/quick"), (Busy, "/hits")].map(|(k, p)| self.ask(k, "", "GET", p, None));
        self.go(false);
        assert!(i.iter().all(|&i| self.reqs[i].got == [200]), "{:?}", &self.reqs[i[0]..]);
    }
}

fn world<E: Engine>(eng: &E, fleet: bool, toml: &str, modules: &[(&str, Vec<u8>)], f: impl FnOnce(&mut World<E>)) {
    driven_app(eng, fleet.then_some(0), toml, modules, |c| f(&mut World::new(c, fleet)));
}

fn alone(fleet: bool, f: impl FnOnce(&mut World<crate::interp::Interp>)) {
    world(&crate::interp::Interp { max_pages: 16384 }, fleet, APP, &modules(), f);
}

/// A classic worker: its cell goes, and the session it opened; what it
/// waited for comes to nobody.
#[test]
fn a_worker_stops() {
    alone(false, |w| {
        let i = w.ask(Plain, "", "GET", "/p", None);
        w.go(false);
        w.back(0);
        w.go(false);
        assert_eq!((w.waits.len(), w.open.len()), (1, 1), "it has its session, and waits");
        w.stop(&[i]);
        w.go(false);
        assert_eq!((&w.reqs[i].got[..], w.open.len(), w.c.parked.len()), (&[500][..], 0, 0));
        // Stopped before its session is there: that's given straight back.
        let i = w.ask(Plain, "", "GET", "/p", None);
        w.go(false);
        w.stop(&[i]);
        // And before it has run at all; and one that's done; and twice.
        let j = w.ask(Plain, "", "GET", "/w", None);
        w.stop(&[j]);
        w.stop(&[i, j]);
        w.clean();
    });
}

/// One of many on an instance: the others go on.
#[test]
fn one_of_an_instance_stops() {
    alone(false, |w| {
        let all = [0; 3].map(|_| w.ask(Busy, "", "POST", "/call", None));
        w.go(false);
        w.stop(&[all[1]]);
        w.go(false);
        assert_eq!((&w.reqs[all[1]].got[..], w.c.ev[0].as_ref().unwrap().reqs.len()), (&[504][..], 2));
        w.settle();
        assert_eq!(all.map(|i| w.reqs[i].got[0]), [200, 504, 200]);
        w.clean();
    });
}

/// A request stopped before its instance got to it never runs.
#[test]
fn one_an_instance_hasnt_begun_never_runs() {
    alone(false, |w| {
        let first = w.ask(Busy, "", "GET", "/hits", None);
        let second = w.ask(Busy, "", "GET", "/hits", None);
        w.stop(&[second]);
        w.go(false);
        assert_eq!((&w.reqs[first].got[..], &w.reqs[second].got[..]), (&[200][..], &[504][..]));
        w.c.on_down(Down::Worker { origin: Origin::Token(1000), proc: w.proc(Busy), req: "api GET /hits".into(), stream: false });
        let ups = turn(w.c);
        assert!(matches!(&ups[..], [Up::Answer { reply, .. }] if reply.body == b"{\"hits\":2}"), "{ups:?}");
    });
}

/// An object, alone and in a fleet: what it wrote goes, the one behind it
/// runs, and one stopped in line never does.
#[test]
fn an_objects_request_stops() {
    for fleet in [false, true] {
        alone(fleet, |w| {
            let [at, line, next] = [0; 3].map(|_| w.ask(One, "a", "POST", "/two?as=*", None));
            w.go(false);
            w.stop(&[line]);
            w.stop(&[at]);
            w.go(false);
            assert_eq!(w.reqs[at].got, [500], "it ended at once");
            assert!(w.at_work(w.reqs[next].origin), "and the next is at work");
            w.settle();
            assert_eq!([at, line, next].map(|i| w.reqs[i].got[0]), [500, 499, 200]);
            let k = w.reqs[next].key.clone();
            assert_eq!(w.marks(One, "a"), HashMap::from([(format!("{k} before"), 1), (format!("{k} after"), 1)]));
            w.clean();
        });
    }
}

/// One of many in an object: only it goes, and what it wrote before its
/// wait stays, as after a crash. A message stopped so is done when it comes
/// again, once.
#[test]
fn one_of_many_in_an_object_stops() {
    for fleet in [false, true] {
        alone(fleet, |w| {
            let [a, b] = [0; 2].map(|_| w.ask(Many, "a", "POST", "/two?as=*", None));
            let m = w.ask(Many, "a", "POST", "/two?as=*", Some(7));
            w.settle_disk();
            w.stop(&[a, m]);
            w.go(false);
            assert!(!w.at_work(w.reqs[a].origin) && w.at_work(w.reqs[b].origin));
            let again = w.ask(Many, "a", "POST", "/two?as=*", Some(7));
            w.settle();
            assert_eq!([a, b, m, again].map(|i| w.reqs[i].got[0]), [504, 200, 504, 200]);
            let k = [a, b].map(|i| w.reqs[i].key.clone());
            assert_eq!(w.marks(Many, "a"), HashMap::from([(format!("{} before", k[0]), 1), (format!("{} before", k[1]), 1), (format!("{} after", k[1]), 1), ("m7 before".into(), 2), ("m7 after".into(), 1)]));
            w.clean();
        });
    }
}

/// Stopped in the middle of a stretch: it's gone, and its place free, as
/// soon as that stretch is over. (Found by `random`: it stayed until the
/// next sweep.)
#[test]
fn one_of_many_stopped_in_its_stretch() {
    alone(false, |w| {
        let i = w.ask(Many, "a", "POST", "/two?as=*", None);
        w.stop(&[i]); // begun, and not run yet
        w.go(false);
        assert!(!w.at_work(w.reqs[i].origin));
        assert_eq!(w.reqs[i].got, [504]);
        w.clean();
    });
}

/// Whoever waited for a `fetch` is gone: the node hears it needn't go on.
/// (`give_up` in guest-sdk drops its `wait`.)
#[test]
fn a_fetch_stops_with_who_waits_for_it() {
    for fleet in [false, true] {
        alone(fleet, |w| {
            for (kind, path) in [(Busy, "/fetch/1"), (One, "/fetch")] {
                let was = w.fetch_stops;
                let [i, j] = [0; 2].map(|_| w.ask(kind, "a", "POST", path, None));
                w.go(false);
                assert!(matches!(w.waits[0].1, Some(DbAsk::Fetch(_))) && w.c.fetching.contains(&w.waits[0].0));
                w.stop(&[i]);
                w.go(false);
                w.c.round_end(); // (a real loop's does this each time)
                w.go(false);
                assert_eq!(w.fetch_stops, was + 1, "{kind:?}");
                // The other's is as it was, and its answer comes.
                w.settle();
                assert_eq!((w.reqs[j].got.len(), w.c.fetching.len(), w.fetch_stops), (1, 0, was + 1), "{kind:?}");
            }
            w.reqs.clear();
            // Given up by its own request, which goes on; and its cell crashes.
            let req = CellReq::with_head("api POST /fetch/1".into(), "", br#"{"give_up_ms":1}"#);
            w.c.on_down(Down::Worker { origin: Origin::Token(900), proc: w.proc(Busy), req, stream: false });
            let ups = turn(w.c);
            assert!(ups.iter().any(|u| matches!(u, Up::Db { ask: DbAsk::Fetch(_), .. })));
            let mut all = vec![];
            for _ in 0..500 {
                std::thread::sleep(Duration::from_millis(1));
                w.c.round_begin();
                all.extend(turn(w.c));
            }
            assert!(matches!(&all[..], [Up::Answer { .. }, Up::FetchStop(_)] | [Up::FetchStop(_), Up::Answer { .. }]), "{all:?}");
            let i = w.ask(Busy, "", "POST", "/fetch/1", None);
            w.go(false);
            w.waits.clear();
            let k = w.c.ev.iter().position(|e| e.as_ref().is_some_and(|e| !e.reqs.is_empty())).unwrap();
            w.c.ev_crash(k);
            assert!(!w.c.busy());
            w.c.round_end();
            assert_eq!(w.c.fetching.len(), 0);
            w.go(false);
            assert_eq!(w.reqs[i].got, [500]);
            w.clean();
        });
    }
}

/// A batch is one transaction: it ends if all of it is to stop, not for
/// some. One stopped while it waits isn't in it.
#[test]
fn a_batch_stops_whole_or_not_at_all() {
    for fleet in [false, true] {
        alone(fleet, |w| {
            let first = w.ask(Batch, "a", "POST", "/call", None);
            w.settle(); // warm: a batch wants to know that its cell takes them
            assert_eq!(w.reqs[first].got, [200]);
            for (stop, want) in [(vec![2], [200, 200, 200]), (vec![1, 2, 3], [200, 500, 500])] {
                let all = [0; 4].map(|_| w.ask(Batch, "a", "POST", "/call", None));
                w.go(false);
                w.back(0); // the first is alone: the rest are a batch
                w.go(false);
                w.stop(&stop.iter().map(|&i| all[i]).collect::<Vec<_>>());
                w.settle();
                assert_eq!([0, 1, 3].map(|i| w.reqs[all[i]].got[0]), want, "{stop:?}");
            }
            let all = [0; 4].map(|_| w.ask(Batch, "a", "POST", "/call", None));
            w.go(false);
            w.stop(&[all[2]]);
            w.settle();
            assert_eq!(all.map(|i| w.reqs[i].got[0]), [200, 200, 499, 200]);
            w.clean();
        });
    }
}

/// Those behind the first in line are gone: it's no batch, but a request
/// like any. (Found by `random`: it went as a batch of one, and failed.)
#[test]
fn one_left_of_a_batch() {
    alone(false, |w| {
        w.ask(Batch, "a", "POST", "/call", None);
        w.settle();
        let all = [0; 4].map(|_| w.ask(Batch, "a", "POST", "/call", None));
        w.go(false);
        w.stop(&[all[2]]);
        w.c.on_down(Down::Cancel(if let Origin::Token(t) = w.reqs[all[3]].origin { t } else { unreachable!() }));
        w.settle();
        assert_eq!(all.map(|i| w.reqs[i].got[0]), [200, 200, 499, 499]);
        w.clean();
    });
}

/// A second instance goes once it has nothing to do, also when its last
/// request was stopped with an event for it in line. (Found by `random`.)
#[test]
fn an_instance_goes_with_its_last_request() {
    alone(false, |w| {
        let first = [0; 3].map(|_| w.ask(Busy, "", "POST", "/call", None));
        let last = [0; 2].map(|_| w.ask(Busy, "", "POST", "/call", None));
        w.go(false);
        assert_eq!(w.c.ev.iter().flatten().count(), 2);
        let to: Vec<CallTo> = w.waits.iter().map(|w| w.0).filter(|to| matches!(to, CallTo::Ev(1, ..))).collect();
        for to in to {
            w.c.on_down(Down::Back { to, back: Back::Answer(b"{}".to_vec()) }); // one runs, one's in line
        }
        w.waits.retain(|w| !matches!(w.0, CallTo::Ev(1, ..)));
        w.stop(&last);
        w.go(false);
        assert_eq!(w.c.ev.iter().flatten().count(), 1);
        w.settle();
        assert!(first.iter().all(|&i| w.reqs[i].got == [200]));
        w.clean();
    });
}

/// A deploy: an instance of the old version goes, at once if it's idle,
/// else with its last request. (Found by `random`: an idle one stayed, one
/// more with each deploy.)
#[test]
fn a_deploy_drops_the_old_instance() {
    alone(false, |w| {
        w.ask(Busy, "", "GET", "/hits", None);
        w.settle();
        w.deploy();
        assert_eq!(w.c.ev.iter().flatten().count(), 0, "idle");
        let i = w.ask(Busy, "", "POST", "/call", None);
        w.go(false);
        w.deploy();
        assert_eq!(w.c.ev.iter().flatten().count(), 1, "at work");
        w.settle();
        assert_eq!((&w.reqs[i].got[..], w.c.ev.iter().flatten().count()), (&[200][..], 0));
        w.clean();
    });
}

/// A socket's session: in line, only that request. At work, the session
/// goes, as in a crash, and its socket closes.
#[test]
fn a_sessions_request_stops() {
    alone(false, |w| {
        let [at, line, next] = ["/w", "/w", "/q"].map(|p| w.ask(Sess, "5", "POST", p, None));
        w.go(false);
        w.stop(&[line]);
        w.settle();
        assert_eq!([at, line, next].map(|i| w.reqs[i].got[0]), [200, 499, 200]);
        let at = w.ask(Sess, "5", "POST", "/w", None);
        w.go(false);
        w.stop(&[at]);
        w.go(false);
        assert_eq!(w.reqs[at].got, [500]);
        assert!(w.c.sessions.is_empty());
        w.clean();
    });
}

impl<E: Engine> World<'_, '_, E> {
    /// Up to where they wait, with all they wrote on disk.
    fn settle_disk(&mut self) {
        for _ in 0..10 {
            self.go(false);
            self.sync();
        }
    }
}

/// One run: `ops` things in any order, then everything comes back.
fn run<E: Engine>(w: &mut World<E>, r: &mut Rng, ops: u64) {
    let mut sock = 1 + w.next;
    // (Messages an earlier run's objects haven't seen.)
    w.next += 10;
    let messages = w.next;
    w.reqs.clear();
    for _ in 0..ops {
        match r.below(20) {
            0..=8 => {
                let id = if r.chance(0.7) { "a" } else { "b" };
                let kind = [Plain, Busy, One, One, Batch, Many, Many, Sess][r.below(8) as usize];
                let message = r.chance(0.3).then(|| messages + r.below(6));
                let some = |r: &mut Rng, all: &[(&'static str, &'static str)]| all[r.below(all.len() as u64) as usize];
                let dies = r.chance(0.05);
                let ((method, path), message) = match kind {
                    Plain => (if dies { ("GET", "/x") } else { some(r, &[("GET", "/w"), ("GET", "/p"), ("GET", "/quick")]) }, None),
                    Busy => (if dies { ("GET", "/panic/0") } else { some(r, &[("POST", "/call"), ("POST", "/tx/0"), ("GET", "/hits"), ("GET", "/join/3/1")]) }, None),
                    One => (("POST", "/two?as=*"), message),
                    Batch => (("POST", "/call"), None),
                    Many if dies => (("POST", "/panic?as=*"), None),
                    Many => (if message.is_some() { ("POST", "/two?as=*") } else { some(r, &[("POST", "/two?as=*"), ("POST", "/two?as=*"), ("POST", "/pg")]) }, message),
                    Sess => (("POST", if dies { "/x" } else { some(r, &[("", "/w"), ("", "/q")]).1 }), None),
                };
                if kind == Sess && r.chance(0.2) {
                    sock += 1;
                }
                let id = if kind == Sess { sock.to_string() } else { id.to_string() };
                w.ask(kind, &id, method, path, message);
            }
            9..=12 if !w.waits.is_empty() => {
                let i = r.below(w.waits.len() as u64) as usize;
                w.back(i);
            }
            // Of those at work, mostly; or any: its answer may be on its way.
            13..=16 if !w.reqs.is_empty() => {
                let mut all = vec![];
                for _ in 0..1 + r.below(4) {
                    let live: Vec<usize> = (0..w.reqs.len()).filter(|&i| w.reqs[i].got.is_empty() && !w.reqs[i].void).collect();
                    let i = if live.is_empty() || r.chance(0.1) { r.below(w.reqs.len() as u64) } else { live[r.below(live.len() as u64) as usize] as u64 };
                    all.push(i as usize);
                }
                w.stop(&all);
                if r.chance(0.5) {
                    w.go(false);
                    for i in all {
                        assert!(!w.at_work(w.reqs[i].origin), "stopped, and still at work: {:?}", w.reqs[i]);
                    }
                }
            }
            17 if r.chance(0.1) => w.deploy(),
            17 => w.sync(),
            // A client hangs up.
            18 if r.chance(0.5) => {
                let live: Vec<u64> = w.reqs.iter().filter(|q| q.got.is_empty() && q.kind != Sess).filter_map(|q| if let Origin::Token(t) = q.origin { Some(t) } else { None }).collect();
                if !live.is_empty() {
                    w.c.on_down(Down::Cancel(live[r.below(live.len() as u64) as usize]));
                }
            }
            // Its object goes to another node, and comes back empty.
            19 if w.fleet && r.chance(0.3) => {
                let kind = [One, Batch, Many][r.below(3) as usize];
                let name = w.name(kind, "b");
                w.go(false);
                w.c.on_down(Down::Drop { name: name.clone() });
                for q in w.reqs.iter_mut().filter(|q| q.name == name) {
                    q.void = true;
                }
                w.restore(&name);
            }
            _ => {}
        }
        if r.chance(0.7) {
            w.go(r.chance(0.5));
        }
    }
    w.settle();
    // Each was answered as it should be: nobody's failed but by its own
    // stop, its own crash, or one it shares a cell with.
    for q in w.reqs.iter().filter(|q| !q.void) {
        let shared = matches!(q.kind, Busy | Many | Sess) && w.reqs.iter().any(|p| (p.kind, &p.name) == (q.kind, &q.name) && (p.dies || p.kind == Sess && p.stopped));
        let ok = matches!(q.got[..], [200] | [400]) || q.stopped || q.dies || shared || q.message && q.got == [503] || q.message && q.kind == Many && matches!(q.got[..], [409] | [425] | [503]);
        // (A client that hung up while it was in line.)
        assert!(ok || q.got == [499], "{q:?}");
    }
    // All of it, or nothing.
    for (kind, id) in [(One, "a"), (One, "b"), (Many, "a"), (Many, "b")] {
        let (marks, name) = (w.marks(kind, id), w.name(kind, id));
        let mark = |k: &str, when: &str| marks.get(&format!("{k} {when}")).copied().unwrap_or(0);
        let mut keys: Vec<&String> = w.reqs.iter().filter(|q| q.name == name && !q.void && !q.dies).map(|q| &q.key).collect();
        keys.sort();
        keys.dedup();
        for k in keys {
            let mine: Vec<&Req> = w.reqs.iter().filter(|q| q.name == name && q.key == *k && !q.void).collect();
            let done = mine.iter().any(|q| q.got == [200]);
            let (before, after) = (mark(k, "before"), mark(k, "after"));
            if mine[0].message || kind == One {
                assert!(after <= 1, "{k} in {name}, done {after} times: {mine:?}");
            }
            if kind == One {
                assert_eq!((before, after), (done as u64, done as u64), "{k} in {name}: {mine:?}");
            } else if before + after > 0 || !mine.iter().all(|q| q.got == [200]) {
                // (Stopped in its last stretch, it may have done it.)
                assert!(after == 1 || !done, "{k} in {name}: answered, and not done: {mine:?}");
                assert!(after == 0 || done || mine.iter().any(|q| q.stopped), "{k} in {name}: done, and failed: {mine:?}");
                assert!(before >= after, "{k} in {name}");
            }
        }
    }
    w.clean();
}

/// `COMBD_STOPS`: how many seeds (each alone and in a fleet, and ten runs
/// one after the other on the same cells, as they start slowly), and
/// `COMBD_STOPS_FROM` the first. A failure says its seed.
fn random<E: Engine + Sync>(eng: &E, toml: &str, modules: &[(&str, Vec<u8>)], seeds: u64) {
    let num = |k: &str, or| std::env::var(k).ok().and_then(|n| n.parse().ok()).unwrap_or(or);
    let (from, n) = (num("COMBD_STOPS_FROM", 1), num("COMBD_STOPS", seeds));
    for seed in from..from + n {
        for fleet in [false, true] {
            let one = std::panic::AssertUnwindSafe(|| {
                world(eng, fleet, toml, modules, |w| {
                    let mut r = Rng::new(seed);
                    for _ in 0..10 {
                        let ops = 20 + r.below(200);
                        run(w, &mut r, ops);
                    }
                });
            });
            if let Err(e) = std::panic::catch_unwind(one) {
                eprintln!("STOPS seed {seed}, fleet {fleet}");
                std::panic::resume_unwind(e);
            }
        }
    }
}

#[test]
fn stops_in_any_order() {
    random(&crate::interp::Interp { max_pages: 16384 }, APP, &modules(), 15);
}

/// The same, compiled, as nodes run them: a cell that's stopped goes with
/// the stack it waits on. Slow (it compiles), so: `--features aot-lite --
/// --include-ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn stops_in_any_order_compiled() {
    let (dir, modules) = (crate::store::tempdir::Dir::new(), modules());
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (_, wasm) in &modules {
        let so = dir.0.join(format!("{}.so", crate::builds::module_id(wasm)));
        crate::build::build(wasm, &here.join("aot"), &here.join("target/aot-builds"), &so, None, None).unwrap();
    }
    let eng = crate::both::Both { builds: Some(dir.0.clone()), ..crate::both() };
    let toml = modules.iter().fold(APP.to_string(), |t, (name, _)| format!("{t}\n[modules.{name}]\nengine = \"compiled\"\n"));
    random(&eng, &toml, &modules, 15);
}
