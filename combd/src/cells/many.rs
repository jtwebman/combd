//! Objects that take other requests while one waits (`max_concurrent` on a
//! durable process). `spec/Many.tla` is the model, and what it rests on:
//! - A request runs in stretches, each up to where its cell waits, one at a
//!   time. A stretch is a transaction of its own.
//! - What a stretch lets out (an answer, a `call`, a query, a send) goes
//!   through the output gate as an answer does, even if it wrote nothing: it
//!   may have read what another wrote.
//! - A message is noted as done, and an alarm cleared, by the stretch that
//!   answers it. A repeat of one that's part-way is turned away.
//!
//! The cell is an event cell (`on_request`, `on_event`), and it's the
//! object's one cell: a crash takes every request that's part-way with it.
//! What earlier stretches committed stays.

use super::*;
use crate::host::MAX_WS_OUT;

/// The instance in a ticket (`CallTo::Ev`) that's an object's.
pub(super) const MANY: usize = usize::MAX;
/// An object with more than this let out and not yet proven starts nothing
/// more until it has left: it can't fill memory faster than the gate opens.
const MAX_UNPROVEN: usize = 2 * MAX_WS_OUT;
/// A message given up on is off the list once its object, told so, answers.
/// If it never does (a crash), it's due again: past a request's time.
const TOLD_MS: i64 = 30_000;

const CRASHED: &str = "{\"error\":\"the cell crashed\"}";
const STORAGE: &str = "{\"error\":\"storage\"}";

/// An object's requests part-way, in its cell.
pub(super) struct Many {
    /// Its cell's: what comes for an earlier cell's requests is dropped.
    gen: u64,
    proc: usize,
    max: usize,
    reqs: HashMap<u64, Part>,
    tickets: HashMap<u64, u64>,
    /// Waits that are over: ticket, request, and what came.
    queue: VecDeque<(u64, u64, Vec<u8>)>,
    /// The request whose stretch runs.
    running: u64,
}

/// A request part-way.
pub(super) struct Part {
    q: EvReq,
    /// In its first stretch.
    first: bool,
    /// The cell answered it (`q.responded`: its client has an answer, which
    /// may be the host's: it took too long).
    answered: bool,
    /// What its answer settles: the message it is, the alarm it is, the
    /// message it's told of.
    note: Option<Note>,
    alarm: Option<i64>,
    unsent: Option<jobs::Row>,
    tick: bool,
    /// A handshake's socket, until it's answered, and sends to it: they go
    /// after the 101.
    sock: Option<u64>,
    early: Vec<WsOut>,
}

impl Part {
    pub(super) fn new(origin: Origin, note: Option<Note>, alarm: Option<i64>, unsent: Option<jobs::Row>, sock: Option<u64>) -> Part {
        let q = EvReq { origin, responded: false, streams: false, open: 0, handles: vec![], start: Instant::now(), stopped: false };
        Part { q, first: true, answered: false, note, alarm, unsent, tick: false, sock, early: vec![] }
    }
}

impl Many {
    pub(super) fn new(gen: u64, proc: usize, max: usize) -> Many {
        Many { gen, proc, max, reqs: HashMap::new(), tickets: HashMap::new(), queue: VecDeque::new(), running: 0 }
    }

    pub(super) fn waits(&self, gen: u64, ticket: u64) -> bool {
        self.gen == gen && self.tickets.contains_key(&ticket)
    }

    pub(super) fn part_way(&self) -> bool {
        !self.reqs.is_empty()
    }

    #[cfg(test)]
    pub(super) fn origins(&self) -> impl Iterator<Item = Origin> + '_ {
        self.reqs.values().map(|p| p.q.origin)
    }

    /// A beat is part-way.
    pub(super) fn ticking(&self) -> bool {
        self.reqs.values().any(|p| p.tick)
    }

    /// Is the message `req` is at work here?
    pub(super) fn doing(&self, req: &CellReq) -> bool {
        self.part_way() && jobs::note_of(req).is_some_and(|n| self.reqs.values().filter_map(|p| p.note.as_ref()).any(|m| (&m.from, m.id) == (&n.from, n.id)))
    }

    /// The requests whose clients have no answer.
    pub(super) fn unanswered(self) -> impl Iterator<Item = Origin> {
        self.reqs.into_values().filter(|p| !p.q.responded).map(|p| p.q.origin)
    }
}

