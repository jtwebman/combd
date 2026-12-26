//! Async handlers, for an `http` process, or a durable object with
//! `max_concurrent`: one instance takes many requests at once, and goes on
//! with the others where one waits.
//!
//! ```ignore
//! use combd_sdk::{cell_async, json, task, Request, Response};
//!
//! async fn handle(req: Request<'_>) -> Response {
//!     let (ann, bob) = task::join(
//!         task::call(&json!({ "to": "player", "id": "ann", "path": "/stats" })),
//!         task::call(&json!({ "to": "player", "id": "bob", "path": "/stats" })),
//!     ).await;
//!     Response::json(200, &json!([ann, bob]))
//! }
//!
//! cell_async!(handle);
//! ```
//!
//! How it works: the host calls `on_request` for a new request and
//! `on_event` when something a request waits on is done, and never both at
//! once. Each wait is a ticket. A future that waits (`Wait`) asks the host
//! when it's first polled, keeps its waker under the ticket, and is ready
//! once the ticket's data is in. A new thing to wait on is one `ask`, with
//! its host call.
//!
//! In an object, each stretch between two waits is a transaction: what it
//! wrote is committed before what it asked for goes out, and others may
//! have changed the object when it comes back. So read again after a wait
//! what you read before it. A crash undoes the stretch it's in, and fails
//! every request that's part-way.
//!
//! Only waiting lets other requests run: a loop that never awaits holds up
//! every request on the instance. So do the calls that aren't in this
//! module (`pg::query`, `call`): here, use this module's.

use crate::{to_json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

/// The host drops a request, and whatever it waits on, this long after it
/// came (30 s to answer, or the process's `timeout_ms` if that's longer, and
/// 30 s more): nothing more arrives for it, so its tasks go too.
fn request_ms() -> u64 {
    thread_local!(static MS: u64 = host::timeout().and_then(|ms| ms.parse().ok()).unwrap_or(0).max(30_000) + 30_000);
    MS.with(|ms| *ms)
}

/// The host's longest timer. A longer `sleep` is several.
const MAX_TIMER_MS: u64 = 30_000;
/// The host's largest message to another process. Over it, the host crashes
/// the instance and every request on it: here it's an error. (A statement
/// may be `MAX_BIG`.)
const MAX_ASK: usize = 1 << 20;
/// What one callback may hand the host in all (its cap is 16 MB; the rest
/// is room for a short error).
const MAX_ASKED: usize = (16 << 20) - (64 << 10);
/// Tasks on one instance (`spawn` in a loop).
const MAX_TASKS: usize = 10_000;
/// How often a request's tasks are dropped, with what that spawned.
const MAX_ROUNDS: u32 = 100;

type Work = Pin<Box<dyn Future<Output = ()>>>;

/// A handler, or work it spawned.
struct Task {
    req: u64,
    /// `None` while it's being polled.
    work: Option<Work>,
    wakeup: Arc<Wakeup>,
}

/// A request with tasks, or with dropped waits still to clean up after.
struct Req {
    started: u64,
    tasks: usize,
    late: usize,
    stream: Streams,
}

/// A request's streams (`stream`). Their tickets are here, not in the
/// futures that wait on them: one that's dropped halfway loses nothing.
#[derive(Default)]
struct Streams {
    /// It has asked for some of its body, or begun its answer.
    used: bool,
    read: Option<u64>,
    write: Option<u64>,
    /// How many of its fetches wait on their servers.
    fetches: usize,
    /// Its answer has begun, and isn't `done` yet.
    open: bool,
}

/// What a ticket's data is for.
enum Ticket {
    /// A future waits for it.
    For(Waker),
    /// It's here, until the future is polled.
    Back(Vec<u8>),
    /// The future was dropped, and this cleans up after what comes.
    Late(u64, Cleanup),
}

/// Given the request and the data that came too late.
type Cleanup = fn(u64, &[u8]);

#[derive(Default)]
struct Core {
    tasks: HashMap<u64, Task>,
    next_task: u64,
    tickets: HashMap<u64, Ticket>,
    /// By id: the host counts up, so the oldest is first.
    reqs: BTreeMap<u64, Req>,
    /// The request whose task is running (0: none).
    req: u64,
    /// The running task's request is over, the host says.
    over: bool,
    /// Bytes handed to the host in this callback (`MAX_ASKED`).
    asked: usize,
}

thread_local! {
    /// Never borrowed while a task's future is polled or dropped, or while
    /// a waker is: they come back here.
    static CORE: RefCell<Core> = RefCell::default();
    /// Tasks to poll, in order.
    static READY: RefCell<VecDeque<u64>> = const { RefCell::new(VecDeque::new()) };
}

fn core<T>(f: impl FnOnce(&mut Core) -> T) -> T {
    CORE.with(|c| f(&mut c.borrow_mut()))
}

/// A task's waker: it puts the task in line, once.
struct Wakeup {
    task: u64,
    queued: AtomicBool,
}

impl Wake for Wakeup {
    fn wake(self: Arc<Self>) {
        if !self.queued.swap(true, Relaxed) {
            READY.with(|r| r.borrow_mut().push_back(self.task));
        }
    }
}

/// Start a task for request `req`; `run` polls it first.
fn start(req: u64, work: Work) {
    let wakeup = core(|c| {
        assert!(c.tasks.len() < MAX_TASKS, "over {MAX_TASKS} tasks on one instance");
        c.next_task += 1;
        let wakeup = Arc::new(Wakeup { task: c.next_task, queued: AtomicBool::new(false) });
        c.tasks.insert(c.next_task, Task { req, work: Some(work), wakeup: wakeup.clone() });
        c.reqs.entry(req).or_insert_with(|| Req { started: host::monotonic_ms(), tasks: 0, late: 0, stream: Streams::default() }).tasks += 1;
        wakeup
    });
    wakeup.wake();
}

/// Poll what's ready until nothing is.
fn run() {
    while let Some(id) = READY.with(|r| r.borrow_mut().pop_front()) {
        // (Gone: it finished, or its request is over, after it was woken.)
        let Some((req, mut work, wakeup)) = core(|c| {
            let t = c.tasks.get_mut(&id)?;
            c.req = t.req;
            Some((t.req, t.work.take()?, t.wakeup.clone()))
        }) else { continue };
        wakeup.queued.store(false, Relaxed);
        let done = work.as_mut().poll(&mut Context::from_waker(&Waker::from(wakeup))).is_ready();
        let over = core(|c| std::mem::take(&mut c.over));
        if done || over {
            drop(work);
            core(|c| {
                c.tasks.remove(&id);
                if let Some(r) = c.reqs.get_mut(&req) {
                    r.tasks -= 1;
                }
                c.forget_if_done(req)
            });
        } else {
            core(|c| c.tasks.get_mut(&id).expect("only `run` ends a running task").work = Some(work));
        }
        if over {
            drop_request(req);
        }
        core(|c| c.req = 0);
    }
}

impl Core {
    fn forget_if_done(&mut self, req: u64) -> Vec<(u64, Waker)> {
        if self.reqs.get(&req).is_none_or(|r| r.tasks > 0 || r.late > 0) {
            return vec![];
        }
        let waits = self.end_streams(req);
        self.reqs.remove(&req);
        waits
    }

    /// `req`'s streams are over: the tickets it still waited for, and who
    /// did. (Not to be dropped in here, as a waker may be anyone's.)
    fn end_streams(&mut self, req: u64) -> Vec<(u64, Waker)> {
        let Some(s) = self.reqs.get_mut(&req).map(|r| &mut r.stream) else { return vec![] };
        let all = [s.read.take(), s.write.take()];
        all.into_iter().flatten().filter_map(|t| if let Some(Ticket::For(w)) = self.tickets.remove(&t) { Some((t, w)) } else { None }).collect()
    }

    /// The oldest request that has run out of time, and whether it waits on
    /// a stream. (Those that stream start over as bytes move, so the ones
    /// that are still in time are passed over.)
    fn lapsed(&self, now: u64, lasts: u64) -> Option<(u64, bool)> {
        let old = |r: &Req| now.saturating_sub(r.started) > lasts;
        let (&id, r) = self.reqs.iter().take_while(|(_, r)| r.stream.used || old(r)).find(|(_, r)| old(r))?;
        Some((id, r.stream.read.or(r.stream.write).is_some() || r.stream.fetches > 0))
    }
}

/// A request the host has dropped: its tasks go, and nothing's coming for it.
fn drop_request(req: u64) {
    let tasks = || -> Vec<Task> {
        core(|c| {
            let ids: Vec<u64> = c.tasks.iter().filter(|(_, t)| t.req == req).map(|(&id, _)| id).collect();
            ids.iter().filter_map(|id| c.tasks.remove(id)).collect()
        })
    };
    // (What a drop runs may look at which request it's in.)
    core(|c| c.req = req);
    // A drop may spawn (sqlx gives a connection back so), and that task goes
    // too: what it waits for may never come.
    for _ in 0..MAX_ROUNDS {
        let gone = tasks();
        if gone.is_empty() {
            break;
        }
        drop(gone);
    }
    // One that spawns itself again each time is only forgotten.
    std::mem::forget(tasks());
    core(|c| {
        c.req = 0;
        c.tickets.retain(|_, t| !matches!(t, Ticket::Late(r, _) if *r == req));
        let waits = c.end_streams(req);
        c.reqs.remove(&req);
        waits
    });
}

/// `cell_async!`'s `on_request`: `answer` is the handler's, as the host
/// reads it.
#[doc(hidden)]
pub fn on_request<A: AsRef<[u8]>>(req: u64, answer: impl Future<Output = A> + 'static) {
    core(|c| c.asked = 0);
    // Memory grows only with new requests, so here is where the old go.
    let (now, lasts) = (host::monotonic_ms(), request_ms());
    while let Some((old, streams)) = core(|c| c.lapsed(now, lasts)) {
        // The host has dropped it by now. One that waits on its client may
        // go on for as long as that takes, so the host is asked, once in
        // that time.
        if streams && host::knows(old) {
            core(|c| c.reqs.get_mut(&old).expect("it lapsed").started = now);
        } else {
            drop_request(old);
        }
    }
    start(req, Box::pin(async move { respond(req, answer.await.as_ref()) }));
    run();
}

/// `cell_async!`'s `on_event`. A ticket nobody waits on is left alone.
#[doc(hidden)]
pub fn on_event(ticket: u64, len: u32) {
    let next = core(|c| {
        c.asked = 0;
        let t = c.tickets.get_mut(&ticket)?;
        match t {
            Ticket::For(_) => std::mem::replace(t, Ticket::Back(host::ev_read(len))).into(),
            Ticket::Back(_) => None, // never: a ticket comes back once
            Ticket::Late(..) => c.tickets.remove(&ticket),
        }
    });
    match next {
        Some(Ticket::For(waker)) => waker.wake(),
        Some(Ticket::Late(req, cleanup)) => {
            cleanup(req, &host::ev_read(len));
            core(|c| {
                if let Some(r) = c.reqs.get_mut(&req) {
                    r.late -= 1;
                }
                c.forget_if_done(req)
            });
        }
        _ => {}
    }
    run();
}

/// `cell_async!`'s `alloc`: memory for a request, which `on_request` takes
/// back.
#[doc(hidden)]
pub fn alloc(len: u32) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len as usize);
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// What this instance holds: tasks, tickets, requests (for tests).
#[doc(hidden)]
pub fn held() -> (usize, usize, usize) {
    core(|c| (c.tasks.len(), c.tickets.len(), c.reqs.len()))
}

