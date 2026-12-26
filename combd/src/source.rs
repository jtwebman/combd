//! Sources: an app's subscriptions to a broker. Each message goes to a
//! process of the app, the consumer, as a `SOURCE` request:
//!
//! ```json
//! {"source": "orders", "id": "1766560000000-0", "attempts": 1, "fields": {"sku": "a1"}}
//! {"source": "news", "channel": "eu", "message": "hello"}
//! {"source": "news", "missed": true}
//! {"source": "sales", "id": "1206", "message": "{...}", "attributes": {"to": "eu"}, "ordering_key": "ann", "published": "2026-12-26T10:00:00Z"}
//! ```
//!
//! - **A Redis Stream** can send a message again: it's acknowledged only once
//!   the consumer answered 2xx. One that isn't comes again, here or on
//!   another node, `GRACE` after its call's time ran out: Redis has the list
//!   (`XPENDING`), and nothing of it is kept here.
//! - **A Google Pub/Sub subscription** can too, and it's the same there: what
//!   isn't acknowledged comes again (`pubsub.rs`).
//! - **Channels** (Redis `SUBSCRIBE`, Postgres `LISTEN`) can't. A message
//!   gets one call at most, and after any gap the consumer is told it may
//!   have missed some (`missed`). A new connection is a gap, the first one
//!   too: what was said before it, nobody heard.
//!
//! **One reader in the fleet.** A source is an object (`builtin.rs`), so one
//! node has it. Every node asks for it, a third of a lease apart (`BEAT`),
//! which also starts it with no request, and moves it when its node dies.
//! Where it runs, its answer, which passes the output gate as any does, lets
//! that node read for one lease more (`WsOut::Source`). So a node that lost
//! the object stops within a lease of its last proof, whatever it can reach.
//!
//! **The connection** is a member of the pool (`pg::Pools::hold`; Pub/Sub has
//! none, only requests), on its own thread, which reads into a `Feed`. The object's event loop takes from that
//! and makes the calls (`Loop::source_pump`): so a slow broker holds up a
//! thread of its own, and a slow consumer holds up the reader.