/// What a stretch committed.
struct Stretch {
    answers: Vec<(u64, Vec<u8>)>,
    out: Vec<WsOut>,
    timers: Vec<(u64, u64)>,
    closes: Vec<u64>,
    /// `fetch`es in `out`: who waits for each.
    fetches: Vec<CallTo>,
    /// Queries on handles the request doesn't have.
    refused: Vec<(u64, Vec<u8>)>,
    wrote: bool,
    /// When the object must next wake, and whether the index should hear.
    wake: Option<i64>,
    dirty: bool,
    jobs: bool,
}

impl<E: Engine> CellLoop<'_, E> {
    /// May `o` start no more requests now?
    pub(super) fn many_full(&self, o: &Object<E>, name: &str) -> bool {
        let Some(m) = &o.many else { return false };
        // On an old version's code: once those part-way are done, the new
        // one takes over (`run_object`), unless a game's in play.
        let last = || self.app.procs[m.proc].retired && !self.ticks.contains_key(name) && o.socks.as_ref().is_none_or(|s| s.is_empty());
        m.reqs.len() >= m.max || o.unproven > MAX_UNPROVEN || m.part_way() && last()
    }

    /// Begin a request's first stretch, in the open transaction.
    pub(super) fn many_request(&mut self, name: &str, mut cell: Cell<E>, req: CellReq, mut part: Part, ws_drop: Vec<u64>) -> Runs {
        self.next_ev_req += 1;
        let id = self.next_ev_req;
        let o = self.objects.get_mut(name).unwrap();
        let m = o.many.as_mut().unwrap();
        part.tick = req.method() == "TICK";
        m.reqs.insert(id, part);
        self.many.insert(m.gen, name.to_string());
        callback(&mut cell, m.reqs.keys().copied().collect());
        let begun = on_request(&mut cell, id, req);
        if self.many_go(name, cell, id, ws_drop, begun) { Runs::Yes } else { Runs::Done }
    }

    /// The next wait that's over goes to the cell. `false`: there's none.
    pub(super) fn many_event(&mut self, name: &str) -> bool {
        let Some(o) = self.objects.get_mut(name) else { return false };
        if o.unproven > MAX_UNPROVEN {
            return true; // `next_waiting` again, once it has left
        }
        let Some(m) = o.many.as_mut() else { return false };
        let (ticket, req, payload) = loop {
            match m.queue.pop_front() {
                Some(e) if m.reqs.contains_key(&e.1) => break e,
                Some(_) => {} // its request ran out of time
                None => return false,
            }
        };
        let Some(mut cell) = o.cell.take() else { return false };
        callback(&mut cell, m.reqs.keys().copied().collect());
        let gone = self.ws_gone.get(name);
        let socks = o.socks.iter().flatten().copied().filter(|id| !gone.is_some_and(|g| g.contains(id)));
        let n = payload.len() as u64;
        let h = cell.host();
        h.ws_ids = socks.chain(m.reqs[&req].sock).collect();
        h.ws_out.clear();
        h.ev_payload = payload;
        let begun = o.db.lock().unwrap().begin().map_err(|e| format!("begin failed: {e}"));
        let begun = begun.and_then(|()| cell.vm.begin("on_event", &[ticket, n]));
        if !self.many_go(name, cell, req, vec![], begun) {
            self.next_waiting(name); // with a new cell
        }
        true
    }

    /// Request `id`'s stretch has begun: run it. `false`: it didn't begin,
    /// and that crashed the cell.
    fn many_go(&mut self, name: &str, mut cell: Cell<E>, id: u64, ws_drop: Vec<u64>, begun: Result<(), String>) -> bool {
        let o = self.objects.get_mut(name).unwrap();
        let m = o.many.as_mut().unwrap();
        m.running = id;
        if let Err(why) = begun {
            crashed(&mut cell, |_| format!("object {name:?} trapped starting: {why}"));
            self.many_crash(name, CRASHED);
            return false;
        }
        o.busy = true;
        self.tasks.push_back(Task { origin: Origin::Ev, cell, obj: Some(name.to_string()), db: Arc::downgrade(&o.db), ws_open: None, ws_drop, pg: vec![], ev: Some(m.gen as usize), more: vec![] });
        true
    }

    /// A stretch is over: commit it, and hold what it lets out until that's
    /// safe. Then the next.
    pub(super) fn many_finish(&mut self, t: Task<E>, trap: Option<String>) {
        let Task { mut cell, obj, ws_drop, ev, .. } = t;
        cell.host().end_line();
        let name = obj.expect("an object's");
        // (Dropped while this ran, and maybe back.)
        let Some(o) = self.objects.get_mut(&name).filter(|o| o.many.as_ref().is_some_and(|m| Some(m.gen as usize) == ev)) else { return };
        o.busy = false;
        o.last_used = Instant::now();
        let beat = cell.host().tick.take();
        let done = match trap {
            Some(trap) => Err((format!("trapped: {trap}{}", said(&mut cell)), CRASHED)),
            None => self.many_commit(&name, &mut cell),
        };
        match done {
            Ok(s) => {
                cell.host().out.clear();
                self.objects.get_mut(&name).unwrap().cell = Some(cell);
                if let Some(ms) = beat {
                    self.beat(&name, ms);
                }
                self.many_release(&name, s, &ws_drop);
            }
            Err((why, reply)) => {
                crashed(&mut cell, |_| format!("object {name:?} {why}"));
                self.many_crash(&name, reply);
            }
        }
        self.next_waiting(&name);
    }

    /// Commit what the running stretch wrote, with what goes with it. An
    /// `Err` (why, and what to tell its clients): the cell must go, as its
    /// memory and storage no longer agree.
    fn many_commit(&mut self, name: &str, cell: &mut Cell<E>) -> Result<Stretch, (String, &'static str)> {
        let proc = cell.proc;
        let h = cell.host();
        let (sends, actions) = (std::mem::take(&mut h.ws_out), std::mem::take(&mut h.ev_out));
        let mut fired = std::mem::take(&mut h.alarm_dirty);
        let o = self.objects.get_mut(name).unwrap();
        let m = o.many.as_mut().unwrap();
        let asks = actions.iter().filter(|a| matches!(a, EvAction::Async { .. })).count();
        if m.tickets.len() + m.queue.len() + asks > MAX_EV_TICKETS {
            return Err((format!("has over {MAX_EV_TICKETS} things in flight"), CRASHED));
        }
        let first = m.reqs.get(&m.running).is_some_and(|p| p.first);
        if let Some(p) = m.reqs.get_mut(&m.running).filter(|p| !p.first) {
            p.q.open = p.q.open.saturating_sub(1);
        }
        let mut s = Stretch { answers: vec![], out: vec![], timers: vec![], closes: vec![], fetches: vec![], refused: vec![], wrote: false, wake: None, dirty: false, jobs: false };
        let (mut ops, mut later) = (vec![], vec![]);
        for a in actions {
            match a {
                EvAction::Respond(req, text) => {
                    if m.reqs.get(&req).is_some_and(|p| !p.answered) && !s.answers.iter().any(|(r, _)| *r == req) {
                        s.answers.push((req, text));
                    }
                }
                EvAction::Async { req, ticket, op } => {
                    if let Some(p) = m.reqs.get_mut(&req) {
                        p.q.open += 1;
                        m.tickets.insert(ticket, req);
                        ops.push((req, ticket, op));
                    }
                }
                EvAction::Cancel(req, ticket) => {
                    if m.tickets.get(&ticket) == Some(&req) {
                        m.tickets.remove(&ticket);
                        ops.retain(|&(_, t, _)| t != ticket);
                        if let Some(p) = m.reqs.get_mut(&req) {
                            p.q.open = p.q.open.saturating_sub(1);
                        }
                    }
                }
                EvAction::Send(msg) => later.push(WsOut::Message(msg)),
                EvAction::Start(..) | EvAction::Cut(_) | EvAction::Stream(..) => {}
                EvAction::PgClose(req, h) => {
                    if let Some(p) = m.reqs.get_mut(&req).filter(|p| p.q.handles.contains(&h)) {
                        p.q.handles.retain(|&x| x != h);
                        s.closes.push(h);
                    }
                }
            }
        }
        // Sends to a handshake's own socket wait for its 101.
        for out in sends {
            let id = out.id();
            let hello = m.reqs.iter_mut().find(|(r, p)| id != 0 && p.sock == Some(id) && !s.answers.iter().any(|(a, _)| a == *r));
            match hello {
                Some((_, p)) => p.early.push(out),
                None => s.out.push(out),
            }
        }
        if m.reqs.values().any(|p| p.early.iter().map(WsOut::len).sum::<usize>() > MAX_WS_OUT) {
            return Err(("sent over 16 MB on a socket it hasn't accepted".into(), CRASHED));
        }
        for (req, ticket, op) in ops {
            let to = CallTo::Ev(MANY, m.gen, ticket);
            s.out.push(match op {
                AsyncOp::Timer(ms) => {
                    s.timers.push((ticket, ms));
                    continue;
                }
                AsyncOp::Call(msg) => WsOut::Call(to, msg),
                AsyncOp::Fetch(r) => {
                    s.fetches.push(to);
                    WsOut::Db(to, DbAsk::Fetch(r))
                }
                AsyncOp::PgOpen(r) => WsOut::Db(to, DbAsk::Open(r)),
                AsyncOp::PgQuery(0, r) => WsOut::Db(to, DbAsk::Query(r)),
                AsyncOp::PgQuery(h, r) if m.reqs[&req].q.handles.contains(&h) => WsOut::Db(to, DbAsk::QueryOn(h, r)),
                AsyncOp::PgQuery(h, _) => {
                    s.refused.push((ticket, json_err(&format!("pg_query_async: no such handle {h}"))));
                    continue;
                }
                // An object's bodies are whole: there's no stream.
                AsyncOp::BodyRead(_) | AsyncOp::AnswerWrite(_) => {
                    s.refused.push((ticket, vec![WHOLE_EV]));
                    continue;
                }
                AsyncOp::Stream(..) => {
                    s.refused.push((ticket, vec![GONE_EV]));
                    continue;
                }
            });
        }
        s.out.extend(later);

        let storage = |e: rusqlite::Error| (format!("can't commit: {e}"), STORAGE);
        let db = o.db.lock().unwrap();
        let mut notes = vec![];
        for (req, text) in &s.answers {
            let p = &m.reqs[req];
            notes.extend(p.note.clone().filter(|_| ok_status(text)));
            fired |= p.alarm.is_some();
            if !p.first && p.alarm.is_some() {
                db.alarm_part(None).map_err(storage)?;
            }
            if let Some((id, ..)) = p.unsent.as_ref().filter(|_| !p.first) {
                db.job_drop(*id).map_err(storage)?;
            }
            if let Some(id) = ws_accepted(text, p.sock).filter(|_| !p.q.responded) {
                db.update_sockets(Some(id), &[]).map_err(storage)?;
            }
        }
        // What the first stretch took off the object's list is kept until
        // the request is answered.
        if first && !s.answers.iter().any(|(r, _)| *r == m.running) {
            let p = m.reqs.get_mut(&m.running).unwrap();
            if p.alarm.is_some() {
                db.alarm_part(p.alarm).map_err(storage)?;
                fired = true;
            }
            if let Some(row) = &mut p.unsent {
                db.job_put(row, now_ms() + self.app.procs[proc].lasts().as_millis() as i64 + TOLD_MS).map_err(storage)?;
                row.2 = vec![];
            }
        }
        s.jobs = jobs::commit(&db, notes, &self.app, proc, &mut s.out);
        s.wake = db.wake();
        s.dirty = fired || (s.jobs && s.wake != o.wake);
        // As `finish_task`: in the index before the commit.
        if s.dirty && self.set.node.is_none() {
            sooner(self.cells, name, &mut o.indexed, s.wake);
        }
        s.wrote = db.commit().map_err(storage)?;
        Ok(s)
    }

    /// A stretch committed: its answers, and all else it let out, wait for
    /// that to be safe, and what's only its own starts.
    fn many_release(&mut self, name: &str, mut s: Stretch, ws_drop: &[u64]) {
        let o = self.objects.get_mut(name).unwrap();
        let m = o.many.as_mut().unwrap();
        let gen = m.gen;
        let first = m.reqs.get_mut(&m.running).is_some_and(|p| std::mem::take(&mut p.first));
        let (mut replies, mut joined, mut early, mut alarms) = (vec![], vec![], vec![], vec![]);
        for (req, text) in s.answers {
            let p = m.reqs.get_mut(&req).unwrap();
            p.answered = true;
            (p.note, p.unsent) = (None, None);
            if let (Some(_), Origin::Alarm { tries, .. }) = (p.alarm.take(), p.q.origin) {
                alarms.push(tries);
            }
            let (sock, hello) = (p.sock.take(), std::mem::take(&mut p.early));
            if !std::mem::replace(&mut p.q.responded, true) {
                if let Some(id) = ws_accepted(&text, sock) {
                    joined.push(id);
                    early.extend(hello);
                }
                replies.push((p.q.origin, Reply::from_cell(text)));
            }
        }
        s.out.splice(..0, early);
        let bytes: usize = s.out.iter().map(WsOut::len).sum();
        if self.set.node.is_some() {
            let mut wrote = s.wrote.then_some(s.wake);
            o.unproven += bytes;
            let mut all = replies.into_iter().filter_map(|(o, r)| if let Origin::Fleet(req) = o { Some((req, r)) } else { None });
            if let Some((req, reply)) = all.next() {
                let rest = all.collect();
                let _ = self.up(Up::Ran { name: name.to_string(), req, reply, wrote: wrote.take(), ws: vec![], rest });
            }
            // With nothing to let out too: what it wrote must be sealed
            // before what others read of it leaves.
            if wrote.is_some() || !s.out.is_empty() {
                let _ = self.up(Up::Part { name: name.to_string(), wrote, ws: s.out });
            }
        } else {
            if s.wrote {
                o.committed += 1;
                self.cells.stats.commits.fetch_add(1, Relaxed);
            }
            replies.push((Origin::Discard, Reply::new(200, "")));
            let last = replies.len() - 1;
            let held = o.committed > o.synced;
            for (i, (origin, reply)) in replies.into_iter().enumerate() {
                let out = if i == last { std::mem::take(&mut s.out) } else { vec![] };
                let o = self.objects.get_mut(name).unwrap();
                if !held {
                    let _ = self.release(Some(name), origin, reply, out);
                } else if i < last || !out.is_empty() {
                    o.unproven += out.iter().map(WsOut::len).sum::<usize>();
                    o.held.push((o.committed, origin, reply, out));
                }
            }
            if s.dirty {
                self.next_wake(name, s.wake);
            } else if s.jobs {
                // Due sooner than an alarm at work, which the index has.
                if let Some(at) = self.objects[name].db.lock().unwrap().soon() {
                    self.alarms.push(Reverse((at, name.to_string())));
                }
            }
            for tries in alarms {
                self.alarm_done(name, true, tries);
            }
            self.kick_sync(name);
        }
        if first {
            self.sockets_committed(name, None, ws_drop);
        }
        for id in joined {
            self.sockets_committed(name, Some(id), &[]);
        }
        for (ticket, ms) in s.timers {
            self.ev_timers.push(Reverse((Instant::now() + Duration::from_millis(ms), MANY, gen, ticket)));
        }
        for (ticket, why) in s.refused {
            self.defer(CallTo::Ev(MANY, gen, ticket), why);
        }
        for h in s.closes {
            self.pg_close(h);
        }
        self.fetching.extend(s.fetches);
        // (Or stopped while this ran.)
        self.many_reap(name, |p| p.q.stopped || p.q.responded && p.q.open == 0);
    }

    /// What a request waited for is here.
    pub(super) fn many_done(&mut self, gen: u64, ticket: u64, done: Back) {
        let name = self.many.get(&gen).cloned();
        let m = name.as_ref().and_then(|n| self.objects.get_mut(n)).and_then(|o| o.many.as_mut()).filter(|m| m.gen == gen);
        let to = m.and_then(|m| Some((m.tickets.remove(&ticket)?, m)));
        let (Some(name), Some((req, m))) = (name, to) else {
            if let Back::Handle(h, _) = done {
                let _ = self.up(Up::DbClose(h));
            }
            return;
        };
        let payload = match done {
            Back::Answer(a) => a,
            Back::Failed(e) => json_err(&e),
            Back::Handle(h, idle) => {
                self.pg_of.insert(h, (None, idle));
                m.reqs.get_mut(&req).expect("a ticket's request").q.handles.push(h);
                serde_json::json!({ "handle": h }).to_string().into_bytes()
            }
        };
        m.queue.push_back((ticket, req, payload));
        self.next_waiting(&name);
    }

    /// Requests past their time, or stopped, as an event cell's (`ev_tick`).
    pub(super) fn many_late(&mut self) {
        for name in self.many.values().cloned().collect::<Vec<_>>() {
            let app = self.app.clone();
            let Some(o) = self.objects.get_mut(&name) else { continue };
            let Some(m) = o.many.as_mut() else { continue };
            let Some(p) = app.proc_of(&name) else { continue };
            let (answer_in, lasts) = (p.answer_in(), p.lasts());
            let mut late = vec![];
            for p in m.reqs.values_mut().filter(|p| !p.q.responded && (p.q.stopped || p.q.start.elapsed() > answer_in)) {
                p.q.responded = true;
                late.push(p.q.origin);
            }
            // (One may be in the middle of a stretch: next time.)
            let over = !o.busy && m.reqs.values().any(|p| p.q.stopped || p.q.start.elapsed() > lasts);
            for origin in late {
                self.refuse(&name, origin, Reply::new(504, "{\"error\":\"the cell didn't answer in time\"}"));
            }
            if over {
                self.many_reap(&name, |p| p.q.stopped || p.q.start.elapsed() > lasts);
                self.next_waiting(&name);
            }
        }
    }

    /// Those in `all` are to stop: `true` if there's one.
    pub(super) fn many_stop(&mut self, all: &HashSet<Origin>) -> bool {
        let mut any = false;
        for name in self.many.values() {
            let reqs = self.objects.get_mut(name).and_then(|o| o.many.as_mut()).into_iter().flat_map(|m| m.reqs.values_mut());
            for p in reqs.filter(|p| all.contains(&p.q.origin)) {
                (p.q.stopped, any) = (true, true);
            }
        }
        any
    }

    /// Requests that are `done`: gone, with what they hold.
    fn many_reap(&mut self, name: &str, done: impl Fn(&Part) -> bool) {
        let Some(m) = self.objects.get_mut(name).and_then(|o| o.many.as_mut()) else { return };
        let ids: Vec<u64> = m.reqs.iter().filter(|(_, p)| done(p)).map(|(&id, _)| id).collect();
        let gone: Vec<Part> = ids.iter().filter_map(|id| m.reqs.remove(id)).collect();
        m.tickets.retain(|_, r| !ids.contains(r));
        if m.reqs.is_empty() {
            self.many.remove(&m.gen);
        }
        self.many_end(name, gone);
    }

    /// Handles close, and an alarm that wasn't done is due again.
    fn many_end(&mut self, name: &str, gone: Vec<Part>) {
        for p in gone {
            for h in p.q.handles {
                self.pg_close(h);
            }
            if p.alarm.is_some() {
                if let Some(o) = self.objects.get(name) {
                    o.db.lock().unwrap().alarm_cut();
                }
                if let Origin::Alarm { tries, .. } = p.q.origin {
                    self.alarm_done(name, false, tries);
                }
            }
        }
    }

    /// The cell is gone, and every request part-way with it. Let it crash.
    fn many_crash(&mut self, name: &str, reply: &'static str) {
        let Some(o) = self.objects.get_mut(name) else { return };
        o.db.lock().unwrap().rollback();
        let Some(m) = o.many.take() else { return };
        self.many.remove(&m.gen);
        let gone: Vec<Part> = m.reqs.into_values().collect();
        for p in gone.iter().filter(|p| !p.q.responded) {
            self.refuse(name, p.q.origin, Reply::new(500, reply));
        }
        self.many_end(name, gone);
    }

    /// Its object leaves memory.
    pub(super) fn many_forget(&mut self, m: &Many) {
        self.many.remove(&m.gen);
        for h in m.reqs.values().flat_map(|p| p.q.handles.clone()) {
            self.pg_close(h);
        }
    }
}