/// Count `len` bytes toward what this callback hands the host; false: over.
fn spend(len: usize) -> bool {
    core(|c| {
        let ok = c.asked + len <= MAX_ASKED;
        if ok {
            c.asked += len;
        }
        ok
    })
}

fn respond(req: u64, answer: &[u8]) {
    // An answer that has begun ends here: as whole only if it's `done`.
    if core(|c| c.reqs.get(&req).is_some_and(|r| r.stream.open)) {
        host::answer_cut(req);
    }
    for (ticket, waker) in core(|c| c.end_streams(req)) {
        host::cancel(req, ticket);
        waker.wake(); // work it left going finds them over
    }
    let fits = spend(answer.len());
    host::respond(req, if fits { answer } else { b"500 {\"error\":\"the answer is too large\"}" });
}

/// The request whose task is running.
fn current() -> u64 {
    match core(|c| c.req) {
        0 => panic!("combd_sdk::task works only inside a cell_async! handler"),
        req => req,
    }
}

/// One wait on the host: `ask` starts it, given the request, and returns
/// its ticket. Ready with the ticket's data. The host is asked at the first
/// poll, not before.
struct Wait<F> {
    ask: Option<F>,
    /// Ticket and request, from the first poll until it's ready.
    on: Option<(u64, u64)>,
    /// If it's dropped before its data comes: what to do with that.
    late: Option<Cleanup>,
}

impl<F: FnOnce(u64) -> u64 + Unpin> Wait<F> {
    fn new(ask: F) -> Wait<F> {
        Wait { ask: Some(ask), on: None, late: None }
    }
}

impl<F: FnOnce(u64) -> u64 + Unpin> Future for Wait<F> {
    type Output = Vec<u8>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<u8>> {
        if let Some(ask) = self.ask.take() {
            let req = current();
            match ask(req) {
                // The host doesn't know the request: it's over, and so is
                // its work (`run` drops it).
                0 => core(|c| c.over = true),
                ticket => {
                    core(|c| c.tickets.insert(ticket, Ticket::For(cx.waker().clone())));
                    self.on = Some((ticket, req));
                }
            }
            return Poll::Pending;
        }
        let Some((ticket, _)) = self.on else { return Poll::Pending };
        let back = core(|c| match c.tickets.get_mut(&ticket) {
            Some(Ticket::For(waker)) => {
                waker.clone_from(cx.waker());
                None
            }
            _ => c.tickets.remove(&ticket),
        });
        match back {
            Some(Ticket::Back(data)) => {
                self.on = None;
                Poll::Ready(data)
            }
            _ => Poll::Pending,
        }
    }
}

impl<F> Drop for Wait<F> {
    fn drop(&mut self) {
        let Some((ticket, req)) = self.on else { return };
        let was = core(|c| c.tickets.remove(&ticket));
        let Some(cleanup) = self.late else {
            // The host needn't keep a place for it. (If it's back already,
            // or its request is over, there's nothing to cancel.)
            if matches!(was, Some(Ticket::For(_))) {
                host::cancel(req, ticket);
            }
            return;
        };
        match was {
            // Here already, and never looked at.
            Some(Ticket::Back(data)) => cleanup(req, &data),
            Some(Ticket::For(_)) => core(|c| {
                if let Some(r) = c.reqs.get_mut(&req) {
                    r.late += 1;
                    c.tickets.insert(ticket, Ticket::Late(req, cleanup));
                }
            }),
            _ => {}
        }
    }
}

/// Send the host `msg` with `start`, and wait for what it says. `late`
/// cleans up if this is dropped first.
async fn ask<M: AsRef<[u8]> + Unpin>(msg: M, late: Option<Cleanup>, start: impl FnOnce(u64, &M) -> u64 + Unpin) -> Result<Vec<u8>, String> {
    let len = msg.as_ref().len();
    if len > crate::MAX_BIG {
        return Err("too large: a statement and its values are at most 10 MB".into());
    }
    if !spend(len) {
        return Err("too much at once: 16 MB of statements, messages, and answers".into());
    }
    let mut wait = Wait::new(move |req| start(req, &msg));
    wait.late = late;
    Ok(wait.await)
}

/// Wait `ms`. Other requests run meanwhile.
pub async fn sleep(ms: u64) {
    let mut left = ms;
    loop {
        let now = left.min(MAX_TIMER_MS);
        Wait::new(move |req| host::timer(req, now)).await;
        left -= now;
        if left == 0 {
            return;
        }
    }
}

/// [`Fetch::wait`](crate::fetch::Fetch::wait)'s: `msg` is within the host's
/// limit for one.
pub(crate) async fn ask_fetch(msg: Vec<u8>) -> Result<Vec<u8>, String> {
    if !spend(msg.len()) {
        return Err("too much at once: 16 MB of requests, statements, messages, and answers".into());
    }
    Ok(Wait::new(move |req| host::fetch(req, &msg)).await)
}

/// A request on a pool that isn't SQL (`redis`): pooled, or on `on`'s own
/// connection.
pub(crate) async fn ask_pool<M: AsRef<[u8]> + Unpin>(msg: M, on: Option<&mut pg::Session>) -> Result<Vec<u8>, String> {
    let handle = on.map_or(0, |s| s.handle());
    ask(msg, None, move |req, m| host::pg_query(req, handle, m.as_ref())).await
}

/// Ask another process, as [`crate::call`] does, letting other requests run
/// while it answers.
pub fn call(msg: &Value) -> impl Future<Output = Value> + 'static {
    let msg = to_json(msg);
    async move {
        if msg.len() > MAX_ASK {
            return crate::json!({ "error": "too large: a message is at most 1 MB" });
        }
        match ask(msg, None, |req, m| host::call(req, m)).await {
            Ok(answer) => serde_json::from_slice(&answer).unwrap_or(Value::Null),
            Err(e) => crate::json!({ "error": e }),
        }
    }
}

/// Which request the running task is for: a number, new for each request of
/// this instance. Tasks of two requests may share what the instance keeps,
/// and [`stream`] is always the running one's.
pub fn request() -> u64 {
    current()
}

/// Is that [`request`] still running? What's kept for one that isn't can go.
pub fn running(request: u64) -> bool {
    core(|c| c.reqs.contains_key(&request))
}

/// Tell another process, without waiting. It goes out now, whatever comes
/// of the request after (from an object: with this stretch's writes).
/// False: it's over 1 MB, too much went out at once, or the request is
/// over.
pub fn send(msg: &Value) -> bool {
    let msg = to_json(msg);
    let req = current();
    msg.len() <= MAX_ASK && spend(msg.len()) && host::send(req, &msg)
}

/// Work beside the handler, for the same request. It may go on after the
/// answer, until 60 s after the request came. Best effort: if the instance
/// crashes, it's gone. After the answer the host keeps a request only while
/// something it asked for (a timer, a statement, a call) is on its way.
pub fn spawn(work: impl Future<Output = ()> + 'static) {
    start(current(), Box::pin(work));
}