use crate::builtin::{Ask, Kind};
use crate::host::{HostState, WsOut};
use crate::manifest::Process;
use crate::pg::{Link, PgLink};
use crate::redis::{Conn, Val};
use serde_json::{json, Map, Value as Json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Sources of one app: each is a thread and a connection.
pub const MAX_PER_APP: usize = 20;
/// The biggest message, as its `SOURCE` request's JSON.
const MAX_BODY: usize = 1 << 20;
/// What a source may hold, waiting and at work: past either, a stream isn't
/// read, and a channel's messages are missed.
const MAX_WAITING: usize = 1000;
const MAX_BYTES: usize = 8 << 20;
/// Entries of a stream in one answer: that many of the biggest fit in one.
const AT_ONCE: usize = 10;
/// How long after its call's time ran out a message is taken for left.
const GRACE: Duration = Duration::from_secs(5);
/// How often to look for those.
const LOOK: Duration = Duration::from_secs(5);
/// How long the reader waits on a quiet broker before it looks up.
const WAIT: Duration = Duration::from_secs(1);
/// Quiet this long, the connection is tried; and again, it's lost.
const QUIET: Duration = Duration::from_secs(10);
/// `missed` comes at most this often.
const MISSED_EVERY: Duration = Duration::from_secs(1);
/// Connected this long, it's well again.
const WELL: Duration = Duration::from_secs(30);

#[path = "pubsub.rs"]
mod pubsub;
#[cfg(test)]
pub use pubsub::tests as google;

/// Which of these go together, and that what they name is there, is the
/// manifest's to check (`manifest::from_tree`).
pub const KIND: Kind = Kind {
    name: "combd:source",
    settings: r#"
        "pool?" = { type = "string" }
        consumer = { type = "string" }
        "id?" = { type = "string", min = 1, max = 256, pattern = "^[^/]*$" }
        "channels?" = { type = "list" }
        "patterns?" = { type = "list" }
        "stream?" = { type = "string", min = 1, max = 1024 }
        "group?" = { type = "string", min = 1, max = 256 }
        "subscription?" = { type = "string", max = 400, pattern = "^projects/[a-z0-9.:-]+/subscriptions/[A-Za-z][A-Za-z0-9._~+-]+$" }
        "key?" = { type = "string", min = 1 }
        max_concurrency = { type = "int", min = 1, max = 250, default = 10 }
    "#,
    config: |_, _, _| Ok((vec![], 0)),
    check: |_| Ok(()),
    run,
};

/// All it does: say that it's here.
fn run(st: &mut HostState, _: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    if ask.method == "BEAT" {
        st.ws_out.push(WsOut::Source);
    }
    Ok(b"200 {}".to_vec())
}

/// A source, as its app's manifest has it. The node's: the cells aren't told.
#[derive(Clone, Debug, PartialEq)]
pub struct Cfg {
    pub name: String,
    /// Whose connection it has. Google's is none of the app's pools.
    pub pool: Option<String>,
    consumer: String,
    /// Which object, if the consumer is a durable one.
    id: Option<String>,
    take: Take,
    /// `max_concurrency`: calls at once.
    at_once: usize,
    /// How long one of its calls may take: the consumer's `timeout_ms`.
    timeout: Duration,
}

#[derive(Clone, Debug, PartialEq)]
enum Take {
    Channels { exact: Vec<String>, patterns: Vec<String> },
    Stream { key: String, group: String },
    Google(pubsub::Sub),
}

/// Source `name` of these processes, resolved.
pub fn cfg(name: &str, all: &BTreeMap<String, Process>) -> Result<Cfg, String> {
    let p = &all[name].settings;
    let s = |k: &str| p.get(k).and_then(Json::as_str).map(String::from);
    let list = |k: &str| -> Vec<String> { p.get(k).and_then(Json::as_array).into_iter().flatten().filter_map(|c| c.as_str().map(String::from)).collect() };
    let consumer = s("consumer").ok_or("no consumer")?;
    let timeout = all.get(&consumer).and_then(|c| c.settings.get("timeout_ms")).and_then(Json::as_u64).ok_or("no such consumer")?;
    let take = match (s("stream"), s("subscription")) {
        (Some(key), _) => Take::Stream { key, group: s("group").unwrap_or(name.into()) },
        (_, Some(sub)) => Take::Google(pubsub::Sub { name: sub, key: s("key").ok_or("no key")? }),
        _ => Take::Channels { exact: list("channels"), patterns: list("patterns") },
    };
    let pool = s("pool");
    if pool.is_none() && !matches!(take, Take::Google(_)) {
        return Err("no pool".into());
    }
    Ok(Cfg { name: name.into(), pool, consumer, id: s("id"), take, at_once: p["max_concurrency"].as_u64().unwrap_or(1) as usize, timeout: Duration::from_millis(timeout) })
}

impl Cfg {
    /// The call that hands `body` to the consumer. `None`: it's too big.
    fn call(&self, mut body: Json) -> Option<Vec<u8>> {
        body["source"] = self.name.as_str().into();
        let body = body.to_string();
        (body.len() <= MAX_BODY).then(|| json!({ "to": self.consumer, "id": self.id, "method": "SOURCE", "path": "/", "body": body }).to_string().into_bytes())
    }
}

/// 1 s, doubling, 30 s at most: until a broker is tried again.
fn backoff(fails: u32) -> Duration {
    Duration::from_secs(1 << fails.min(5)).min(Duration::from_secs(30))
}

/// 100 ms, doubling, 10 s at most: until a consumer that fails is.
fn pause(fails: u32) -> Duration {
    Duration::from_millis(100 << fails.min(7)).min(Duration::from_secs(10))
}

// ---- Between the reader and the loop ----

/// One connection's messages, on their way to the consumer.
pub struct Feed {
    cfg: Arc<Cfg>,
    st: Mutex<St>,
    /// For the reader: an answer came, or it's to stop.
    news: Condvar,
    /// Wakes the loop.
    tell: Box<dyn Fn() + Send + Sync>,
}

struct Item {
    /// A stream's: what to acknowledge.
    entry: Option<String>,
    /// Of those with the same one, one is at work at a time.
    key: Option<String>,
    call: Vec<u8>,
}

/// A call at work.
struct Out {
    entry: Option<String>,
    key: Option<String>,
    bytes: usize,
}

struct St {
    /// How long it may read, unless it's told again.
    until: Instant,
    stop: bool,
    /// Since when it's connected and hears.
    up: Option<Instant>,
    /// The reader is done, and why (`end` takes that).
    over: bool,
    why: Option<Result<(), String>>,
    waiting: VecDeque<Item>,
    out: HashMap<u64, Out>,
    next: u64,
    /// Of `waiting` and `out`.
    bytes: usize,
    /// Answered 2xx, to be acknowledged.
    acks: Vec<String>,
    /// Google's: not done, and not waiting here any more.
    lost: Vec<String>,
    /// Why its reader, which goes on, gets nothing now.
    trouble: Option<String>,
    /// There's something for the reader to look at (`doze`).
    poked: bool,
    /// The consumer is still to hear that it may have missed some, not
    /// before `missed_at`.
    missed: bool,
    missed_at: Instant,
    /// The consumer fails: no calls until `paused`.
    fails: u32,
    paused: Instant,
    /// The loop knows there's something to take.
    told: bool,
}

/// What Google's reader does next.
struct Holding {
    acks: Vec<String>,
    lost: Vec<String>,
    /// It may take more in.
    may: bool,
    over: bool,
    out: usize,
}

/// What the reader of a stream does next.
struct Turn {
    acks: Vec<String>,
    over: bool,
    room: usize,
    out: usize,
}

impl Feed {
    fn new(cfg: Arc<Cfg>, until: Instant, tell: Box<dyn Fn() + Send + Sync>) -> Feed {
        let now = Instant::now();
        let st = St { until, stop: false, up: None, over: false, why: None, waiting: VecDeque::new(), out: HashMap::new(), next: 0, bytes: 0, acks: vec![], lost: vec![], trouble: None, poked: false, missed: false, missed_at: now, fails: 0, paused: now, told: false };
        Feed { cfg, st: Mutex::new(st), news: Condvar::new(), tell }
    }

    fn st(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No more: what waits is dropped (a stream has it still), and what's at
    /// work goes on.
    fn stop(&self) {
        let mut st = self.st();
        st.stop = true;
        self.empty(&mut st);
        st.poked = true;
        self.news.notify_all();
    }

    fn empty(&self, st: &mut St) {
        st.bytes = st.out.values().map(|o| o.bytes).sum();
        let left = st.waiting.drain(..).filter_map(|i| i.entry);
        if matches!(self.cfg.take, Take::Google(_)) {
            st.lost.extend(left);
        }
    }

    /// The loop's: the next call to make, and what to say its answer is to.
    pub fn next(&self, now: Instant) -> Option<(u64, Vec<u8>)> {
        let mut st = self.st();
        st.told = false;
        if st.stop || now >= st.until || now < st.paused || st.out.len() >= self.cfg.at_once {
            return None;
        }
        // First that some were missed: the sooner the consumer looks again
        // the better, and what waits is newer than what it finds, or in it.
        let (out, call) = if st.missed && now >= st.missed_at {
            (st.missed, st.missed_at) = (false, now + MISSED_EVERY);
            (Out { entry: None, key: None, bytes: 0 }, self.cfg.call(json!({ "missed": true }))?)
        } else {
            let free = |i: &Item| i.key.is_none() || !st.out.values().any(|o| o.key == i.key);
            let at = st.waiting.iter().position(free)?;
            let i = st.waiting.remove(at)?;
            (Out { entry: i.entry, key: i.key, bytes: i.call.len() }, i.call)
        };
        st.next += 1;
        let token = st.next;
        st.out.insert(token, out);
        Some((token, call))
    }

    /// The loop's: what came of a call. (Once: a second word is nothing.)
    pub fn answered(&self, token: u64, ok: bool, now: Instant) {
        let mut st = self.st();
        let Some(out) = st.out.remove(&token) else { return };
        st.bytes -= out.bytes;
        if ok {
            st.fails = 0;
            st.acks.extend(out.entry);
        } else {
            // A channel's is gone, and so is a `missed` nobody took.
            st.missed |= out.entry.is_none();
            if let (Some(id), Take::Google(_)) = (out.entry, &self.cfg.take) {
                st.lost.push(id);
                // They come again after it, in order.
                if out.key.is_some() {
                    let behind = st.unwait("", out.key.as_deref());
                    st.lost.extend(behind);
                }
            }
            // (Several that fail together are one failure.)
            if now >= st.paused {
                st.paused = now + pause(st.fails);
                st.fails += 1;
            }
        }
        st.poked = true;
        self.news.notify_all();
        if st.missed || !st.waiting.is_empty() {
            self.tell(st);
        }
    }

    /// The reader's: connected.
    fn up(&self) {
        self.st().up.get_or_insert_with(Instant::now);
    }

    /// The reader's: it isn't, and tries again by itself.
    fn trouble(&self, why: String) {
        let mut st = self.st();
        (st.up, st.trouble) = (None, Some(why));
    }

    fn poke(&self) {
        self.st().poked = true;
        self.news.notify_all();
    }

    /// The reader's: wait until there may be something to do.
    fn doze(&self, most: Duration) {
        let mut st = self.st();
        if !st.poked {
            st = self.news.wait_timeout(st, most).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.poked = false;
    }

    /// The reader's: may it go on?
    fn goes_on(&self, let_go: &AtomicBool) -> bool {
        if let_go.load(Relaxed) {
            self.stop();
        }
        let st = self.st();
        !st.stop && Instant::now() < st.until
    }

    fn missed(&self) {
        let mut st = self.st();
        st.missed = true;
        self.tell(st);
    }

    fn tell(&self, mut st: MutexGuard<St>) {
        if !std::mem::replace(&mut st.told, true) {
            drop(st);
            (self.tell)();
        }
    }

    /// A channel's message.
    fn push(&self, body: Json) {
        let call = self.cfg.call(body);
        let mut st = self.st();
        match call {
            Some(call) if st.waiting.len() < MAX_WAITING && st.bytes + call.len() <= MAX_BYTES => {
                st.bytes += call.len();
                st.waiting.push_back(Item { entry: None, key: None, call });
            }
            _ => st.missed = true,
        }
        self.tell(st);
    }

    /// An entry of a stream. One that's too big goes without its fields, or
    /// it would come back for good.
    fn push_entry(&self, e: Entry, attempts: i64) {
        let fields = e.fields.and_then(|fields| self.cfg.call(json!({ "id": e.id, "attempts": attempts, "fields": fields })));
        let Some(call) = fields.or_else(|| self.cfg.call(json!({ "id": e.id, "attempts": attempts, "too_big": true }))) else { return };
        let mut st = self.st();
        st.bytes += call.len();
        st.waiting.push_back(Item { entry: Some(e.id), key: None, call });
        self.tell(st);
    }

    /// One of Google's: the first of these that isn't too big.
    fn push_held(&self, id: String, key: Option<String>, bodies: [Json; 3]) {
        let Some(call) = bodies.into_iter().find_map(|b| self.cfg.call(b)) else { return };
        let mut st = self.st();
        st.bytes += call.len();
        st.waiting.push_back(Item { entry: Some(id), key, call });
        self.tell(st);
    }

    /// `St::unwait`, for the reader.
    fn unwait(&self, id: &str, key: Option<&str>) -> Vec<String> {
        self.st().unwait(id, key)
    }

    /// Google's reader: what came of what it holds.
    fn held(&self, let_go: &AtomicBool) -> Holding {
        let over = !self.goes_on(let_go);
        let mut st = self.st();
        if over {
            self.empty(&mut st);
        }
        Holding { acks: std::mem::take(&mut st.acks), lost: std::mem::take(&mut st.lost), may: Instant::now() >= st.paused && st.bytes < MAX_BYTES, over, out: st.out.len() }
    }

    /// Is that entry waiting or at work here? (Kept waiting by a consumer
    /// that fails, it can look left behind.)
    fn has(&self, id: &str) -> bool {
        let st = self.st();
        st.waiting.iter().filter_map(|i| i.entry.as_deref()).chain(st.out.values().filter_map(|o| o.entry.as_deref())).any(|e| e == id)
    }

    /// A stream's reader: what's to do, once there's something (or after a
    /// moment, to look up).
    fn turn(&self, let_go: &AtomicBool) -> Turn {
        let on = self.goes_on(let_go);
        let mut st = self.st();
        let room = |st: &St| if Instant::now() < st.paused || st.bytes >= MAX_BYTES { 0 } else { self.cfg.at_once.saturating_sub(st.out.len() + st.waiting.len()) };
        if st.acks.is_empty() && if on { room(&st) == 0 } else { !st.out.is_empty() } {
            st = self.news.wait_timeout(st, WAIT / 4).unwrap_or_else(|e| e.into_inner()).0;
        }
        Turn { acks: std::mem::take(&mut st.acks), over: !on, room: room(&st), out: st.out.len() }
    }

    fn end(&self, why: Result<(), String>) {
        let mut st = self.st();
        if !st.over {
            (st.over, st.why) = (true, Some(why));
        }
    }
}

/// Whatever becomes of a reader (it's never run, it panics), its feed ends.
struct Reader(Arc<Feed>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.end(Err("its reader stopped".into()));
    }
}

impl St {
    /// `id` waits no more, nor does what has this key: which those were.
    fn unwait(&mut self, id: &str, key: Option<&str>) -> Vec<String> {
        let mut gone = vec![];
        let mut bytes = 0;
        self.waiting.retain_mut(|i| {
            let goes = i.entry.as_deref() == Some(id) || key.is_some() && i.key.as_deref() == key;
            if goes {
                bytes += i.call.len();
                gone.extend(i.entry.take());
            }
            !goes
        });
        self.bytes -= bytes;
        gone
    }
}

// ---- One loop's sources ----

/// Sources that should read here and can't, for the stats.
pub static DOWN: AtomicU64 = AtomicU64::new(0);

struct Down;

impl Down {
    fn new() -> Down {
        DOWN.fetch_add(1, Relaxed);
        Down
    }
}

impl Drop for Down {
    fn drop(&mut self) {
        DOWN.fetch_sub(1, Relaxed);
    }
}

/// A source whose object this loop would run, on any node.
pub struct Source {
    pub cfg: Arc<Cfg>,
    /// When to ask for the object again.
    pub beat: Instant,
    /// How long this node may read.
    until: Instant,
    feed: Option<Arc<Feed>>,
    fails: u32,
    /// Not before this.
    at: Instant,
    /// What it last logged.
    said: String,
    down: Option<Down>,
}

impl Source {
    pub fn new(cfg: Arc<Cfg>) -> Source {
        let now = Instant::now();
        Source { cfg, beat: now, until: now, feed: None, fails: 0, at: now, said: String::new(), down: None }
    }

    /// The object ran here: this node may read until then.
    pub fn held(&mut self, until: Instant) {
        self.until = until;
        if let Some(f) = &self.feed {
            f.st().until = until;
        }
    }

    /// The object is elsewhere, or no more.
    pub fn stop(&mut self) {
        self.until = Instant::now();
        self.down = None;
        if let Some(f) = &self.feed {
            f.stop();
        }
    }

    /// It can't read, and why.
    fn failed(&mut self, name: &str, why: &str) {
        self.say(name, why);
        self.fails += 1;
        self.down.get_or_insert_with(Down::new);
    }

    pub fn feed(&self) -> Option<Arc<Feed>> {
        self.feed.clone()
    }

    /// Something it can't do: said once, not each time.
    pub fn say(&mut self, name: &str, why: &str) {
        // (Some of it is the broker's own words.)
        let why: String = why.chars().filter(|c| !c.is_control()).take(300).collect();
        if why != self.said {
            eprintln!("source {name}: {why}");
            self.said = why;
        }
    }

    /// If it's time to connect: what a pool's member is to run.
    pub fn start(&mut self, name: &str, now: Instant, tell: impl FnOnce() -> Box<dyn Fn() + Send + Sync>) -> Option<crate::pg::Hold> {
        if now >= self.until {
            self.down = None;
        }
        if let Some(f) = self.feed.clone() {
            let mut st = f.st();
            if let Some(why) = st.trouble.take().filter(|_| !st.over && now < self.until) {
                drop(st);
                self.failed(name, &why);
                return None;
            }
            if self.fails > 0 && !st.over && st.up.is_some_and(|t| now >= t + WELL) {
                eprintln!("source {name}: connected again");
                (self.fails, self.said, self.down) = (0, String::new(), None);
            }
            if !st.over {
                return None;
            }
            match st.why.take() {
                Some(Ok(())) => self.at = now + WAIT / 2,
                Some(Err(why)) => {
                    drop(st);
                    self.at = now + backoff(self.fails);
                    self.failed(name, &why);
                }
                None => {}
            }
        }
        if now >= self.until || now < self.at {
            return None;
        }
        let feed = Arc::new(Feed::new(self.cfg.clone(), self.until, tell()));
        self.feed = Some(feed.clone());
        let reader = Reader(feed);
        let me = name.to_string();
        Some(Box::new(move |link, let_go| {
            let feed = &reader.0;
            if let Take::Google(sub) = &feed.cfg.take {
                return feed.end(pubsub::read(feed, &me, sub, let_go));
            }
            let r = link.and_then(|link| match (link, &feed.cfg.take) {
                (Link::Redis(c), Take::Stream { key, group }) => stream(feed, c, key, group, let_go),
                (Link::Redis(c), Take::Channels { exact, patterns }) => subscribe(feed, c, exact, patterns, let_go),
                (Link::Pg(p), Take::Channels { exact, .. }) => listen(feed, p, exact, let_go),
                (Link::Pg(_), Take::Stream { .. }) => Err("Postgres has no streams".into()),
                (_, Take::Google(_)) => unreachable!("above"),
            });
            feed.end(r);
        }))
    }
}

/// Run one that has no pool, on a thread of its own. (With none to be had,
/// it's dropped, and says so.)
pub fn alone(hold: crate::pg::Hold) {
    let _ = std::thread::Builder::new().name("source".into()).stack_size(512 << 10).spawn(move || hold(Err(String::new()), &AtomicBool::new(false)));
}

// ---- The readers, each on its connection's thread ----

fn listen(feed: &Feed, p: &mut PgLink, channels: &[String], let_go: &AtomicBool) -> Result<(), String> {
    // (A name is an identifier: quoted, it's taken as written.)
    let all: Vec<String> = channels.iter().map(|c| format!("LISTEN \"{}\"", c.replace('"', "\"\""))).collect();
    p.listen(&all.join("; "), QUIET)?;
    feed.up();
    feed.missed();
    let mut heard = Instant::now();
    while feed.goes_on(let_go) {
        match p.note(WAIT)? {
            Some((channel, message)) => {
                heard = Instant::now();
                feed.push(json!({ "channel": channel, "message": message }));
            }
            None if heard.elapsed() >= QUIET => {
                p.listen("", QUIET)?;
                heard = Instant::now();
            }
            None => {}
        }
        if p.dropped() {
            feed.missed();
        }
    }
    Ok(())
}

fn subscribe(feed: &Feed, c: &mut Conn, exact: &[String], patterns: &[String], let_go: &AtomicBool) -> Result<(), String> {
    for (cmd, names) in [("SUBSCRIBE", exact), ("PSUBSCRIBE", patterns)] {
        if !names.is_empty() {
            c.say(&[&[cmd], &names.iter().map(String::as_str).collect::<Vec<_>>()[..]].concat())?;
        }
    }
    let mut left = exact.len() + patterns.len();
    let (mut heard, mut asked) = (Instant::now(), false);
    while feed.goes_on(let_go) {
        let Some(v) = c.hear(WAIT)? else {
            if heard.elapsed() >= QUIET {
                if asked || left > 0 {
                    return Err("Redis went quiet".into());
                }
                c.say(&["PING"])?;
                (heard, asked) = (Instant::now(), true);
            }
            continue;
        };
        (heard, asked) = (Instant::now(), false);
        let mut l = match v {
            Val::List(l) => l,
            Val::Error(e) => return Err(e),
            _ => continue,
        };
        let kind = l.first().and_then(Val::text).unwrap_or("").to_string();
        match (kind.as_str(), l.len()) {
            ("subscribe" | "psubscribe", _) => {
                left = left.saturating_sub(1);
                if left == 0 {
                    feed.up();
                    feed.missed();
                }
            }
            _ if l.contains(&Val::Big) => feed.missed(),
            ("message", 3) | ("pmessage", 4) => {
                let (message, channel) = (l.pop().unwrap().json(), l.pop().unwrap().json());
                let mut body = json!({ "channel": channel, "message": message });
                if kind == "pmessage" {
                    body["pattern"] = l.pop().unwrap().json();
                }
                feed.push(body);
            }
            _ => {}
        }
    }
    Ok(())
}

/// The one name combd's readers have in a group. Two at once (for up to a
/// lease) don't get in each other's way: who has a message is told by how
/// long ago it was handed out, not to whom.
const ME: &str = "combd";

fn stream(feed: &Feed, c: &mut Conn, key: &str, group: &str, let_go: &AtomicBool) -> Result<(), String> {
    let ask = |c: &mut Conn, cmd: &[&str], wait: Duration| match c.ask(cmd, wait)? {
        Val::Error(e) => Err(e),
        v => Ok(v),
    };
    match ask(c, &["XGROUP", "CREATE", key, group, "0", "MKSTREAM"], Duration::ZERO) {
        Err(e) if e.starts_with("BUSYGROUP") => {}
        r => drop(r?),
    }
    feed.up();
    let left = (feed.cfg.timeout + GRACE).as_millis().to_string();
    let mut look = Instant::now();
    // Told to stop, it waits for the calls at work, to acknowledge them.
    let mut leave: Option<Instant> = None;
    loop {
        let t = feed.turn(let_go);
        if !t.acks.is_empty() {
            let mut cmd = vec!["XACK", key, group];
            cmd.extend(t.acks.iter().map(String::as_str));
            ask(c, &cmd, Duration::ZERO)?;
        }
        if t.over {
            let by = *leave.get_or_insert_with(|| Instant::now() + feed.cfg.timeout + GRACE);
            if t.out == 0 || Instant::now() >= by {
                return Ok(());
            }
            continue;
        }
        leave = None;
        if t.room == 0 {
            continue;
        }
        // What comes is held to what was asked: the server is the app's, and
        // may be anything.
        let most = t.room.min(AT_ONCE);
        let n = most.to_string();
        // What a reader left (it died, or its call failed): one at a time, so
        // one that can't be read doesn't keep the others.
        if Instant::now() >= look {
            look = Instant::now() + LOOK;
            for (id, tries) in left_of(ask(c, &["XPENDING", key, group, "IDLE", &left, "-", "+", &n], Duration::ZERO)?).into_iter().take(most) {
                if feed.has(&id) {
                    continue;
                }
                if feed.st().bytes >= MAX_BYTES {
                    break;
                }
                let got = ask(c, &["XCLAIM", key, group, ME, &left, &id], Duration::ZERO)?;
                // Trimmed from the stream before it was done (Redis 6 says so
                // with a nil; 7 forgets it by itself): there's nothing to do.
                if got == Val::List(vec![Val::Nil]) {
                    ask(c, &["XACK", key, group, &id], Duration::ZERO)?;
                    continue;
                }
                if let Some(e) = entries(got).into_iter().find(|e| e.id == id) {
                    feed.push_entry(e, tries + 1);
                    look = Instant::now();
                }
            }
            continue;
        }
        // (An answer is acknowledged once this is back.)
        let wait = if t.out > 0 { WAIT / 4 } else { WAIT };
        let ms = wait.as_millis().to_string();
        // [[key, entries]], or nil for none.
        let mut left = most;
        if let Val::List(l) = ask(c, &["XREADGROUP", "GROUP", group, ME, "COUNT", &n, "BLOCK", &ms, "STREAMS", key, ">"], wait)? {
            for s in l {
                let Val::List(mut s) = s else { continue };
                for e in s.pop().into_iter().flat_map(entries).take(left) {
                    left -= 1;
                    feed.push_entry(e, 1);
                }
            }
        }
    }
}

/// `XPENDING`'s answer: ids, and how often each was handed out.
fn left_of(v: Val) -> Vec<(String, i64)> {
    let Val::List(l) = v else { return vec![] };
    l.into_iter()
        .filter_map(|e| match e {
            Val::List(e) => match &e[..] {
                [id, _, _, Val::Int(n)] => Some((id.text()?.to_string(), *n)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct Entry {
    id: String,
    /// `None`: too big to take in.
    fields: Option<Json>,
}

/// `[[id, [field, value, ...]], ...]`. One with no id, or that's gone from
/// its stream (nil), is left out.
fn entries(v: Val) -> Vec<Entry> {
    let Val::List(l) = v else { return vec![] };
    l.into_iter()
        .filter_map(|e| {
            let Val::List(mut e) = e else { return None };
            let fields = if e.len() == 2 { e.pop()? } else { Val::Big };
            let id = e.first()?.text()?.to_string();
            let fields = match fields {
                Val::List(f) if !f.contains(&Val::Big) => {
                    let mut all = Map::new();
                    let mut f = f.into_iter();
                    while let (Some(k), Some(v)) = (f.next(), f.next()) {
                        let k = if let Val::Bytes(b) = k { String::from_utf8_lossy(&b).into_owned() } else { continue };
                        all.insert(k, v.json());
                    }
                    Some(all.into())
                }
                Val::Nil => return None,
                _ => None,
            };
            Some(Entry { id, fields })
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/source.rs"]
mod tests;