/// Both at once: what each gave.
pub async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (Box::pin(a), Box::pin(b));
    let (mut x, mut y) = (None, None);
    std::future::poll_fn(move |cx| {
        poll_into(&mut x, a.as_mut(), cx);
        poll_into(&mut y, b.as_mut(), cx);
        match (x.take(), y.take()) {
            (Some(x), Some(y)) => Poll::Ready((x, y)),
            (p, q) => {
                (x, y) = (p, q);
                Poll::Pending
            }
        }
    })
    .await
}

/// All of them at once: what each gave, in order.
// ponytail: each wake polls every one that's left, a map lookup each; give
// each its own waker if someone joins thousands.
pub async fn join_all<F: Future>(all: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut all: Vec<_> = all.into_iter().map(|f| (Some(Box::pin(f)), None)).collect();
    std::future::poll_fn(|cx| {
        for (f, out) in &mut all {
            if let Some(work) = f {
                poll_into(out, work.as_mut(), cx);
                if out.is_some() {
                    *f = None;
                }
            }
        }
        if all.iter().any(|(f, _)| f.is_some()) { Poll::Pending } else { Poll::Ready(()) }
    })
    .await;
    all.into_iter().filter_map(|(_, out)| out).collect()
}

/// Poll `f`, unless it's done, which `out` says.
fn poll_into<F: Future>(out: &mut Option<F::Output>, f: Pin<&mut F>, cx: &mut Context<'_>) {
    if out.is_none() {
        if let Poll::Ready(v) = f.poll(cx) {
            *out = Some(v);
        }
    }
}

/// A shared database, letting other requests run meanwhile.
pub mod db {
    use crate::db::{ask, read, Error, Rows};
    use crate::Value;

    /// One statement on shared database `db`, as [`crate::db::query`].
    pub async fn query(db: &str, q: &str, params: &[Value]) -> Result<Rows, Error> {
        Ok(batch(db, &[(q, params)]).await?.remove(0))
    }

    /// Several, all or none, as [`crate::db::batch`].
    pub async fn batch(db: &str, all: &[(&str, &[Value])]) -> Result<Vec<Rows>, Error> {
        read(&super::call(&ask(db, all)?).await, all.len())
    }
}

/// Postgres, as [`crate::pg`], letting other requests run while it works.
pub mod pg {
    use super::{ask, current, host};
    use crate::pg::{answer, answers, host::*, request, shape, Error, Param, Rows, Shape};
    use crate::sql::{rows, statement};
    use crate::Value;
    use std::future::Future;

    /// One statement on a pooled connection of pool `db`, as
    /// [`crate::pg::query`].
    pub fn query(db: &str, q: &str, params: &[Value]) -> impl Future<Output = Result<Vec<Vec<Value>>, String>> + 'static {
        let msg = statement(Some(db), q, params);
        async move { rows(&ask(msg, None, |req, m| host::pg_query(req, 0, m.as_bytes())).await?) }
    }

    /// The same, in Postgres's own bytes, as [`crate::pg::exec`].
    pub fn exec(db: &str, q: &str, params: &[Param]) -> impl Future<Output = Result<Rows, Error>> + 'static {
        run(0, request(RUN, db, q, params))
    }

    /// What a statement takes and gives, without running it. `types`: the
    /// ones you'll give its parameters, as far as you know them (0: whatever
    /// the statement wants there).
    pub fn describe(db: &str, q: &str, types: &[u32]) -> impl Future<Output = Result<Shape, Error>> + 'static {
        let work = run(0, asked(db, q, types));
        async move { work.await.map(shape) }
    }

    fn asked(db: &str, q: &str, types: &[u32]) -> Vec<u8> {
        request(DESCRIBE, db, q, &types.iter().map(|&oid| Param { oid, bytes: None }).collect::<Vec<_>>())
    }

    async fn run(handle: u64, msg: Vec<u8>) -> Result<Rows, Error> {
        answer(ask(msg, None, move |req, m| host::pg_query(req, handle, m)).await.map_err(Error::said)?)
    }

    /// Lease one connection of pool `db`, for a transaction, locks, or a
    /// `SET`. It's this request's, and goes back when the session is dropped
    /// or the request ends.
    pub async fn open(db: &str) -> Result<Session, String> {
        let msg = crate::to_json(&crate::json!({ "db": db }));
        let req = current();
        let answer = ask(msg, Some(close_late), |req, m| host::pg_open(req, m)).await?;
        match handle(&answer) {
            Some(handle) => Ok(Session { req, handle }),
            None => rows(&answer).and(Err("no connection".into())),
        }
    }

    fn handle(answer: &[u8]) -> Option<u64> {
        serde_json::from_slice::<Value>(answer).ok()?["handle"].as_u64()
    }

    /// `open` was dropped before its connection came: give it back.
    fn close_late(req: u64, answer: &[u8]) {
        if let Some(h) = handle(answer) {
            host::pg_close(req, h);
        }
    }

    /// A leased connection. Dropping it closes it: that rolls back what
    /// isn't committed, releases its locks, and resets it for the next.
    pub struct Session {
        req: u64,
        handle: u64,
    }

    impl Session {
        /// One statement on this connection. (`&mut`: one at a time.)
        pub async fn query(&mut self, q: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, String> {
            let handle = self.handle;
            rows(&ask(statement(None, q, params), None, move |req, m| host::pg_query(req, handle, m.as_bytes())).await?)
        }

        /// The same, in Postgres's own bytes, as [`crate::pg::exec`].
        pub async fn exec(&mut self, q: &str, params: &[Param]) -> Result<Rows, Error> {
            run(self.handle, request(RUN, "", q, params)).await
        }

        /// The same, a page of about 1 MB at a time, for a result of any
        /// size: while `more` is true, [`next`](Session::next) has the rest.
        /// A read has a cursor, so the time between two pages isn't the
        /// statement's (the session still ends at `lease_ms`). Any other
        /// comes up to 16 MB at a time. Another statement ends it.
        pub async fn pages(&mut self, q: &str, params: &[Param]) -> Result<Rows, Error> {
            run(self.handle, request(PAGES, "", q, params)).await
        }

        /// The next page.
        pub async fn next(&mut self) -> Result<Rows, Error> {
            run(self.handle, request(NEXT, "", "", &[])).await
        }

        /// Many statements, `;` between them, with no parameters: a
        /// migration, say. An answer for each, its values as text. They're
        /// one transaction, unless it has a `BEGIN` or `COMMIT` of its own.
        pub async fn script(&mut self, q: &str) -> Result<Vec<Rows>, Error> {
            answers(run(self.handle, request(SCRIPT, "", q, &[])).await?)
        }

        /// As [`describe`], on this connection.
        pub async fn describe(&mut self, q: &str, types: &[u32]) -> Result<Shape, Error> {
            run(self.handle, asked("", q, types)).await.map(shape)
        }

        pub(crate) fn handle(&self) -> u64 {
            self.handle
        }

        /// Done with it, as dropping it is.
        pub fn close(self) {}
    }

    impl Drop for Session {
        fn drop(&mut self) {
            host::pg_close(self.req, self.handle);
        }
    }
}

/// Bodies as streams, as [`crate::stream`], letting other requests run while
/// this one's client is slow. For an `http` process with `stream_mb`.
///
/// ```ignore
/// use combd_sdk::{cell_async, task::stream, Request, Response};
///
/// /// Sends back what it's sent.
/// async fn handle(_req: Request<'_>) -> Response {
///     let mut answer = stream::start(Response::text(200, "")).await;
///     while let Ok(Some(bytes)) = stream::read().await {
///         if answer.write(&bytes).await.is_err() {
///             break;
///         }
///     }
///     answer.done()
/// }
///
/// cell_async!(handle);
/// ```
///
/// A request may go on for as long as its client keeps up. One whose handler
/// neither reads, writes, nor answers for 30 s (`timeout_ms`, if that's
/// longer) is given up on.
pub mod stream {
    use super::{core, current, host, sleep, spend, Ticket, Wait};
    pub use crate::stream::Gone;
    use crate::Response;
    use std::task::{Context, Poll, Waker};

    /// The most one `read` gives, and the most the host is handed at once.
    const READ: u32 = 64 << 10;
    const WRITE: usize = 256 << 10;
    /// How it went: a ticket's first byte (0: done).
    const END: u8 = 1;
    const GONE: u8 = 2;
    const WHOLE: u8 = 3;

    /// Does this request have streams? If not (a process without `stream_mb`,
    /// or a `call`), its body is in the [`Request`](crate::Request), and its
    /// answer is what the handler returns. For code that takes either.
    pub async fn any() -> bool {
        // (A read of nothing takes nothing.)
        Wait::new(|req| host::body_read(req, 0)).await.first() != Some(&WHOLE)
    }

    /// The next bytes of the request's body, up to 64 KB. `None`: that was
    /// all of it. Read from one place at a time. A read that's dropped before
    /// it's done loses nothing: the next one gets its bytes.
    pub async fn read() -> Result<Option<Vec<u8>>, Gone> {
        let mut b = std::future::poll_fn(|cx| {
            let req = current();
            let asked = core(|c| c.reqs.get(&req).is_some_and(|r| r.stream.read.is_some()));
            if !asked && !ask(req, host::body_read(req, READ), cx.waker(), |s| &mut s.read) {
                return Poll::Pending;
            }
            back(req, cx, |s| &mut s.read)
        })
        .await;
        match b.first() {
            Some(0) => Ok(Some(b.split_off(1))),
            Some(&END) => Ok(None),
            _ => Err(Gone),
        }
    }

    /// All of the body, if it's at most `max` bytes. `None`: it's longer.
    pub async fn read_all(max: usize) -> Result<Option<Vec<u8>>, Gone> {
        let mut all = vec![];
        while let Some(b) = read().await? {
            if all.len() + b.len() > max {
                return Ok(None);
            }
            all.extend_from_slice(&b);
        }
        Ok(Some(all))
    }

    /// Send `head`'s status and headers now (and its body, if it has one);
    /// the rest is written as it's ready.
    pub async fn start(head: Response) -> Answer {
        let (body, head) = (head.body.clone(), Response { body: vec![], ..head });
        let req = current();
        host::answer_start(req, &head.into_answer());
        core(|c| {
            if let Some(r) = c.reqs.get_mut(&req) {
                (r.stream.used, r.stream.open) = (true, true);
            }
        });
        let mut a = Answer { req, gone: false, hole: false };
        let _ = a.write(&body).await;
        a
    }

    /// An answer that has begun. If the handler returns something else than
    /// its `done()`, the connection breaks off, so the client knows the
    /// answer isn't whole.
    #[must_use = "return `done()` from the handler"]
    pub struct Answer {
        req: u64,
        gone: bool,
        /// A write was dropped with some of it not handed over.
        hole: bool,
    }

    impl Answer {
        /// More of the body. It waits while the client is behind. If it's
        /// dropped before it's done, some of its bytes may never go: the
        /// answer isn't whole then, and the client is told so at its end.
        /// A write of nothing waits until all before it has gone.
        pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Gone> {
            if bytes.is_empty() {
                return self.written().await;
            }
            let hole = std::mem::replace(&mut self.hole, true);
            self.written().await?;
            let mut left = bytes.len();
            for piece in bytes.chunks(WRITE) {
                while !spend(piece.len()) {
                    sleep(0).await; // the next callback may hand over more
                }
                if !ask(self.req, host::answer_write(self.req, piece), Waker::noop(), |s| &mut s.write) {
                    self.gone = true;
                }
                left -= piece.len();
                self.hole = hole || left > 0;
                self.written().await?;
            }
            Ok(())
        }

        /// The last piece has gone out, if one was on its way.
        async fn written(&mut self) -> Result<(), Gone> {
            let req = self.req;
            if core(|c| c.reqs.get(&req).is_some_and(|r| r.stream.write.is_some())) {
                let b = std::future::poll_fn(|cx| back(req, cx, |s| &mut s.write)).await;
                self.gone |= b.first() != Some(&0);
            }
            if self.gone { Err(Gone) } else { Ok(()) }
        }

        /// That's all of it: return this from the handler.
        pub fn done(self) -> Response {
            core(|c| {
                if let Some(r) = c.reqs.get_mut(&self.req) {
                    r.stream.open = self.hole;
                }
            });
            Response { status: 200, headers: vec![], body: vec![] }
        }
    }

    type Slot = fn(&mut super::Streams) -> &mut Option<u64>;

    /// `ticket` is what `slot` waits on. False: the host doesn't know the
    /// request, so it's over, and so is its work.
    fn ask(req: u64, ticket: u64, waker: &Waker, slot: Slot) -> bool {
        core(|c| match c.reqs.get_mut(&req) {
            Some(r) if ticket != 0 => {
                r.stream.used = true;
                *slot(&mut r.stream) = Some(ticket);
                c.tickets.insert(ticket, Ticket::For(waker.clone()));
                true
            }
            _ => {
                c.over = true;
                false
            }
        })
    }

    /// What `slot`'s ticket came back with. (Nothing, if the request's
    /// streams have ended: its client is as good as gone.)
    fn back(req: u64, cx: &Context<'_>, slot: Slot) -> Poll<Vec<u8>> {
        let now = host::monotonic_ms();
        core(|c| {
            let Some(r) = c.reqs.get_mut(&req) else { return Poll::Ready(vec![GONE]) };
            let Some(ticket) = *slot(&mut r.stream) else { return Poll::Ready(vec![GONE]) };
            if let Some(Ticket::For(waker)) = c.tickets.get_mut(&ticket) {
                waker.clone_from(cx.waker());
                return Poll::Pending;
            }
            *slot(&mut r.stream) = None;
            r.started = now;
            match c.tickets.remove(&ticket) {
                Some(Ticket::Back(data)) => Poll::Ready(data),
                _ => Poll::Ready(vec![GONE]),
            }
        })
    }
}

/// A [`Fetch`](crate::fetch::Fetch) that streams, as [`crate::fetch::Open`],
/// letting other requests run while its server is slow
/// ([`Fetch::open_async`](crate::fetch::Fetch::open_async)).
pub mod fetch {
    use super::{core, current, host, sleep, spend, Ticket};
    use crate::fetch::{refused, unpack, unpiped, Answer, Error, Kind};
    use crate::MAX_BIG as MAX_ASK;
    use crate::stream::Gone;
    use crate::Response;
    use std::cell::Cell;
    use std::task::{Context, Poll, Waker};

    /// The most one `read` gives, and the most the host is handed at once.
    const READ: u32 = 64 << 10;
    const WRITE: usize = 256 << 10;

    /// A fetch at work. Dropped, it stops, and its connection closes. A
    /// client that hangs up stops its request's, too. One task may write
    /// while another reads.
    #[must_use = "dropped, it stops"]
    pub struct Open {
        req: u64,
        /// 0: it was refused, and there's none.
        h: u64,
        /// What a read and a write wait for: here, not in their futures, so
        /// one that's dropped halfway loses nothing.
        read: Cell<Option<u64>>,
        write: Cell<Option<u64>>,
        /// A write was dropped with some of it not handed over.
        hole: Cell<bool>,
        over: Cell<bool>,
    }

    pub(crate) async fn open(msg: Vec<u8>) -> Open {
        let req = current();
        let fits = msg.len() <= MAX_ASK;
        while fits && !spend(msg.len()) {
            sleep(0).await; // the next callback may hand over more
        }
        let h = if fits { host::fetch_open(req, &msg) } else { 0 };
        core(|c| {
            if let Some(r) = c.reqs.get_mut(&req) {
                r.stream.used = true;
            }
        });
        Open { req, h, read: Cell::new(None), write: Cell::new(None), hole: Cell::new(false), over: Cell::new(false) }
    }

    impl Open {
        /// The host won't have it, and none of it went out: its request has
        /// too many open, or is an object's. ([`answer`](Open::answer) says
        /// so too.) [`Fetch::wait`](crate::fetch::Fetch::wait) may still do.
        pub fn refused(&self) -> bool {
            self.h == 0
        }

        /// More of the request's body. It waits while the server is behind.
        /// `Gone`: the server takes no more of it, and `answer` says how it
        /// went. If this is dropped before it's done, some of its bytes may
        /// never go: the request then fails, as it can't be whole.
        pub async fn write(&self, bytes: &[u8]) -> Result<(), Gone> {
            let hole = self.hole.replace(true);
            self.written().await?;
            let mut left = bytes.len();
            for piece in bytes.chunks(WRITE) {
                while !spend(piece.len()) {
                    sleep(0).await;
                }
                self.ask(&self.write, host::fetch_write(self.req, self.h, piece), Waker::noop());
                left -= piece.len();
                self.hole.set(hole || left > 0);
                self.written().await?;
            }
            self.hole.set(hole);
            Ok(())
        }

        /// The last piece has gone, if one was on its way.
        async fn written(&self) -> Result<(), Gone> {
            if self.write.get().is_some() {
                let b = std::future::poll_fn(|cx| self.back(&self.write, cx)).await;
                self.over.set(self.over.get() || b.first() != Some(&0));
            }
            if self.over.get() || self.h == 0 { Err(Gone) } else { Ok(()) }
        }

        /// That was all of the request's body. The answer's status and
        /// headers, once they're here; `read` gives its body
        /// ([`Answer::body`] is empty).
        pub async fn answer(&self) -> Result<Answer, Error> {
            if self.h == 0 {
                return Err(refused());
            }
            // (One that's over takes no more, hole or not: it says how it went.)
            if self.hole.get() && !self.over.get() {
                host::fetch_close(self.req, self.h);
                return Err(Error { kind: Kind::Failed, message: "a write of its body was dropped halfway, so it can't be whole".into(), sent: true });
            }
            let _ = self.written().await;
            host::fetch_end(self.req, self.h);
            let (req, h) = (self.req, self.h);
            waiting(req, 1);
            // (A wait that's dropped is counted until its request is over,
            // which only has the host asked about it now and then.)
            let out = super::Wait::new(move |_| host::fetch_answer(req, h)).await;
            waiting(req, -1);
            unpack(out)
        }

        /// The next bytes of the answer's body, up to 64 KB. `None`: that was
        /// all of it. `Gone`: it was cut off, and what came isn't all. A read
        /// that's dropped before it's done loses nothing: the next one gets
        /// its bytes.
        pub async fn read(&self) -> Result<Option<Vec<u8>>, Gone> {
            if self.h == 0 {
                return Err(Gone);
            }
            let mut b = std::future::poll_fn(|cx| {
                if self.read.get().is_none() && !self.ask(&self.read, host::fetch_read(self.req, self.h, READ), cx.waker()) {
                    return Poll::Pending;
                }
                self.back(&self.read, cx)
            })
            .await;
            match b.first() {
                Some(0) => Ok(Some(b.split_off(1))),
                Some(1) => Ok(None),
                _ => Err(Gone),
            }
        }

        /// The rest of the client's body goes to the server as it comes, in
        /// place of [`write`](Open::write), and so does its end: the cell
        /// holds none of it. `answer` is next. (For a process with
        /// `stream_mb`.) `Gone`: the client is, or the server takes no more.
        pub async fn pipe_body(&self) -> Result<(), Gone> {
            // A read that was dropped has the next bytes: they go first.
            if core(|c| c.reqs.get(&self.req).is_some_and(|r| r.stream.read.is_some())) {
                if let Some(b) = super::stream::read().await? {
                    self.write(&b).await?;
                }
            }
            self.written().await?;
            // (One with a hole is refused by `answer`.)
            if !self.hole.get() {
                host::pipe_body(self.req, self.h);
            }
            Ok(())
        }

        /// Answer the client with `head`'s status and headers, and the rest
        /// of this answer's body as it comes. Return it from the handler: it
        /// goes on when that's done, which holds none of it. If it breaks off
        /// here, it does there. (For a process with `stream_mb`.)
        pub async fn pipe_answer(self, head: Response) -> Response {
            let mut a = super::stream::start(head).await;
            // As above.
            let first = if self.read.get().is_some() { self.read().await } else { Ok(None) };
            let went = match first {
                Ok(b) => a.write(&b.unwrap_or_default()).await,
                Err(Gone) => Err(Gone),
            };
            // (An answer that isn't `done` breaks off.)
            if went.is_ok() {
                // It's written, and nothing waits: a pipe wants that.
                let _ = a.write(&[]).await;
                host::pipe_answer(self.req, self.h);
                let _ = a.done();
            }
            unpiped()
        }

        /// `slot` waits for `ticket`. False: the host doesn't know the
        /// request, so it's over, and so is its work.
        fn ask(&self, slot: &Cell<Option<u64>>, ticket: u64, waker: &Waker) -> bool {
            if ticket == 0 {
                core(|c| c.over = true);
                self.over.set(true);
                return false;
            }
            slot.set(Some(ticket));
            waiting(self.req, 1);
            core(|c| c.tickets.insert(ticket, Ticket::For(waker.clone())));
            true
        }

        fn back(&self, slot: &Cell<Option<u64>>, cx: &Context<'_>) -> Poll<Vec<u8>> {
            let Some(ticket) = slot.get() else { return Poll::Ready(vec![]) };
            let got = core(|c| {
                if let Some(Ticket::For(waker)) = c.tickets.get_mut(&ticket) {
                    waker.clone_from(cx.waker());
                    return None;
                }
                Some(c.tickets.remove(&ticket))
            });
            let Some(got) = got else { return Poll::Pending };
            slot.set(None);
            waiting(self.req, -1);
            Poll::Ready(if let Some(Ticket::Back(data)) = got { data } else { vec![] })
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            for ticket in [self.read.take(), self.write.take()].into_iter().flatten() {
                let was = core(|c| c.tickets.remove(&ticket));
                waiting(self.req, -1);
                drop(was); // (a waker may be anyone's: not in there)
            }
            if self.h != 0 {
                host::fetch_close(self.req, self.h);
            }
        }
    }

    /// `req` waits on one server more, or one less, and its time starts over
    /// as a stream's does.
    fn waiting(req: u64, more: isize) {
        let now = host::monotonic_ms();
        core(|c| {
            if let Some(r) = c.reqs.get_mut(&req) {
                r.started = now;
                r.stream.fetches = r.stream.fetches.saturating_add_signed(more);
            }
        });
    }
}

/// Generates the exports the host calls for an event cell (`alloc`,
/// `on_request`, `on_event`) around your function, `async fn(Request<'_>)
/// -> Response`. With a second function, `fn(Request) -> Response` as
/// [`cell!`](crate::cell) takes, the module serves durable objects and
/// WebSocket sessions with that one: `cell_async!(worker, object)`. For
/// objects that take many requests at once (`max_concurrent`), it's async
/// too: `cell_async!(worker, async object)`, or one function for both,
/// which tells them by `Request::kind` (an object's is `do`).
#[macro_export]
macro_rules! cell_async {
    ($worker:ident) => {
        mod __combd_alloc {
            #[no_mangle]
            pub extern "C" fn combd_bytes() {}

            /// And: requests with their headers.
            #[no_mangle]
            pub extern "C" fn combd_headers() {}

            #[no_mangle]
            pub extern "C" fn alloc(len: u32) -> *mut u8 {
                $crate::task::alloc(len)
            }
        }
        $crate::__cell_async_events!(req => super::$worker(req).await);
    };
    ($worker:ident, async $object:ident) => {
        async fn __combd_either(req: $crate::Request<'_>) -> $crate::Response {
            if req.kind == "do" { $object(req).await } else { $worker(req).await }
        }
        $crate::cell_async!(__combd_either);
    };
    ($worker:ident, $object:ident) => {
        $crate::cell!($object);
        $crate::__cell_async_events!(req => if req.kind == "do" { super::$object(req) } else { super::$worker(req).await });
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __cell_async_events {
    ($req:ident => $answer:expr) => {
        mod __combd_cell_async {
            #[no_mangle]
            pub extern "C" fn on_request(req: u64, ptr: *mut u8, len: u32) {
                $crate::report_panics();
                let line = unsafe { ::std::vec::Vec::from_raw_parts(ptr, len as usize, len as usize) };
                $crate::task::on_request(req, async move {
                    let $req = $crate::Request::parse(&line);
                    let answer: $crate::Response = $answer;
                    answer.into_answer()
                });
            }

            #[no_mangle]
            pub extern "C" fn on_event(ticket: u64, len: u32) {
                $crate::task::on_event(ticket, len);
            }
        }
    };
}

/// The host's side of it. Each async call returns a ticket, 0 if the host
/// doesn't know the request.
#[cfg(target_arch = "wasm32")]
mod host {
    #[link(wasm_import_module = "combd")]
    extern "C" {
        #[link_name = "respond"]
        fn respond_(req: u64, ptr: *const u8, len: u32) -> u32;
        fn timer_async(req: u64, ms: u64) -> u64;
        fn call_async(req: u64, ptr: *const u8, len: u32) -> u64;
        fn fetch_async(req: u64, ptr: *const u8, len: u32) -> u64;
        fn cancel_async(req: u64, ticket: u64) -> u32;
        fn send_async(req: u64, ptr: *const u8, len: u32) -> u32;
        fn pg_open_async(req: u64, ptr: *const u8, len: u32) -> u64;
        fn pg_query_async(req: u64, handle: u64, ptr: *const u8, len: u32) -> u64;
        fn pg_close_async(req: u64, handle: u64) -> u32;
        fn body_read_async(req: u64, cap: u32) -> u64;
        fn answer_start_async(req: u64, ptr: *const u8, len: u32) -> u32;
        fn answer_write_async(req: u64, ptr: *const u8, len: u32) -> u64;
        fn answer_cut_async(req: u64) -> u32;
        fn fetch_open_async(req: u64, ptr: *const u8, len: u32) -> u64;
        fn fetch_write_async(req: u64, h: u64, ptr: *const u8, len: u32) -> u64;
        fn fetch_end_async(req: u64, h: u64) -> u32;
        fn fetch_answer_async(req: u64, h: u64) -> u64;
        fn fetch_read_async(req: u64, h: u64, cap: u32) -> u64;
        fn fetch_close_async(req: u64, h: u64) -> u32;
        fn pipe_body_async(req: u64, h: u64) -> u32;
        fn pipe_answer_async(req: u64, h: u64) -> u32;
        #[link_name = "ev_read"]
        fn ev_read_(ptr: *mut u8, cap: u32) -> u32;
    }
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    extern "C" {
        fn clock_time_get(clock: u32, precision: u64, ns: *mut u64) -> u32;
    }

    pub fn timeout() -> Option<String> {
        crate::env("COMBD_TIMEOUT_MS")
    }
    pub fn respond(req: u64, answer: &[u8]) {
        unsafe { respond_(req, answer.as_ptr(), answer.len() as u32) };
    }
    pub fn timer(req: u64, ms: u64) -> u64 {
        unsafe { timer_async(req, ms) }
    }
    pub fn call(req: u64, msg: &str) -> u64 {
        unsafe { call_async(req, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn fetch(req: u64, msg: &[u8]) -> u64 {
        unsafe { fetch_async(req, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn cancel(req: u64, ticket: u64) {
        unsafe { cancel_async(req, ticket) };
    }
    /// Whether the host still has request `req`. (No ticket is 0.)
    pub fn knows(req: u64) -> bool {
        unsafe { cancel_async(req, 0) == 1 }
    }
    pub fn send(req: u64, msg: &str) -> bool {
        unsafe { send_async(req, msg.as_ptr(), msg.len() as u32) == 1 }
    }
    pub fn pg_open(req: u64, msg: &str) -> u64 {
        unsafe { pg_open_async(req, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn pg_query(req: u64, handle: u64, msg: &[u8]) -> u64 {
        unsafe { pg_query_async(req, handle, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn pg_close(req: u64, handle: u64) {
        unsafe { pg_close_async(req, handle) };
    }
    pub fn body_read(req: u64, cap: u32) -> u64 {
        unsafe { body_read_async(req, cap) }
    }
    pub fn answer_start(req: u64, head: &[u8]) {
        unsafe { answer_start_async(req, head.as_ptr(), head.len() as u32) };
    }
    pub fn answer_write(req: u64, b: &[u8]) -> u64 {
        unsafe { answer_write_async(req, b.as_ptr(), b.len() as u32) }
    }
    pub fn answer_cut(req: u64) {
        unsafe { answer_cut_async(req) };
    }
    pub fn fetch_open(req: u64, msg: &[u8]) -> u64 {
        unsafe { fetch_open_async(req, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn fetch_write(req: u64, h: u64, b: &[u8]) -> u64 {
        unsafe { fetch_write_async(req, h, b.as_ptr(), b.len() as u32) }
    }
    pub fn fetch_end(req: u64, h: u64) {
        unsafe { fetch_end_async(req, h) };
    }
    pub fn fetch_answer(req: u64, h: u64) -> u64 {
        unsafe { fetch_answer_async(req, h) }
    }
    pub fn fetch_read(req: u64, h: u64, cap: u32) -> u64 {
        unsafe { fetch_read_async(req, h, cap) }
    }
    pub fn fetch_close(req: u64, h: u64) {
        unsafe { fetch_close_async(req, h) };
    }
    pub fn pipe_body(req: u64, h: u64) {
        unsafe { pipe_body_async(req, h) };
    }
    pub fn pipe_answer(req: u64, h: u64) {
        unsafe { pipe_answer_async(req, h) };
    }
    /// The data that came with this event, `len` bytes.
    pub fn ev_read(len: u32) -> Vec<u8> {
        let mut out = vec![0u8; len as usize];
        let got = unsafe { ev_read_(out.as_mut_ptr(), len) } as usize;
        out.truncate(got);
        out
    }
    /// A clock that only goes forward (the wall clock may be set).
    pub fn monotonic_ms() -> u64 {
        let mut ns = 0u64;
        unsafe { clock_time_get(1, 0, &mut ns) };
        ns / 1_000_000
    }
}

#[cfg(all(not(target_arch = "wasm32"), not(test)))]
mod host {
    fn none() -> ! {
        unreachable!("combd-sdk calls the host: build for wasm32-wasip1")
    }
    pub fn timeout() -> Option<String> {
        none()
    }
    pub fn respond(_: u64, _: &[u8]) {
        none()
    }
    pub fn timer(_: u64, _: u64) -> u64 {
        none()
    }
    pub fn call(_: u64, _: &str) -> u64 {
        none()
    }
    pub fn fetch(_: u64, _: &[u8]) -> u64 {
        none()
    }
    pub fn cancel(_: u64, _: u64) {
        none()
    }
    pub fn knows(_: u64) -> bool {
        none()
    }
    pub fn send(_: u64, _: &str) -> bool {
        none()
    }
    pub fn pg_open(_: u64, _: &str) -> u64 {
        none()
    }
    pub fn pg_query(_: u64, _: u64, _: &[u8]) -> u64 {
        none()
    }
    pub fn pg_close(_: u64, _: u64) {
        none()
    }
    pub fn body_read(_: u64, _: u32) -> u64 {
        none()
    }
    pub fn answer_start(_: u64, _: &[u8]) {
        none()
    }
    pub fn answer_write(_: u64, _: &[u8]) -> u64 {
        none()
    }
    pub fn answer_cut(_: u64) {
        none()
    }
    pub fn fetch_open(_: u64, _: &[u8]) -> u64 {
        none()
    }
    pub fn fetch_write(_: u64, _: u64, _: &[u8]) -> u64 {
        none()
    }
    pub fn fetch_end(_: u64, _: u64) {
        none()
    }
    pub fn fetch_answer(_: u64, _: u64) -> u64 {
        none()
    }
    pub fn fetch_read(_: u64, _: u64, _: u32) -> u64 {
        none()
    }
    pub fn fetch_close(_: u64, _: u64) {
        none()
    }
    pub fn pipe_body(_: u64, _: u64) {
        none()
    }
    pub fn pipe_answer(_: u64, _: u64) {
        none()
    }
    pub fn ev_read(_: u32) -> Vec<u8> {
        none()
    }
    pub fn monotonic_ms() -> u64 {
        none()
    }
}

/// A host for the tests: it writes down what it's asked, and the test says
/// when a ticket is done.
#[cfg(test)]
mod host {
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct Fake {
        pub said: Vec<String>,
        pub tickets: u64,
        /// Requests it no longer knows.
        pub gone: Vec<u64>,
        pub now: u64,
        /// `COMBD_TIMEOUT_MS`.
        pub timeout: Option<String>,
        pub data: Vec<u8>,
    }

    thread_local!(pub static FAKE: RefCell<Fake> = RefCell::default());

    pub fn timeout() -> Option<String> {
        FAKE.with(|f| f.borrow().timeout.clone())
    }

    fn note(req: u64, what: String) -> bool {
        FAKE.with(|f| {
            let mut f = f.borrow_mut();
            let known = !f.gone.contains(&req);
            if known {
                f.said.push(format!("{req} {what}"));
            }
            known
        })
    }
    fn ticket(req: u64, what: String) -> u64 {
        if !note(req, what) {
            return 0;
        }
        FAKE.with(|f| {
            f.borrow_mut().tickets += 1;
            f.borrow().tickets
        })
    }
    pub fn respond(req: u64, answer: &[u8]) {
        note(req, format!("respond {}", String::from_utf8_lossy(answer)));
    }
    pub fn timer(req: u64, ms: u64) -> u64 {
        ticket(req, format!("timer {ms}"))
    }
    pub fn call(req: u64, msg: &str) -> u64 {
        ticket(req, format!("call {msg}"))
    }
    pub fn fetch(req: u64, msg: &[u8]) -> u64 {
        ticket(req, format!("fetch {}", String::from_utf8_lossy(msg)))
    }
    pub fn cancel(req: u64, ticket: u64) {
        note(req, format!("cancel {ticket}"));
    }
    pub fn knows(req: u64) -> bool {
        FAKE.with(|f| !f.borrow().gone.contains(&req))
    }
    pub fn send(req: u64, msg: &str) -> bool {
        note(req, format!("send {msg}"))
    }
    pub fn pg_open(req: u64, msg: &str) -> u64 {
        ticket(req, format!("open {msg}"))
    }
    pub fn pg_query(req: u64, handle: u64, msg: &[u8]) -> u64 {
        ticket(req, format!("query {handle} {}", String::from_utf8_lossy(msg)))
    }
    pub fn pg_close(req: u64, handle: u64) {
        note(req, format!("close {handle}"));
    }
    pub fn body_read(req: u64, _: u32) -> u64 {
        ticket(req, "read".into())
    }
    pub fn answer_start(req: u64, head: &[u8]) {
        note(req, format!("start {}", String::from_utf8_lossy(head)));
    }
    pub fn answer_write(req: u64, b: &[u8]) -> u64 {
        ticket(req, if b.len() < 100 { format!("write {}", String::from_utf8_lossy(b)) } else { format!("write of {}", b.len()) })
    }
    pub fn answer_cut(req: u64) {
        note(req, "cut".into());
    }
    pub fn fetch_open(req: u64, msg: &[u8]) -> u64 {
        if note(req, format!("open {}", String::from_utf8_lossy(msg))) { 7 } else { 0 }
    }
    pub fn fetch_write(req: u64, h: u64, b: &[u8]) -> u64 {
        ticket(req, format!("put {h} {}", String::from_utf8_lossy(b)))
    }
    pub fn fetch_end(req: u64, h: u64) {
        note(req, format!("end {h}"));
    }
    pub fn fetch_answer(req: u64, h: u64) -> u64 {
        ticket(req, format!("answer {h}"))
    }
    pub fn fetch_read(req: u64, h: u64, _: u32) -> u64 {
        ticket(req, format!("get {h}"))
    }
    pub fn fetch_close(req: u64, h: u64) {
        note(req, format!("close {h}"));
    }
    pub fn pipe_body(req: u64, h: u64) {
        note(req, format!("body to {h}"));
    }
    pub fn pipe_answer(req: u64, h: u64) {
        note(req, format!("answer from {h}"));
    }
    pub fn ev_read(_: u32) -> Vec<u8> {
        FAKE.with(|f| f.borrow().data.clone())
    }
    pub fn monotonic_ms() -> u64 {
        FAKE.with(|f| f.borrow().now)
    }
}

#[cfg(test)]
mod tests {
    use super::host::FAKE;
    use super::*;
    use crate::{json, Response};
    use std::cell::Cell;
    use std::rc::Rc;

    /// What the host heard since the last time.
    fn said() -> Vec<String> {
        FAKE.with(|f| std::mem::take(&mut f.borrow_mut().said))
    }

    /// Ticket `t` is done, with `data`.
    fn done(t: u64, data: &str) {
        FAKE.with(|f| f.borrow_mut().data = data.into());
        on_event(t, data.len() as u32);
    }

    /// Poll `f` once, then drop it.
    async fn poll_once<F: Future>(f: F) {
        let mut f = Box::pin(f);
        std::future::poll_fn(|cx| {
            let _ = f.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await
    }

    /// (Each test is a thread, so an instance of its own.)
    #[test]
    fn a_request_lasts_as_long_as_its_process_says() {
        FAKE.with(|f| f.borrow_mut().timeout = Some("120000".into()));
        on_request(1, async {
            sleep(1).await;
            "200"
        });
        let at = |now| {
            FAKE.with(|f| f.borrow_mut().now = now);
            on_request(now, async { "200" });
            held()
        };
        assert_eq!(at(150_000), (1, 1, 1));
        assert_eq!(at(150_001).2, 0);
    }

    #[test]
    fn requests_take_turns_and_leave_nothing() {
        for req in 1..=3u64 {
            on_request(req, async move {
                sleep(req * 10).await;
                format!("200 {req}")
            });
        }
        assert_eq!(said(), ["1 timer 10", "2 timer 20", "3 timer 30"]);
        assert_eq!(held(), (3, 3, 3));
        // Answered in the order their waits end, not the order they came.
        done(3, "");
        done(1, "");
        done(2, "");
        assert_eq!(said(), ["3 respond 200 3", "1 respond 200 1", "2 respond 200 2"]);
        assert_eq!(held(), (0, 0, 0));
    }

    #[test]
    fn joined_waits_all_start_at_once() {
        on_request(1, async {
            let (a, b) = join(call(&json!({ "to": "a" })), pg::query("main", "SELECT 1", &[])).await;
            let all = join_all((1..=3).map(|ms| async move {
                sleep(ms).await;
                ms
            }))
            .await;
            format!("200 {a} {b:?} {all:?}")
        });
        assert_eq!(said(), ["1 call {\"to\":\"a\"}", "1 query 0 {\"db\":\"main\",\"q\":\"SELECT 1\",\"p\":[]}"]);
        done(2, "{\"rows\":[[1]]}");
        assert_eq!(said(), [""; 0]);
        done(1, "{\"status\":200}");
        assert_eq!(said(), ["1 timer 1", "1 timer 2", "1 timer 3"]);
        for t in [5, 3, 4] {
            done(t, "");
        }
        assert_eq!(said(), ["1 respond 200 {\"status\":200} Ok([[Number(1)]]) [1, 2, 3]"]);
        assert_eq!(held(), (0, 0, 0));
    }

    #[test]
    fn work_goes_on_after_the_answer() {
        on_request(1, async {
            spawn(async {
                sleep(5).await;
                send(&json!("later"));
            });
            "200 now"
        });
        assert_eq!(said(), ["1 respond 200 now", "1 timer 5"]);
        done(1, "");
        assert_eq!(said(), ["1 send \"later\""]);
        assert_eq!(held(), (0, 0, 0));
    }

    #[test]
    fn a_long_sleep_is_several_timers() {
        on_request(1, async {
            sleep(45_000).await;
            "200 "
        });
        done(1, "");
        done(2, "");
        assert_eq!(said(), ["1 timer 30000", "1 timer 15000", "1 respond 200 "]);
    }

    #[test]
    fn a_dropped_wait_and_an_unknown_ticket_are_ignored() {
        on_request(1, async {
            poll_once(sleep(100)).await;
            "200 "
        });
        assert_eq!(said(), ["1 timer 100", "1 cancel 1", "1 respond 200 "]);
        assert_eq!(held(), (0, 0, 0));
        done(1, "");
        done(99, "x");
        assert_eq!(said(), [""; 0]);
    }

    #[test]
    fn a_session_closes_however_it_ends() {
        // Dropped, after its statements.
        on_request(1, async {
            let mut s = pg::open("main").await.unwrap();
            let r = s.query("BEGIN", &[]).await;
            format!("200 {r:?}")
        });
        done(1, "{\"handle\":7}");
        done(2, "{\"error\":\"no\",\"code\":\"25000\"}");
        assert_eq!(said(), ["1 open {\"db\":\"main\"}", "1 query 7 {\"q\":\"BEGIN\",\"p\":[]}", "1 close 7", "1 respond 200 Err(\"25000 no\")"]);
        // Its `open` dropped before the connection came: closed when it does.
        on_request(2, async {
            poll_once(pg::open("main")).await;
            "200 "
        });
        said();
        assert_eq!(held(), (0, 1, 1));
        done(3, "{\"handle\":8}");
        assert_eq!(said(), ["2 close 8"]);
        assert_eq!(held(), (0, 0, 0));
        // Refused.
        on_request(3, async { pg::open("main").await.err().unwrap() });
        done(4, "{\"error\":\"timeout\"}");
        assert_eq!(said()[1..], ["3 respond timeout"]);
    }

    /// The data came, but the task never looked: two waits end in one go,
    /// and the first ends the request.
    #[test]
    fn a_connection_that_came_unseen_is_closed() {
        on_request(1, async {
            let mut open = Box::pin(pg::open("main"));
            let mut nap = Box::pin(sleep(1));
            std::future::poll_fn(|cx| {
                if nap.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                if FAKE.with(|f| f.borrow().tickets) < 2 {
                    let _ = open.as_mut().poll(cx);
                }
                Poll::Pending
            })
            .await;
            "200 "
        });
        done(2, "{\"handle\":9}");
        said();
        done(1, "");
        assert_eq!(said(), ["1 close 9", "1 respond 200 "]);
        assert_eq!(held(), (0, 0, 0));
    }

    #[test]
    fn a_request_the_host_dropped_is_forgotten() {
        struct Gone(Rc<Cell<u32>>);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let gone = Rc::new(Cell::new(0));
        // One it no longer knows when it asks again.
        let g = Gone(gone.clone());
        on_request(1, async move {
            let _g = g;
            sleep(1).await;
            sleep(2).await;
            "200 "
        });
        FAKE.with(|f| f.borrow_mut().gone.push(1));
        done(1, "");
        assert_eq!((gone.get(), held()), (1, (0, 0, 0)));
        // One whose ticket never comes: gone with the next request, 60 s on.
        let g = Gone(gone.clone());
        on_request(2, async move {
            let _g = g;
            poll_once(pg::open("main")).await;
            sleep(1).await;
            "200 "
        });
        FAKE.with(|f| f.borrow_mut().now = 60_000);
        on_request(3, async { "200 " });
        assert_eq!((gone.get(), held()), (1, (1, 2, 1)));
        FAKE.with(|f| f.borrow_mut().now = 60_001);
        on_request(4, async { "200 " });
        assert_eq!((gone.get(), held()), (2, (0, 0, 0)));
    }

    /// What a drop spawns goes too, as when sqlx gives a connection back.
    #[test]
    fn a_dropped_requests_drops_leave_nothing() {
        struct Again(Rc<Cell<u32>>, u32);
        impl Drop for Again {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
                if self.1 > 0 {
                    let next = Again(self.0.clone(), self.1 - 1);
                    spawn(async move {
                        let _next = next;
                        std::future::pending().await
                    });
                }
            }
        }
        let drops = Rc::new(Cell::new(0));
        let mut now = 0;
        // The last spawns another each time it's dropped, for ever.
        for (req, more, want) in [(1, 0, 1), (2, 3, 4), (3, u32::MAX, MAX_ROUNDS)] {
            drops.set(0);
            let held_by = Again(drops.clone(), more);
            on_request(req, async move {
                let _held = held_by;
                sleep(1).await;
                "200 "
            });
            now += 60_001;
            FAKE.with(|f| f.borrow_mut().now = now);
            on_request(100 + req, async { "200 " });
            assert_eq!((drops.get(), held()), (want, (0, 0, 0)));
        }
    }

    #[test]
    fn what_the_host_would_crash_on_is_an_error() {
        on_request(1, async {
            let one = pg::query("main", &"x".repeat(crate::MAX_BIG), &[]).await.unwrap_err();
            let big = json!("x".repeat(MAX_ASK));
            assert!(!send(&big) && call(&big).await["error"] == "too large: a message is at most 1 MB");
            let some = "x".repeat(MAX_ASK - 100);
            let all = join_all((0..17).map(|_| call(&json!(some)))).await;
            format!("200 {one} {}", all[16])
        });
        assert_eq!(said().len(), 15);
        for t in 1..=15 {
            done(t, "{}");
        }
        assert_eq!(said(), ["1 respond 200 too large: a statement and its values are at most 10 MB {\"error\":\"too much at once: 16 MB of statements, messages, and answers\"}"]);
        on_request(2, async { "x".repeat(17 << 20) });
        assert_eq!(said(), ["2 respond 500 {\"error\":\"the answer is too large\"}"]);
    }

    #[test]
    fn a_stream_reads_and_writes_and_ends() {
        on_request(1, async {
            let mut a = stream::start(Response::text(200, "hi")).await;
            while let Ok(Some(b)) = stream::read().await {
                a.write(&b).await.unwrap();
            }
            a.write(&[]).await.unwrap();
            a.done().into_answer()
        });
        assert_eq!(said(), ["1 start 200\ncontent-type: text/plain; charset=utf-8\n\n", "1 write hi"]);
        done(1, "\0");
        done(2, "\0some");
        done(3, "\0");
        done(4, "\x01");
        assert_eq!(said(), ["1 read", "1 write some", "1 read", "1 respond 200 "]);
        assert_eq!(held(), (0, 0, 0));
    }

    /// Code that takes either asks which it is.
    #[test]
    fn a_request_says_if_it_has_streams() {
        let ask = || on_request(1, async { if stream::any().await { "200 streams" } else { "200 whole" } });
        ask();
        done(1, "\u{3}");
        ask();
        done(2, "\u{2}");
        assert_eq!(said(), ["1 read", "1 respond 200 whole", "1 read", "1 respond 200 streams"]);
        // One that writes without asking isn't told that it went.
        on_request(2, async {
            let mut a = stream::start(Response { status: 200, headers: vec![], body: vec![] }).await;
            format!("200 {:?}", a.write(b"x").await)
        });
        done(3, "\u{3}");
        assert_eq!(said().last().unwrap(), "2 respond 200 Err(Gone)");
    }

    /// A read or a write that's dropped halfway: its bytes aren't lost, and
    /// nothing goes ahead of them.
    #[test]
    fn a_stream_loses_nothing_that_was_dropped() {
        on_request(1, async {
            poll_once(stream::read()).await;
            sleep(1).await;
            let first = stream::read().await;
            let mut a = stream::start(Response { status: 200, headers: vec![], body: vec![] }).await;
            poll_once(a.write(b"one")).await;
            a.write(b"two").await.unwrap();
            format!("200 {first:?}{}", a.done().status)
        });
        done(1, "\0abc"); // while it sleeps
        done(2, "");
        assert_eq!(said(), ["1 read", "1 timer 1", "1 start 200 ", "1 write one"]);
        done(3, "\0");
        assert_eq!(said(), ["1 write two"]);
        done(4, "\0");
        assert_eq!(said(), ["1 respond 200 Ok(Some([97, 98, 99]))200"]);
        assert_eq!(held(), (0, 0, 0));
    }

    /// Ended any way but `done`, an answer that began is cut; and what it
    /// still waited for is let go.
    #[test]
    fn a_stream_left_open_is_cut() {
        on_request(1, async {
            let mut a = stream::start(Response { status: 200, headers: vec![], body: vec![] }).await;
            poll_once(stream::read()).await;
            poll_once(a.write(b"some")).await;
            "500 no"
        });
        assert_eq!(said(), ["1 start 200 ", "1 read", "1 write some", "1 cut", "1 cancel 1", "1 cancel 2", "1 respond 500 no"]);
        assert_eq!(held(), (0, 0, 0));
        // The client is gone: every write says so, and it's asked no more.
        on_request(2, async {
            let mut a = stream::start(Response { status: 200, headers: vec![], body: vec![] }).await;
            let all = (a.write(b"x").await, a.write(b"y").await, stream::read().await);
            assert_eq!(all, (Err(stream::Gone), Err(stream::Gone), Err(stream::Gone)));
            "200 "
        });
        done(3, "\x02");
        done(4, "\x02");
        assert_eq!(said()[1..], ["2 write x", "2 read", "2 cut", "2 respond 200 "]);
        // Work that outlives the answer finds its streams over.
        on_request(3, async {
            spawn(async {
                sleep(1).await;
                poll_once(stream::read()).await;
            });
            "200 "
        });
        done(5, "");
        assert_eq!(held(), (0, 0, 0));
    }

    /// More than one callback may hand over goes in several.
    #[test]
    fn a_stream_writes_more_than_fits() {
        on_request(1, async {
            assert!(spend(MAX_ASKED));
            let mut a = stream::start(Response { status: 200, headers: vec![], body: vec![] }).await;
            a.write(&vec![b'x'; 300_000]).await.unwrap();
            a.done().into_answer()
        });
        assert_eq!(said(), ["1 start 200 ", "1 timer 0"]);
        (1..=3).for_each(|t| done(t, "\0"));
        assert_eq!(said(), ["1 write of 262144", "1 write of 37856", "1 respond 200 "]);
    }

    /// A stream goes on past the time a request has, while it waits on its
    /// client or keeps moving; and it doesn't keep others past theirs.
    #[test]
    fn a_stream_lasts_as_long_as_it_moves() {
        let at = |now: u64| {
            FAKE.with(|f| f.borrow_mut().now = now);
            on_request(1000 + now, async { "200 " });
            held().2
        };
        on_request(1, async {
            stream::read().await.unwrap();
            sleep(1).await;
            "200 "
        });
        on_request(2, async {
            sleep(1).await;
            "200 "
        });
        assert_eq!(at(60_000), 2);
        assert_eq!(at(60_001), 1, "the second goes, the stream waits on");
        assert_eq!(at(600_000), 1);
        done(1, "\0x");
        assert_eq!(at(660_000), 1);
        assert_eq!(at(660_001), 0, "it did nothing for as long as a request may");
    }

    /// A streaming fetch, start to end; reads and writes that are dropped
    /// lose nothing, and a write that never got there leaves no whole body.
    #[test]
    fn a_fetch_streams() {
        use crate::fetch::Fetch;
        on_request(1, async {
            let up = Fetch::post("https://a.com/").streamed(None).open_async().await;
            poll_once(up.write(b"one")).await;
            up.write(b"two").await.unwrap();
            let a = up.answer().await.unwrap();
            poll_once(up.read()).await;
            let mut all = a.status.to_string();
            while let Some(b) = up.read().await.unwrap() {
                all += std::str::from_utf8(&b).unwrap();
            }
            drop(up);
            format!("200 {all}")
        });
        assert_eq!(said()[1..], ["1 put 7 one"]);
        done(1, "\0");
        done(2, "\0");
        assert_eq!(said(), ["1 put 7 two", "1 end 7", "1 answer 7"]);
        done(3, "{\"status\":201,\"headers\":[],\"url\":\"\"}\n");
        done(4, "\0abc");
        done(5, "\x01");
        assert_eq!(said(), ["1 get 7", "1 get 7", "1 close 7", "1 respond 200 201abc"]);
        assert_eq!(held(), (0, 0, 0));
        // Dropped with a read out; and with a hole in its body.
        on_request(2, async {
            let up = Fetch::get("https://a.com/").open_async().await;
            poll_once(up.read()).await;
            drop(up);
            let up = Fetch::post("https://a.com/").streamed(None).open_async().await;
            poll_once(up.write(b"a")).await;
            poll_once(up.write(b"b")).await;
            let e = up.answer().await.unwrap_err();
            format!("200 {}", e.message)
        });
        assert_eq!(said().iter().filter(|s| !s.contains("open")).collect::<Vec<_>>(), ["2 get 7", "2 close 7", "2 put 7 a", "2 close 7", "2 close 7", "2 respond 200 a write of its body was dropped halfway, so it can't be whole"]);
        done(6, "\x02");
        done(7, "\x02");
        assert_eq!(held(), (0, 0, 0));
        // One that's cut off, and one that's over before all of it went.
        on_request(3, async {
            let up = Fetch::post("https://a.com/").streamed(None).open_async().await;
            let w = up.write(b"a").await;
            let w2 = up.write(b"b").await;
            let e = up.answer().await.unwrap_err();
            format!("200 {w:?} {w2:?} {:?} {:?}", e.kind, up.read().await)
        });
        done(8, "\x02");
        done(9, "{\"error\":\"no\",\"kind\":\"timeout\",\"sent\":true}");
        done(10, "\x02");
        assert!(said().contains(&"3 respond 200 Err(Gone) Err(Gone) Timeout Err(Gone)".to_string()));
        assert_eq!(held(), (0, 0, 0));
    }

    /// Bodies are piped after what was read, or was being read, and never
    /// after what's missing.
    #[test]
    fn a_pipe_loses_nothing_that_was_dropped() {
        use crate::fetch::Fetch;
        on_request(1, async {
            let up = Fetch::post("https://a.com/").streamed(None).open_async().await;
            poll_once(stream::read()).await;
            up.pipe_body().await.unwrap();
            let a = up.answer().await.unwrap();
            poll_once(up.read()).await;
            up.pipe_answer(crate::Response::text(a.status, "")).await.status.to_string()
        });
        assert_eq!(said()[1..], ["1 read"]);
        done(1, "\0abc");
        assert_eq!(said(), ["1 put 7 abc"]);
        done(2, "\0");
        assert_eq!(said(), ["1 body to 7", "1 end 7", "1 answer 7"]);
        done(3, "{\"status\":201,\"headers\":[],\"url\":\"\"}\n");
        let begun = said();
        assert!(begun[0] == "1 get 7" && begun[1].starts_with("1 start 201"), "{begun:?}");
        done(4, "\0def");
        assert_eq!(said(), ["1 write def"]);
        done(5, "\0");
        assert_eq!(said(), ["1 answer from 7", "1 close 7", "1 respond 500"]);
        assert_eq!(held(), (0, 0, 0));
        // The answer broke off while it was read: so does the client's.
        on_request(2, async {
            let up = Fetch::get("https://a.com/").open_async().await;
            poll_once(up.read()).await;
            up.pipe_answer(crate::Response::text(200, "")).await.status.to_string()
        });
        said();
        done(6, "\x02");
        assert_eq!(said(), ["2 close 7", "2 cut", "2 respond 500"]);
        assert_eq!(held(), (0, 0, 0));
    }

    #[test]
    #[should_panic(expected = "inside a cell_async! handler")]
    fn outside_a_handler_it_says_so() {
        send(&json!(1));
    }
}
