//! Bring your own database: Postgres, through a pool the host runs. (Or
//! Redis: the pool is the same, and what its members do is in `redis.rs`.)
//!
//! Each pool in the manifest is one for the whole fleet: one **manager**
//! keeps the books (`pool.rs` decides), so the database never sees more than
//! `max` connections however many nodes there are. A **member** is one
//! connection on its own thread, started on the node of the caller who
//! asked. A cell never holds a socket or a password; it asks the pool for a
//! **lease** on a member.
//! - Every node runs an agent per pool: it sends asks to the manager, runs
//!   its members, and serves other nodes' calls on them. At max, a free
//!   member on the nearest node is leased, and its calls go over the wire.
//! - The catalog names the manager (`<org>/<app>#pool/<pool>`: node and
//!   epoch). A claim is "epoch e + 1, if it's still e", so one node wins. A
//!   node claims when there's none, or the manager's node is quiet for a
//!   lease. Members of an older epoch finish their lease and stop
//!   (`on_manager_loss = "finish"`) or stop now (`"stop"`).
//! - Once a second each node tells the manager what its members are doing,
//!   so a lost message can't leak a member.
//! - The pool starts a member when it's asked and none is free, up to `max`.
//!   At max, an ask waits in line, and fails after `wait_ms`.
//! - A lease is the member's alone: everything session-scoped works on it
//!   (transactions over many calls, row locks, advisory locks, `SET`).
//! - When a session's lease ends (released, or past `lease_ms`), the
//!   member resets (`RESET`: a rollback, then what `DISCARD ALL` does, sent
//!   with its next statement), which rolls back and releases every lock,
//!   and tells the pool it's free.
//! - A lease past `lease_ms` is taken back by the member itself: it resets,
//!   and the holder's next call gets an error. It doesn't need the pool for
//!   that.
//! - A member free for `idle_ms` stops, and its connection closes.
//! - "Too many clients" from the database: the ask waits instead of failing.
//! - A pooled statement goes in its pool's line on the node (`work.rs`),
//!   and whichever member is taking from it runs it: no lease, and no word
//!   to the agent. The agent asks for members to take from the line (asks
//!   like a session's, so `max`, the manager and other nodes' members work
//!   as for any lease) when it has work and nobody on it, while it's longer
//!   than the members on it, and for each statement that has waited `LATE`:
//!   the members may all be on slow ones. A member with nothing to take waits on
//!   the line for `KEEP`, then is free as usual; it stops after its
//!   statement when it's called back, a new manager takes over, or a
//!   session is waiting (`set_yield`). Through one agent thread, every
//!   statement was two of its messages and its books: its ceiling, however
//!   many cores (2026-10-26, RESULTS.md, "The X race on Postgres").
//! - A pooled statement's member is not reset after it, as in PgBouncer's
//!   transaction mode and the pools apps keep themselves (Postgrex, Rails,
//!   Prisma): what a statement changes in the session (a `SET`, a session
//!   advisory lock, a temp table) stays for the statements after it on that
//!   connection, until something undoes it. Undo it in the app, or use a
//!   session (`pg_open`). The reset was 9 statements after every statement:
//!   a quarter of a node's throughput on the X clone.
//!
//! Every connection has a statement timeout (a lock wait counts). The answer
//! to a statement is the same JSON as the object's own SQLite:
//! `{"rows": [[...]], "changes": n}` or `{"error": "...", "code": "SQLSTATE"}`,
//! or Postgres's own bytes, if that's how it was asked (`pgstmt.rs`).

use crate::pgstmt::{self, run, Stmts};
use crate::pool;
use crate::work::Work;
use postgres::error::SqlState;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{Config, NoTls, Socket};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use serde_json::{json, Value as Json};
use crate::fleet::Frame;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A session back to new: no transaction, settings, cursors, temp tables,
/// advisory locks, LISTENs, or prepared statements of its last holder's own
/// left (checked in an open, an aborted, and no transaction). The member's
/// own prepared statements stay: they're its cache (`Stmts`).
const RESET: &str = "ROLLBACK; CLOSE ALL; SET SESSION AUTHORIZATION DEFAULT; RESET ALL; UNLISTEN *; SELECT pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES; \
    DO $$DECLARE r record; BEGIN FOR r IN SELECT name FROM pg_prepared_statements WHERE from_sql LOOP EXECUTE format('DEALLOCATE %I', r.name); END LOOP; END$$";

pub type Reply = Box<dyn FnOnce(Vec<u8>) + Send>;
/// A pooled statement in its pool's line (`work.rs`): it, and where its
/// answer goes.
type Item = (Vec<u8>, Reply);
/// A lease, or why there isn't one.
pub type LeaseReply = Box<dyn FnOnce(Result<Lease, String>) + Send>;

/// What a source does with a member's connection, for as long as it likes
/// (`Pools::hold`), or why there's none. It ends soon after the flag is set.
pub type Hold = Box<dyn FnOnce(Result<&mut Link, String>, &AtomicBool) + Send>;

/// Every pool in the app's manifest.
#[derive(Clone, Default)]
pub struct PgCfg {
    pub pools: Vec<PoolCfg>,
}

/// One pool and its member process's settings (`manifest.rs` checked them).
/// (No `Debug`: its URL holds a password.)
#[derive(Clone, PartialEq)]
pub struct PoolCfg {
    pub name: String,
    /// `combd:redis`, not `combd:postgres`.
    pub redis: bool,
    pub url: String,
    /// Who alone vouches for its server (in PEM), if not the public roots.
    pub ca: Option<String>,
    pub max: usize,
    pub wait_ms: u64,
    pub lease_ms: u64,
    pub idle_ms: u64,
    /// An object's lease unused this long is released.
    pub session_idle_ms: u64,
    pub statement_timeout_ms: u64,
    pub connect_timeout_ms: u64,
    /// Connect attempts after the first, with backoff.
    pub retries: u32,
    /// When the manager changes, older members stop now (`stop`), not once
    /// their lease is done (`finish`).
    pub on_manager_loss_stop: bool,
}

impl PoolCfg {
    /// The manifest's defaults, for tests.
    #[cfg(test)]
    pub fn new(name: &str, url: &str) -> PoolCfg {
        PoolCfg { name: name.into(), redis: url.starts_with("redis"), url: url.into(), ca: None, max: 8, wait_ms: 5000, lease_ms: 60_000, idle_ms: 60_000, session_idle_ms: 60_000, statement_timeout_ms: 5000, connect_timeout_ms: 5000, retries: 3, on_manager_loss_stop: false }
    }
}

impl PgCfg {
    /// The pools of a resolved manifest (`None`: there are none).
    /// Named `<prefix>/<pool>` (`<org>/<app>`), so no two apps' pools meet.
    pub fn from_manifest(r: &crate::manifest::Resolved, prefix: &str) -> Option<PgCfg> {
        let pools: Vec<PoolCfg> = r
            .pools
            .iter()
            .filter_map(|(name, p)| {
                let member = r.processes.get(p.settings["member"].as_str()?)?;
                let redis = member.kind == "combd:redis";
                (redis || member.kind == "combd:postgres").then_some(())?;
                let (p, m) = (&p.settings, &member.settings);
                let n = |v: &serde_json::Value| v.as_u64().unwrap_or(0);
                Some(PoolCfg {
                    name: format!("{prefix}/{name}"),
                    redis,
                    url: m["url"].as_str()?.to_string(),
                    ca: m.get("ca").and_then(|c| c.as_str()).map(String::from),
                    max: n(&p["max"]) as usize,
                    wait_ms: n(&p["wait_ms"]),
                    lease_ms: n(&p["lease_ms"]),
                    idle_ms: n(&p["idle_ms"]),
                    session_idle_ms: n(&p["session_idle_ms"]),
                    statement_timeout_ms: n(&m[if redis { "timeout_ms" } else { "statement_timeout_ms" }]),
                    connect_timeout_ms: n(&m["connection.timeout_ms"]),
                    retries: n(&m["connection.retries"]) as u32,
                    on_manager_loss_stop: p["on_manager_loss"].as_str() == Some("stop"),
                })
            })
            .collect();
        (!pools.is_empty()).then_some(PgCfg { pools })
    }
}

/// A member, leased: calls on it are checked against the lease id, so a
/// holder whose lease ran out (or was released) can't reach the next one's.
/// The member may be on this node, or on another (at max, the nearest free
/// one is reused): then each call goes over the wire.
#[derive(Clone)]
pub struct Lease {
    id: u64,
    to: To,
    /// Its pool's `session_idle_ms`.
    pub session_idle: Duration,
}

#[derive(Clone)]
enum To {
    Here(Sender<Job>),
    There { agent: Sender<Msg>, node: u32, key: Key },
}

const LOST: &str = "the database session was lost";

fn lost() -> Vec<u8> {
    json!({ "error": LOST }).to_string().into_bytes()
}

impl Lease {
    pub fn query(&self, req: Vec<u8>, reply: Reply) {
        self.run(req, reply, false);
    }

    fn run(&self, req: Vec<u8>, reply: Reply, release: bool) {
        // A member that's gone can't answer: say so, or the caller waits forever.
        match &self.to {
            To::Here(m) => {
                if let Err(std::sync::mpsc::SendError(Job::Query { reply, .. })) = m.send(Job::Query { lease: self.id, req, reply, release }) {
                    reply(lost());
                }
            }
            To::There { agent, node, key } => {
                if let Err(std::sync::mpsc::SendError(Msg::RemoteQuery { reply, .. })) = agent.send(Msg::RemoteQuery { node: *node, key: *key, lease: self.id, req, reply, release }) {
                    reply(lost());
                }
            }
        }
    }

    /// The member is `f`'s, until that's done; then it stops. Only one on
    /// this node: another node's stops now, so there's room for one here.
    fn hold(self, f: Hold) {
        match self.to {
            To::Here(m) => {
                if let Err(std::sync::mpsc::SendError(Job::Hold(_, f))) = m.send(Job::Hold(self.id, f)) {
                    f(Err("the pool's connection was lost".into()), &AtomicBool::new(true));
                }
            }
            To::There { agent, node, key } => {
                let _ = agent.send(Msg::RemoteRelease { node, key, lease: self.id, stop: true });
                f(Err("every connection of the pool is another node's: asked for one back".into()), &AtomicBool::new(true));
            }
        }
    }

    /// Done with it: the member resets and goes back to the pool.
    pub fn release(&self) {
        match &self.to {
            To::Here(m) => {
                let _ = m.send(Job::Release(self.id));
            }
            To::There { agent, node, key } => {
                let _ = agent.send(Msg::RemoteRelease { node: *node, key: *key, lease: self.id, stop: false });
            }
        }
    }
}

enum Job {
    Lease(u64),
    /// Take from the pool's line, on lease `u64`, until it's empty or the
    /// member is let go.
    Pull(u64),
    Query { lease: u64, req: Vec<u8>, reply: Reply, release: bool },
    Release(u64),
    Hold(u64, Hold),
    /// Stop, if that lease still holds it.
    StopOn(u64),
    Stop,
}

/// A member: (its manager's epoch, its id there).
type Key = (u32, u64);

/// What a pool's agent hears.
enum Msg {
    Ask(LeaseReply),
    /// The line has work and nobody to take it, or nobody free to.
    Kick,
    /// From its own members.
    Started(Key, Result<(), bool>),
    Free(Key),
    Gone(Key),
    /// A source has it.
    Held(Key),
    /// From another node (or itself).
    Net(Env),
    /// A call on a lease of another node's member.
    RemoteQuery { node: u32, key: Key, lease: u64, req: Vec<u8>, reply: Reply, release: bool },
    /// `stop`: and it's to stop.
    RemoteRelease { node: u32, key: Key, lease: u64, stop: bool },
    /// A claim on the manager's epoch went in, or didn't.
    Claimed(u32, bool),
    /// A deploy replaced this pool: let its members finish, then go.
    Retire,
}

/// A message between two nodes' agents of one pool, over the wire.
#[derive(Serialize, Deserialize)]
struct Env {
    pool: String,
    /// The manager's epoch it's about (a member's, for member calls).
    epoch: u32,
    from: u32,
    #[serde(flatten)]
    m: Net,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Net {
    // To the manager.
    Ask { ask: u64, near: Vec<(u32, u64)> },
    Started { member: u64, ok: bool, full: bool },
    Resetting { member: u64 },
    Free { member: u64 },
    Gone { member: u64 },
    Held { member: u64 },
    /// The asker's own node served it: drop it from the line.
    Cancel { ask: u64 },
    /// Once a second: this node's members, and which are busy (or kept).
    Report { members: Vec<(u64, bool)> },
    // From the manager.
    Start { ask: u64, member: u64, lease: u64 },
    /// To a free member's node: lease it, then tell the asker.
    Grant { ask: u64, asker: u32, member: u64, lease: u64 },
    Fail { ask: u64 },
    Stop { member: u64 },
    /// Hand a kept member back once its lease is done.
    Recall { member: u64 },
    // Between the asker's node and the member's.
    Granted { ask: u64, member: u64, lease: u64 },
    Query { member: u64, lease: u64, id: u64, req: String, release: bool },
    Answer { id: u64, body: String },
    Release { member: u64, lease: u64 },
    /// The same, and the member stops.
    Close { member: u64, lease: u64 },
}

/// A request or an answer between two nodes, whose messages are JSON: one in
/// Postgres's own bytes is its first byte, then base64. (A node before 0.2.1
/// can't read that as a request, and says so. ponytail: a third bigger, on
/// calls that cross nodes only; a frame of its own if those get busy.)
fn to_wire(b: &[u8]) -> String {
    if combd_sdk::pg::host::is(b) { format!("\u{1}{}", crate::ws::base64(&b[1..])) } else { String::from_utf8_lossy(b).into_owned() }
}

fn from_wire(s: String) -> Vec<u8> {
    match s.strip_prefix('\u{1}').map(crate::ws::unbase64) {
        Some(b) => [&[1][..], &b.unwrap_or_default()].concat(),
        None => s.into_bytes(),
    }
}

/// This node in a fleet, for its pools: who it is, the wire to the others,
/// and the catalog, which names each pool's manager.
pub struct PoolFleet {
    pub me: u32,
    pub wire: crate::wire::Wire,
    pub cat: Arc<crate::catnode::CatNode>,
    /// When each node was last heard from (its heartbeats).
    pub heard: Arc<Mutex<HashMap<u32, (u64, Instant)>>>,
    pub lease_ms: u64,
    /// Where its pools may connect.
    pub egress: Egress,
}

/// Where a fleet's pools may connect: any public or private network, and
/// what the operator lists in `COMBD_POOL_ALLOW` (say `127.0.0.1/32`, for a
/// Postgres on the node itself). A pool's URL is the tenant's, so without
/// this it could reach the node's own ports (a local Postgres that trusts
/// local logins, the admin port). A cloud's metadata service is never open.
#[derive(Clone, Default)]
pub struct Egress(Vec<(std::net::IpAddr, u8)>);

impl Egress {
    pub fn from_env() -> Egress {
        // (`COMBD_PG_ALLOW` is its name from when all pools were Postgres.)
        let v = |k: &str| std::env::var(k).unwrap_or_default();
        Egress::parse(&format!("{},{}", v("COMBD_POOL_ALLOW"), v("COMBD_PG_ALLOW")))
    }

    /// A bad entry is left out (so it allows less, never more), with a warning.
    pub fn parse(s: &str) -> Egress {
        Egress(
            s.split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .filter_map(|n| {
                    let net = n.split_once('/').and_then(|(ip, bits)| Some((v4(ip.parse().ok()?), bits.parse().ok()?)));
                    let net = net.filter(|&(ip, bits)| bits <= if ip.is_ipv4() { 32 } else { 128 });
                    if net.is_none() {
                        eprintln!("combd     COMBD_POOL_ALLOW: {n} isn't a network (like 127.0.0.1/32), left out");
                    }
                    net
                })
                .collect(),
        )
    }

    pub fn allows(&self, ip: std::net::IpAddr) -> bool {
        let ip = v4(ip);
        !crate::fetch::metadata(ip) && ((ordinary(ip) && !crate::fetch::own(ip)) || self.0.iter().any(|&(net, bits)| within(ip, net, bits)))
    }

    /// `pg` with each host pinned to an address it allows, resolved now, so
    /// the connection goes where it was checked (a name can't change
    /// between the check and the connect).
    fn pin(&self, pg: &Config) -> Result<Config, String> {
        use tokio_postgres::config::Host;
        if !pg.get_hostaddrs().is_empty() {
            return match pg.get_hostaddrs().iter().find(|&&ip| !self.allows(ip)) {
                Some(ip) => Err(format!("{ip} isn't allowed (COMBD_POOL_ALLOW)")),
                None => Ok(pg.clone()),
            };
        }
        let mut out = pg.clone();
        let ports = pg.get_ports();
        for (i, h) in pg.get_hosts().iter().enumerate() {
            let Host::Tcp(name) = h else {
                return Err("a Unix socket isn't allowed".into());
            };
            let port = ports.get(i).or(ports.first()).copied().unwrap_or(5432);
            let addrs: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&(name.as_str(), port)).map_err(|e| format!("{name}: {e}"))?.map(|a| a.ip()).collect();
            let ip = addrs.iter().copied().find(|&ip| self.allows(ip)).ok_or_else(|| match addrs.first() {
                Some(a) if a.to_string() != *name => format!("{name} is at {a}, which isn't allowed (COMBD_POOL_ALLOW)"),
                Some(_) => format!("{name} isn't allowed (COMBD_POOL_ALLOW)"),
                None => format!("{name}: no address"),
            })?;
            out.hostaddr(ip);
        }
        Ok(out)
    }
}

/// `pg` as it is, for a node whose apps are its owner's own, unless it leads
/// to a cloud's metadata service.
fn no_metadata(pg: &Config) -> Result<Config, String> {
    let named = pg.get_hosts().iter().filter_map(|h| match h {
        tokio_postgres::config::Host::Tcp(n) => std::net::ToSocketAddrs::to_socket_addrs(&(n.as_str(), 0)).ok(),
        _ => None,
    });
    match named.flatten().map(|a| a.ip()).chain(pg.get_hostaddrs().iter().copied()).find(|&ip| crate::fetch::metadata(ip)) {
        Some(ip) => Err(format!("{ip} is a cloud's metadata service")),
        None => Ok(pg.clone()),
    }
}

/// An IPv6 address that holds an IPv4 one (`::ffff:a.b.c.d`, NAT64's
/// `64:ff9b::a.b.c.d`) as that IPv4 address.
pub fn v4(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(a) if a.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0] => std::net::Ipv4Addr::from(u128::from(a) as u32).into(),
        std::net::IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, Into::into),
        _ => ip,
    }
}

/// Somewhere a database could be, public or private: not this machine,
/// (nor at its other addresses: `fetch::own`), not link-local, not multicast
/// or reserved.
fn ordinary(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_loopback() || a.is_link_local() || a.is_unspecified() || a.is_multicast() || o[0] == 0 || o[0] >= 240)
        }
        std::net::IpAddr::V6(a) => {
            let s = a.segments()[0];
            !(a.is_loopback() || a.is_unspecified() || a.is_multicast() || s & 0xffc0 == 0xfe80 || a.to_ipv4().is_some())
        }
    }
}

pub fn within(ip: std::net::IpAddr, net: std::net::IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(n)) => bits == 0 || u32::from(a) >> (32 - bits) == u32::from(n) >> (32 - bits),
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(n)) => bits == 0 || u128::from(a) >> (128 - bits) == u128::from(n) >> (128 - bits),
        _ => false,
    }
}

/// Every pool on this node, by name. A deploy can add pools (`ensure`).
pub struct Pools {
    pools: Mutex<HashMap<String, (PoolCfg, Sender<Msg>, Arc<Work<Item>>)>>,
    fleet: Option<Arc<PoolFleet>>,
    stop: Arc<AtomicBool>,
    /// Round trips (ms) from here to other nodes, for picking the nearest.
    pub rtt: Arc<Mutex<HashMap<u32, u64>>>,
    big: Big,
}

/// Bytes of big requests on their way, by app. An instance may have
/// thousands of requests in flight, and each may be `fetch::MAX_ASK`.
type Big = Arc<Mutex<HashMap<String, usize>>>;
/// From this size a request counts, to at most `MAX_BIG` for an app. (The
/// small ones are held to by their number alone: 10,000 for an instance.)
const BIG: usize = 16 << 10;
const MAX_BIG: usize = 64 << 20;

/// A big request's bytes, given back when its answer is there, or it's
/// dropped.
struct Held(Big, String, usize);

impl Drop for Held {
    fn drop(&mut self) {
        let mut all = self.0.lock().unwrap();
        let Some(n) = all.get_mut(&self.1) else { return };
        *n -= self.2;
        if *n == 0 {
            all.remove(&self.1);
        }
    }
}

impl Pools {
    /// `reply`, for a request of `app`'s with `len` bytes, if there's room
    /// for them.
    pub fn room(&self, app: impl FnOnce() -> String, len: usize, reply: Reply) -> Result<Reply, String> {
        if len < BIG {
            return Ok(reply);
        }
        let app = app();
        let mut all = self.big.lock().unwrap();
        let n = all.entry(app.clone()).or_default();
        if *n + len > MAX_BIG {
            return Err("too many bytes on their way to the app's databases at once: try again".into());
        }
        *n += len;
        let held = Held(self.big.clone(), app, len);
        Ok(Box::new(move |a| {
            drop(held);
            reply(a)
        }))
    }

    /// With `fleet`, each pool is one for the whole fleet (one manager, its
    /// members on every node); without, one on this node.
    pub fn start(cfg: &PgCfg, fleet: Option<PoolFleet>, stop: Arc<AtomicBool>) -> Pools {
        let p = Pools { pools: Mutex::new(HashMap::new()), fleet: fleet.map(Arc::new), stop, rtt: Arc::default(), big: Arc::default() };
        p.ensure(&cfg.pools);
        p
    }

    /// Start every pool in `cfgs` that isn't running, or runs with other
    /// settings (a deploy changed them: the new one takes the name, and the
    /// old one's members finish their leases and stop).
    pub fn ensure(&self, cfgs: &[PoolCfg]) {
        let mut pools = self.pools.lock().unwrap();
        for p in cfgs {
            if pools.get(&p.name).is_some_and(|(c, ..)| c == p) {
                continue;
            }
            let to = match target(p) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("combd     pools.{}: {e}", p.name);
                    continue;
                }
            };
            let (tx, rx) = channel();
            let work: Arc<Work<Item>> = Arc::default();
            let agent = Agent::new(p.clone(), to, self.fleet.clone(), tx.clone(), self.stop.clone(), self.rtt.clone(), work.clone());
            std::thread::Builder::new().name("pg-agent".into()).spawn(move || agent.run(rx)).expect("pg agent thread");
            // The old one's members finish its line (nothing new joins it).
            if let Some((_, old, _)) = pools.insert(p.name.clone(), (p.clone(), tx, work)) {
                let _ = old.send(Msg::Retire);
            }
        }
    }

    pub fn has(&self, binding: &str) -> bool {
        self.pools.lock().unwrap().contains_key(binding)
    }

    /// One statement, in the pool's line: whichever of this node's members
    /// is free takes it, with no word to the agent (but when nobody's
    /// pulling: then it finds someone).
    pub fn query(&self, binding: &str, req: Vec<u8>, reply: Reply) {
        let p = self.pools.lock().unwrap().get(binding).map(|(c, tx, w)| (c.wait_ms, tx.clone(), w.clone()));
        match p {
            Some((wait_ms, tx, work)) => {
                if work.push((req, reply), Instant::now() + Duration::from_millis(wait_ms)) {
                    let _ = tx.send(Msg::Kick);
                }
            }
            None => reply(json!({ "error": format!("no database binding {binding:?}") }).to_string().into_bytes()),
        }
    }

    /// Lease a member: now, once one's started, or once one's free.
    pub fn lease(&self, binding: &str, reply: LeaseReply) {
        let tx = self.pools.lock().unwrap().get(binding).map(|(_, tx, _)| tx.clone());
        match tx {
            Some(p) => {
                let _ = p.send(Msg::Ask(reply));
            }
            None => reply(Err(format!("no database binding {binding:?}"))),
        }
    }

    /// Lease a member for good: `f` has its connection until it's done, or
    /// told to go (a new manager, whose books don't have it; other settings).
    pub fn hold(&self, binding: &str, f: Hold) {
        self.lease(binding, Box::new(move |l| match l {
            Ok(l) => l.hold(f),
            Err(e) => f(Err(e), &AtomicBool::new(true)),
        }));
    }

    /// A pool message from another node.
    pub fn deliver(&self, body: &[u8]) {
        let Ok(env) = serde_json::from_slice::<Env>(body) else { return };
        if let Some((_, tx, _)) = self.pools.lock().unwrap().get(&env.pool) {
            let _ = tx.send(Msg::Net(env));
        }
    }
}

/// Where a pool connects, from its settings. The error never has its URL,
/// which holds a password.
fn target(p: &PoolCfg) -> Result<Target, String> {
    if p.redis {
        let times = crate::redis::Times { connect: Duration::from_millis(p.connect_timeout_ms), request: Duration::from_millis(p.statement_timeout_ms) };
        let to = crate::redis::Target::parse(&p.url)?;
        return Ok(Target::Redis(match &p.ca {
            Some(ca) => to.trusting(ca)?,
            None => to,
        }, times));
    }
    // What libpq calls these is what `require` is here, or less.
    let url = p.url.replace("sslmode=verify-full", "sslmode=require").replace("sslmode=verify-ca", "sslmode=require");
    let mut pg: Config = url.parse().map_err(|_| "its url isn't a Postgres URL, or it has an option after the ? that combd doesn't know")?;
    // Startup options are what RESET (and so DISCARD ALL) goes back
    // to. A session left in a transaction (its node died) ends on the
    // server soon after its lease would have.
    pg.options(&format!("-c statement_timeout={} -c idle_in_transaction_session_timeout={}", p.statement_timeout_ms, p.lease_ms + 5000));
    pg.connect_timeout(Duration::from_millis(p.connect_timeout_ms));
    pg.keepalives(true).keepalives_idle(Duration::from_secs(10));
    if pg.get_application_name().is_none() {
        pg.application_name("combd");
    }
    let tls = match &p.ca {
        // Over TLS, whatever the URL says.
        Some(ca) => {
            pg.ssl_mode(tokio_postgres::config::SslMode::Require);
            crate::tls::trusting(ca, false)?
        }
        None => crate::s3::tls_config(),
    };
    Ok(Target::Pg(Box::new(pg), tls))
}

/// The catalog entry naming a pool's manager: `<org>/<app>#pool/<pool>`.
fn cat_key(pool: &str) -> String {
    match pool.rsplit_once('/') {
        Some((app, p)) => format!("{app}#pool/{p}"),
        None => format!("{pool}#pool/"),
    }
}

/// A manager's epoch for the catalog's check: (node, epoch).
pub fn manager_of(v: &[u8]) -> Option<(u32, u32)> {
    let v: Json = serde_json::from_slice(v).ok()?;
    Some((v["node"].as_u64()? as u32, v["epoch"].as_u64()? as u32))
}

/// The pool's books, on the node that manages it: `pool::Core` decides,
/// this turns its answers into messages.
struct Manager {
    epoch: u32,
    core: pool::Core,
    /// The core's asks: (the asker's node, its own ask id).
    asks: HashMap<u64, (u32, u64)>,
    /// Members starting, and the core ask each is for.
    starts: HashMap<u64, u64>,
    next_ask: u64,
    next_lease: u64,
    /// Each member's node.
    nodes: HashMap<u64, u32>,
}

impl Manager {
    fn new(epoch: u32, cfg: &PoolCfg) -> Manager {
        let core = pool::Core::new(pool::Cfg { max: cfg.max, idle_ms: cfg.idle_ms, wait_ms: cfg.wait_ms });
        Manager { epoch, core, asks: HashMap::new(), starts: HashMap::new(), next_ask: 0, next_lease: 0, nodes: HashMap::new() }
    }

    fn on(&mut self, now: u64, from: u32, m: Net) -> Vec<(u32, Net)> {
        let outs = match m {
            Net::Ask { ask, near } => {
                self.next_ask += 1;
                self.asks.insert(self.next_ask, (from, ask));
                self.core.ask(now, self.next_ask, from as u64, near.into_iter().map(|(n, ms)| (n as u64, ms)).collect())
            }
            Net::Started { member, ok, full } => {
                // Started, or failed for good: that ask is done. Full: it's
                // back in line, under the same id.
                if let Some(a) = self.starts.remove(&member).filter(|_| !full) {
                    self.asks.remove(&a);
                }
                if !ok {
                    self.nodes.remove(&member);
                }
                self.core.started(now, member, ok, full)
            }
            Net::Resetting { member } => {
                self.core.resetting(member);
                vec![]
            }
            Net::Free { member } => self.core.free(now, member),
            Net::Gone { member } => {
                self.nodes.remove(&member);
                self.core.gone(now, member)
            }
            Net::Held { member } => {
                self.core.held(member);
                vec![]
            }
            Net::Report { members } => self.core.report(now, from as u64, &members),
            Net::Cancel { ask } => {
                if let Some(a) = self.asks.iter().find(|(_, v)| **v == (from, ask)).map(|(&a, _)| a) {
                    self.asks.remove(&a);
                    self.core.cancel(a);
                }
                vec![]
            }
            _ => vec![],
        };
        self.outs(outs, from)
    }

    fn outs(&mut self, outs: Vec<pool::Out>, from: u32) -> Vec<(u32, Net)> {
        let mut sends = vec![];
        for o in outs {
            match o {
                pool::Out::Grant { ask, member } => {
                    let (Some((asker, their)), Some(&node)) = (self.asks.remove(&ask), self.nodes.get(&member)) else { continue };
                    self.next_lease += 1;
                    sends.push((node, Net::Grant { ask: their, asker, member, lease: self.next_lease }));
                }
                pool::Out::Start { ask, member, node } => {
                    let Some(&(_, their)) = self.asks.get(&ask) else { continue };
                    self.next_lease += 1;
                    self.nodes.insert(member, node as u32);
                    self.starts.insert(member, ask);
                    sends.push((node as u32, Net::Start { ask: their, member, lease: self.next_lease }));
                }
                pool::Out::Fail { ask } => {
                    if let Some((asker, their)) = self.asks.remove(&ask) {
                        sends.push((asker, Net::Fail { ask: their }));
                    }
                }
                pool::Out::Stop { member } => sends.push((self.nodes.get(&member).copied().unwrap_or(from), Net::Stop { member })),
                pool::Out::Recall { member } => {
                    if let Some(&node) = self.nodes.get(&member) {
                        sends.push((node, Net::Recall { member }));
                    }
                }
            }
        }
        sends
    }
}

struct Mine {
    tx: Sender<Job>,
    /// In a lease.
    busy: bool,
    /// Released, cleaning up: free in a moment.
    resetting: bool,
    /// Kept by this node for its own asks (to the manager it's busy), and
    /// since when it's been free here.
    kept: bool,
    free_since: Instant,
    /// The manager wants it back.
    recalled: bool,
    /// A source's, for good (`Pools::hold`).
    held: bool,
    /// Stop taking from the line after this statement (called back, or a
    /// new manager): read by the member between statements. A held one is
    /// never called back: its source is to go.
    let_go: Arc<AtomicBool>,
}

/// How long a node keeps a member no ask of its own has used, before it
/// goes back to the pool.
const KEEP: Duration = Duration::from_secs(5);
/// How long a pooled statement waits before a member is asked for it alone,
/// whatever the others do. A quick statement's member is free long before
/// this, and one that isn't by then may stay on its statement for seconds,
/// while a new connection takes about this long.
const LATE: Duration = Duration::from_millis(20);
/// How often the agent looks around.
const TICK: Duration = Duration::from_millis(100);
/// Lease ids a node gives out itself, apart from the manager's.
const LOCAL_LEASE: u64 = 1 << 62;

/// A pool's agent on one node: it runs this node's members, sends asks and
/// member news to the manager, serves other nodes' calls on its members,
/// and, if this node is the manager, runs the books too.
/// The most of a node's asks waiting at the manager at once: enough for it
/// to grow the pool and call members back from other nodes, few enough that
/// its queue stays short (it looks at every ask there on every change, and
/// a node's own members serve the rest as they come free).
const AT_MANAGER: usize = 16;

struct Agent {
    cfg: PoolCfg,
    to: Target,
    fleet: Option<Arc<PoolFleet>>,
    me: u32,
    tx: Sender<Msg>,
    stop: Arc<AtomicBool>,
    rtt: Arc<Mutex<HashMap<u32, u64>>>,
    t0: Instant,
    /// The manager, as the catalog names it: (node, epoch).
    mgr: Option<(u32, u32)>,
    managing: Option<Manager>,
    /// Epochs this process claimed (and so may manage).
    claimed: std::collections::HashSet<u32>,
    claiming: bool,
    /// Asks that came to this node as the manager of an epoch it isn't
    /// managing yet: another node saw its claim first, or it's this node's
    /// from before a restart. Nobody sends an ask twice.
    early: Vec<Env>,
    retiring: bool,
    /// This node's asks, oldest first: (reply, deadline, sent to the manager).
    asks: std::collections::BTreeMap<u64, (LeaseReply, Instant, bool)>,
    /// How many of `asks` aren't sent yet (so `top_up` needn't look at all).
    unsent: usize,
    next_ask: u64,
    next_lease: u64,
    members: HashMap<Key, Mine>,
    /// Members starting: (their ask, their first lease).
    starting: HashMap<Key, (u64, u64)>,
    /// Calls out on other nodes' members.
    queries: HashMap<u64, (Reply, Instant)>,
    next_query: u64,
    last_tick: Instant,
    /// The line has statements waiting: when to look at it next.
    watch: Option<Instant>,
    last_report: Instant,
    local: std::collections::VecDeque<Env>,
    /// Pooled statements in line, and the asks this node made for members to
    /// take from it (they're served like any other ask).
    work: Arc<Work<Item>>,
    pull_asks: std::collections::HashSet<u64>,
}

impl Agent {
    fn new(cfg: PoolCfg, to: Target, fleet: Option<Arc<PoolFleet>>, tx: Sender<Msg>, stop: Arc<AtomicBool>, rtt: Arc<Mutex<HashMap<u32, u64>>>, work: Arc<Work<Item>>) -> Agent {
        let me = fleet.as_ref().map_or(0, |f| f.me);
        let mut a = Agent {
            cfg,
            to,
            fleet,
            me,
            tx,
            stop,
            rtt,
            t0: Instant::now(),
            mgr: None,
            managing: None,
            claimed: Default::default(),
            claiming: false,
            early: vec![],
            retiring: false,
            asks: Default::default(),
            unsent: 0,
            next_ask: 0,
            next_lease: LOCAL_LEASE,
            members: HashMap::new(),
            starting: HashMap::new(),
            queries: HashMap::new(),
            next_query: 0,
            last_tick: Instant::now(),
            watch: None,
            last_report: Instant::now(),
            local: Default::default(),
            work,
            pull_asks: Default::default(),
        };
        // On its own, this node manages its pools.
        if a.fleet.is_none() {
            a.mgr = Some((0, 1));
            a.managing = Some(Manager::new(1, &a.cfg));
        }
        a
    }

    fn now(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            // Retired: done once its members are, and its line (what's left
            // with nobody to take it fails at its deadline, in `tick`).
            if self.stop.load(Relaxed) || (self.retiring && self.members.is_empty() && self.work.look().0 == 0) {
                for m in self.members.values() {
                    m.let_go.store(true, Relaxed);
                    let _ = m.tx.send(Job::Stop);
                }
                return;
            }
            let wait = self.watch.map_or(TICK, |t| t.saturating_duration_since(Instant::now()).min(TICK));
            match rx.recv_timeout(wait) {
                Ok(m) => self.on(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.last_tick.elapsed() >= TICK {
                self.last_tick = Instant::now();
                self.tick();
            }
            if self.watch.is_some_and(|t| Instant::now() >= t) {
                self.watch = self.work.watch().then(|| Instant::now() + LATE);
                if self.late() > 0 {
                    self.top_up();
                }
            }
            while let Some(env) = self.local.pop_front() {
                self.net(env);
            }
        }
    }

    fn send(&mut self, node: u32, epoch: u32, m: Net) {
        let env = Env { pool: self.cfg.name.clone(), epoch, from: self.me, m };
        if node == self.me {
            return self.local.push_back(env);
        }
        if let Some(f) = &self.fleet {
            f.wire.push(node, Frame::Pool { body: serde_json::to_vec(&env).unwrap() });
        }
    }

    /// To the manager of `epoch`, if it's still the one.
    fn to_mgr(&mut self, epoch: u32, m: Net) {
        if let Some((node, e)) = self.mgr.filter(|g| g.1 == epoch) {
            self.send(node, e, m);
        }
    }

    fn near(&self) -> Vec<(u32, u64)> {
        self.rtt.lock().unwrap().iter().map(|(&n, &ms)| (n, ms)).collect()
    }

    fn old(&self, epoch: u32) -> bool {
        self.retiring || self.mgr.is_some_and(|g| epoch < g.1)
    }

    fn session_idle(&self) -> Duration {
        Duration::from_millis(self.cfg.session_idle_ms)
    }

    fn on(&mut self, m: Msg) {
        match m {
            Msg::Ask(reply) => {
                self.next_ask += 1;
                let ask = self.next_ask;
                self.asks.insert(ask, (reply, Instant::now() + Duration::from_millis(self.cfg.wait_ms + 1000), false));
                self.unsent += 1;
                self.top_up();
            }
            Msg::Kick => {
                self.watch.get_or_insert_with(|| Instant::now() + LATE);
                self.top_up()
            }
            Msg::Started(key, r) => {
                let (ask, lease) = self.starting.remove(&key).unwrap_or_default();
                match r {
                    Ok(()) => match (self.take_ask(&ask), self.members.get(&key)) {
                        (Some((reply, ..)), Some(m)) => reply(Ok(Lease { id: lease, to: To::Here(m.tx.clone()), session_idle: self.session_idle() })),
                        // Its asker gave up: it goes back to the pool.
                        (None, Some(m)) => {
                            let _ = m.tx.send(Job::Release(lease));
                        }
                        _ => {}
                    },
                    Err(full) => {
                        self.members.remove(&key);
                        // Full: the ask waits in line again.
                        if !full {
                            if let Some((reply, ..)) = self.take_ask(&ask) {
                                reply(Err("the database is unreachable".into()));
                            }
                            // (The next try is a while off, not at the next look.)
                            self.watch = self.watch.map(|_| Instant::now() + TICK);
                        }
                    }
                }
                self.to_mgr(key.0, Net::Started { member: key.1, ok: r.is_ok(), full: r == Err(true) });
            }
            Msg::Free(key) => {
                let old = self.old(key.0);
                let Some(m) = self.members.get_mut(&key) else { return };
                (m.busy, m.resetting, m.free_since) = (false, false, Instant::now());
                // From an older manager, done with its lease: it stops.
                if old {
                    let _ = m.tx.send(Job::Stop);
                    return;
                }
                // Kept: this node's next ask gets it, or it waits for one.
                if m.kept && !m.recalled {
                    return self.top_up();
                }
                m.kept = false;
                self.to_mgr(key.0, Net::Free { member: key.1 });
                self.top_up();
            }
            Msg::Gone(key) => {
                self.members.remove(&key);
                self.to_mgr(key.0, Net::Gone { member: key.1 });
                self.top_up();
            }
            Msg::Held(key) => {
                let old = self.old(key.0);
                let Some(m) = self.members.get_mut(&key) else { return };
                m.held = true;
                m.let_go.store(old, Relaxed);
                self.to_mgr(key.0, Net::Held { member: key.1 });
            }
            Msg::Net(env) => self.net(env),
            Msg::RemoteQuery { node, key, lease, req, reply, release } => {
                self.next_query += 1;
                let id = self.next_query;
                self.queries.insert(id, (reply, Instant::now() + Duration::from_millis(self.cfg.statement_timeout_ms + 5000)));
                self.send(node, key.0, Net::Query { member: key.1, lease, id, req: to_wire(&req), release });
            }
            Msg::RemoteRelease { node, key, lease, stop } => {
                let member = key.1;
                self.send(node, key.0, if stop { Net::Close { member, lease } } else { Net::Release { member, lease } })
            }
            Msg::Claimed(e, ok) => {
                self.claiming = false;
                if ok {
                    self.claimed.insert(e);
                }
            }
            Msg::Retire => {
                self.retiring = true;
                self.managing = None;
                self.members.values().filter(|m| m.held).for_each(|m| m.let_go.store(true, Relaxed));
                for m in self.members.values().filter(|m| !m.busy) {
                    let _ = m.tx.send(Job::Stop);
                }
            }
        }
    }

    fn net(&mut self, env: Env) {
        let Env { pool, epoch, from, m } = env;
        let cur = self.mgr.map_or(0, |g| g.1);
        match m {
            Net::Ask { .. } | Net::Started { .. } | Net::Resetting { .. } | Net::Free { .. } | Net::Gone { .. } | Net::Held { .. } | Net::Cancel { .. } | Net::Report { .. } => {
                let now = self.now();
                let Some(g) = self.managing.as_mut().filter(|g| g.epoch == epoch) else {
                    match m {
                        Net::Ask { .. } if epoch >= cur && !self.retiring => self.early.push(Env { pool, epoch, from, m }),
                        Net::Cancel { ask } => self.early.retain(|e| e.from != from || !matches!(e.m, Net::Ask { ask: a, .. } if a == ask)),
                        _ => {}
                    }
                    return;
                };
                let sends = g.on(now, from, m);
                for (node, m) in sends {
                    self.send(node, epoch, m);
                }
            }
            // From a manager that's been replaced: ignore it.
            Net::Start { .. } | Net::Grant { .. } | Net::Fail { .. } if epoch < cur || self.retiring => {}
            Net::Start { ask, member, lease } => {
                if !self.asks.contains_key(&ask) {
                    return self.send(from, epoch, Net::Gone { member });
                }
                let key = (epoch, member);
                let (tx, jobs) = channel();
                let let_go: Arc<AtomicBool> = Arc::default();
                self.members.insert(key, Mine { tx, busy: true, resetting: false, kept: true, free_since: Instant::now(), recalled: false, held: false, let_go: let_go.clone() });
                self.starting.insert(key, (ask, lease));
                let (to, me, lease_ms, retries, work) = (self.to.clone(), self.tx.clone(), self.cfg.lease_ms, self.cfg.retries, self.work.clone());
                let egress = self.fleet.as_ref().map(|f| f.egress.clone());
                std::thread::Builder::new()
                    .name("pg-conn".into())
                    .stack_size(pgstmt::STACK)
                    .spawn(move || {
                        // A panic on what a server said: the member is gone,
                        // not its place in the pool.
                        let tell = me.clone();
                        let run = std::panic::AssertUnwindSafe(move || run_member(key, to, egress, retries, lease, lease_ms, jobs, me, work, let_go));
                        if std::panic::catch_unwind(run).is_err() {
                            let _ = tell.send(Msg::Gone(key));
                        }
                    })
                    .expect("pg connection thread");
            }
            Net::Grant { ask, asker, member, lease } => match self.members.get_mut(&(epoch, member)) {
                Some(m) => {
                    m.busy = true;
                    m.let_go.store(false, Relaxed);
                    // Granted to an ask of this node's own: it keeps it after.
                    m.kept = asker == self.me;
                    let _ = m.tx.send(Job::Lease(lease));
                    self.send(asker, epoch, Net::Granted { ask, member, lease });
                }
                None => self.send(from, epoch, Net::Gone { member }),
            },
            Net::Fail { ask } => {
                if let Some((reply, ..)) = self.take_ask(&ask) {
                    reply(Err("no database connection free in time".into()));
                }
            }
            Net::Stop { member } => {
                if let Some(m) = self.members.get(&(epoch, member)) {
                    // (A held one is with its source, which is to go.)
                    m.let_go.fetch_or(m.held, Relaxed);
                    let _ = m.tx.send(Job::Stop);
                }
            }
            Net::Recall { member } => {
                let Some(m) = self.members.get_mut(&(epoch, member)) else { return };
                m.recalled = true;
                if m.held {
                    return;
                }
                // Taking from the line: it stops after this statement.
                m.let_go.store(true, Relaxed);
                self.work.wake();
                // Free here now: back it goes. Busy: when its lease is done.
                if m.kept && !m.busy && !m.resetting {
                    m.kept = false;
                    self.to_mgr(epoch, Net::Free { member });
                }
            }
            Net::Granted { ask, member, lease } => {
                let key = (epoch, member);
                let Some((reply, ..)) = self.take_ask(&ask) else {
                    // Its asker gave up (or got another): hand it back.
                    return self.send(from, epoch, Net::Release { member, lease });
                };
                let to = if from == self.me {
                    match self.members.get(&key) {
                        Some(m) => To::Here(m.tx.clone()),
                        None => return reply(Err("the database session was lost".into())),
                    }
                } else {
                    To::There { agent: self.tx.clone(), node: from, key }
                };
                reply(Ok(Lease { id: lease, to, session_idle: self.session_idle() }));
            }
            Net::Query { member, lease, id, req, release } => {
                let answer = self.answer_to(from, epoch, id);
                match self.members.get(&(epoch, member)) {
                    Some(m) => {
                        if let Err(std::sync::mpsc::SendError(Job::Query { reply, .. })) = m.tx.send(Job::Query { lease, req: from_wire(req), reply: answer, release }) {
                            reply(lost());
                        }
                    }
                    None => answer(lost()),
                }
            }
            Net::Answer { id, body } => {
                if let Some((reply, _)) = self.queries.remove(&id) {
                    reply(from_wire(body));
                }
            }
            Net::Release { member, lease } => {
                if let Some(m) = self.members.get(&(epoch, member)) {
                    let _ = m.tx.send(Job::Release(lease));
                }
            }
            Net::Close { member, lease } => {
                if let Some(m) = self.members.get(&(epoch, member)) {
                    let _ = m.tx.send(Job::StopOn(lease));
                }
            }
        }
    }

    /// Serve this node's asks from the members it keeps, and send the rest
    /// to the manager, but for those a kept member about to be free will
    /// serve (a reset beats a connect).
    fn top_up(&mut self) {
        let Some((_, epoch)) = self.mgr else { return };
        self.want_pullers();
        let ready = |m: &Mine| m.kept && !m.recalled && !m.busy && !m.resetting;
        while !self.asks.is_empty() {
            // The one freed last: its reset goes out with this statement, and
            // its statements are the warmest.
            let Some(key) = self.members.iter().filter(|(k, m)| k.0 == epoch && ready(m)).max_by_key(|(_, m)| m.free_since).map(|(k, _)| *k) else { break };
            self.lend(key);
        }
        // Sessions still waiting for a whole connection: let that many
        // pullers go after their statement (they'd never stop otherwise).
        self.work.set_yield(self.asks.len() - self.pull_asks.len());
        let soon = self.members.iter().filter(|(k, m)| k.0 == epoch && m.kept && !m.recalled && m.resetting).count();
        let room = AT_MANAGER.saturating_sub(self.asks.len() - self.unsent);
        if self.unsent <= soon || room == 0 {
            return;
        }
        let unsent: Vec<u64> = self.asks.iter().filter(|(_, a)| !a.2).map(|(&k, _)| k).skip(soon).take(room).collect();
        let near = self.near();
        for ask in unsent {
            self.asks.get_mut(&ask).unwrap().2 = true;
            self.unsent -= 1;
            self.to_mgr(epoch, Net::Ask { ask, near: near.clone() });
        }
    }

    /// Statements in line that have waited `LATE`, with every member busy.
    fn late(&self) -> usize {
        self.work.late(Instant::now() + Duration::from_millis(self.cfg.wait_ms) - LATE, self.cfg.max)
    }

    /// Members to take from the line: one per statement waiting, up to the
    /// pool's max, counting those pulling or asked for already. One that's
    /// late has waited for those pulling, so only those asked for count. Each
    /// is an ask like a session's (local, from the manager, or another
    /// node's).
    fn want_pullers(&mut self) {
        if self.retiring {
            return;
        }
        let (waiting, pulling, asked) = self.work.look();
        let late = self.late().min(self.cfg.max.saturating_sub(pulling));
        let n = waiting.min(self.cfg.max).saturating_sub(pulling).max(late).saturating_sub(asked);
        self.work.asked(n);
        for _ in 0..n {
            self.next_ask += 1;
            let ask = self.next_ask;
            let work = self.work.clone();
            let reply: LeaseReply = Box::new(move |l| match l {
                Ok(l) => match &l.to {
                    // A member here takes from the line until it's empty.
                    To::Here(m) => {
                        work.add_puller();
                        work.asked_done();
                        if m.send(Job::Pull(l.id)).is_err() {
                            work.stop_pulling();
                        }
                    }
                    // One on another node runs one statement, over the wire.
                    To::There { .. } => {
                        work.asked_done();
                        match work.take() {
                            Some((req, reply)) => l.run(req, reply, true),
                            None => l.release(),
                        }
                    }
                },
                // Its statements wait for their own deadline (or the next).
                Err(_) => work.asked_done(),
            });
            self.asks.insert(ask, (reply, Instant::now() + Duration::from_millis(self.cfg.wait_ms + 1000), false));
            self.pull_asks.insert(ask);
            self.unsent += 1;
        }
    }

    /// An ask leaves `asks` (answered, failed, or lent to): only through here.
    fn take_ask(&mut self, ask: &u64) -> Option<(LeaseReply, Instant, bool)> {
        self.pull_asks.remove(ask);
        let a = self.asks.remove(ask)?;
        if !a.2 {
            self.unsent -= 1;
        }
        Some(a)
    }

    /// Lend kept member `key` to this node's oldest ask, with no word to the
    /// manager (but to drop that ask, if it had it).
    /// A session's ask before the line's: the line has other members.
    fn lend(&mut self, key: Key) {
        let Some(ask) = self.asks.keys().find(|a| !self.pull_asks.contains(a)).or_else(|| self.asks.keys().next()).copied() else { return };
        let (reply, _, sent) = self.take_ask(&ask).unwrap();
        self.next_lease += 1;
        let lease = self.next_lease;
        let m = self.members.get_mut(&key).unwrap();
        m.busy = true;
        m.let_go.store(false, Relaxed);
        let tx = m.tx.clone();
        let _ = tx.send(Job::Lease(lease));
        if sent {
            self.to_mgr(key.0, Net::Cancel { ask });
        }
        reply(Ok(Lease { id: lease, to: To::Here(tx), session_idle: self.session_idle() }));
    }

    /// Where a member's answer to another node's call goes: back over the
    /// wire, from the member's own thread.
    fn answer_to(&self, to: u32, epoch: u32, id: u64) -> Reply {
        let (wire, pool, me) = (self.fleet.as_ref().map(|f| f.wire.clone()), self.cfg.name.clone(), self.me);
        Box::new(move |b| {
            let env = Env { pool, epoch, from: me, m: Net::Answer { id, body: to_wire(&b) } };
            if let Some(w) = wire {
                w.push(to, Frame::Pool { body: serde_json::to_vec(&env).unwrap() });
            }
        })
    }

    fn tick(&mut self) {
        let t = Instant::now();
        // The second past `wait_ms` is for the manager's word on a sent ask;
        // one still here (`AT_MANAGER`) fails at `wait_ms`, as it would there.
        let late: Vec<u64> = self.asks.iter().filter(|(_, (_, d, sent))| t + if *sent { Duration::ZERO } else { Duration::from_secs(1) } >= *d).map(|(&a, _)| a).collect();
        for a in late {
            let (reply, _, sent) = self.take_ask(&a).unwrap();
            if sent {
                if let Some(e) = self.mgr.map(|g| g.1) {
                    self.to_mgr(e, Net::Cancel { ask: a });
                }
            }
            reply(Err("no database connection free in time".into()));
        }
        for (_, reply) in self.work.expired(t) {
            reply(json!({ "error": "no database connection free in time" }).to_string().into_bytes());
        }
        let late: Vec<u64> = self.queries.iter().filter(|(_, (_, d))| t >= *d).map(|(&q, _)| q).collect();
        for q in late {
            let (reply, _) = self.queries.remove(&q).unwrap();
            reply(lost());
        }
        if let Some(f) = self.fleet.clone() {
            self.watch(&f);
        }
        // Kept and unused for a while: back to the pool, for other nodes.
        let back: Vec<Key> = self.members.iter().filter(|(_, m)| m.kept && !m.busy && !m.resetting && m.free_since.elapsed() >= KEEP).map(|(k, _)| *k).collect();
        for key in back {
            self.members.get_mut(&key).unwrap().kept = false;
            self.to_mgr(key.0, Net::Free { member: key.1 });
        }
        self.top_up();
        let now = self.now();
        if let Some(g) = &mut self.managing {
            let (epoch, outs) = (g.epoch, g.core.tick(now));
            let me = self.me;
            let sends = g.outs(outs, me);
            for (node, m) in sends {
                self.send(node, epoch, m);
            }
        }
        // The books catch up with lost messages: once a second, tell the
        // manager what this node's members are doing.
        if self.last_report.elapsed() >= Duration::from_secs(1) {
            self.last_report = Instant::now();
            if let Some((node, e)) = self.mgr {
                let members = self.members.iter().filter(|(k, _)| k.0 == e).map(|(k, m)| (k.1, m.busy || m.kept)).collect();
                self.send(node, e, Net::Report { members });
                for member in self.members.iter().filter(|(k, m)| k.0 == e && m.held).map(|(k, _)| k.1).collect::<Vec<_>>() {
                    self.send(node, e, Net::Held { member });
                }
            }
        }
    }

    /// The manager's: a node not heard from for a lease has no members now.
    fn give_up(&mut self, f: &PoolFleet) {
        let (me, now) = (self.me, self.now());
        let Some(g) = &mut self.managing else { return };
        // (One node each time: the next tick has the next.)
        let gone = {
            let heard = f.heard.lock().unwrap();
            g.nodes.values().copied().find(|n| *n != me && heard.get(n).is_some_and(|(_, t)| t.elapsed() >= Duration::from_millis(f.lease_ms)))
        };
        let Some(n) = gone else { return };
        g.nodes.retain(|_, x| *x != n);
        let outs = g.core.lost(now, n as u64);
        let (epoch, sends) = (g.epoch, g.outs(outs, me));
        for (node, m) in sends {
            self.send(node, epoch, m);
        }
    }

    /// Who manages the pool, from the catalog; take over if needed.
    fn watch(&mut self, f: &PoolFleet) {
        let key = cat_key(&self.cfg.name);
        // ponytail: a copy of the whole catalog per pool per tick; a cheaper
        // look-up if catalogs get big.
        let cur = f.cat.now().0.apps.get(&key).and_then(|v| manager_of(v));
        if cur != self.mgr {
            self.mgr = cur;
            // A new manager: members of older ones finish their lease (or
            // stop now), and every ask goes to the new one.
            let stop_now = self.cfg.on_manager_loss_stop;
            for (k, m) in &self.members {
                let older = cur.is_some_and(|g| k.0 < g.1);
                if older {
                    m.let_go.store(true, Relaxed);
                    self.work.wake();
                }
                if self.retiring || older && (stop_now || !m.busy) {
                    let _ = m.tx.send(Job::Stop);
                }
            }
            for a in self.asks.values_mut() {
                a.2 = false;
            }
            self.unsent = self.asks.len();
            self.top_up();
        }
        match cur {
            Some((n, e)) if n == self.me && self.claimed.contains(&e) && !self.retiring => {
                if self.managing.as_ref().map(|g| g.epoch) != Some(e) {
                    self.managing = Some(Manager::new(e, &self.cfg));
                }
                self.local.extend(std::mem::take(&mut self.early));
            }
            _ => self.managing = None,
        }
        // Those of an older manager's: their nodes ask the new one.
        self.early.retain(|a| cur.is_none_or(|g| a.epoch >= g.1));
        self.give_up(f);
        // Take over: none yet, ours from an earlier process, or one not
        // heard from for a lease. Only with something to do.
        let quiet = |n: u32| f.heard.lock().unwrap().get(&n).map_or(self.t0.elapsed(), |(_, t)| t.elapsed());
        let dead = match cur {
            None => true,
            Some((n, e)) if n == self.me => !self.claimed.contains(&e),
            Some((n, _)) => quiet(n) >= Duration::from_millis(f.lease_ms),
        };
        let busy = !self.asks.is_empty() || !self.early.is_empty() || !self.members.is_empty() || self.work.look().0 > 0;
        if dead && busy && !self.claiming && !self.retiring {
            self.claiming = true;
            let e = cur.map_or(1, |g| g.1 + 1);
            let (cat, tx, me) = (f.cat.clone(), self.tx.clone(), self.me);
            std::thread::spawn(move || {
                let ok = cat.submit(&key, json!({ "node": me, "epoch": e }).to_string().into_bytes()).is_ok();
                let _ = tx.send(Msg::Claimed(e, ok));
            });
        }
    }
}

/// After a lease, how long the reset may wait to go out with the next
/// holder's first statement (one round trip, not two). Quiet past this, it
/// goes alone, so nothing the last holder left (a transaction, a lock) is
/// held much longer than its lease.
const DEFER: Duration = Duration::from_millis(2);

/// A connection, its I/O running on `rt`. `sslmode=require` in the URL:
/// TLS, and the server's certificate checked as `tls` says (stricter than
/// libpq's require, which doesn't check). Otherwise plain, as libpq's prefer
/// falls back to.
pub fn connect(rt: &tokio::runtime::Runtime, pg: &Config, tls: &Arc<rustls::ClientConfig>) -> Result<(tokio_postgres::Client, Notes), tokio_postgres::Error> {
    use tokio_postgres::config::{Host, SslMode, SslNegotiation};
    let (notes, heard) = Notes::new();
    // (A Unix socket is this machine's own database, and the client takes
    // nothing of ours in between there.)
    if pg.get_hosts().iter().any(|h| matches!(h, Host::Unix(_))) {
        let (c, conn) = rt.block_on(pg.connect(NoTls))?;
        rt.spawn(heard.all(conn));
        return Ok((c, notes));
    }
    let mut pg = pg.clone();
    let tls = matches!(pg.get_ssl_mode(), SslMode::Require).then(|| tokio_postgres_rustls::MakeRustlsConnect::new((**tls).clone()));
    if tls.is_none() {
        // The client lets nothing but TLS between it and its socket. So it's
        // told there is some, with no word to the server first: `Wired` then
        // hands it the socket as it is.
        pg.ssl_mode(SslMode::Require).ssl_negotiation(SslNegotiation::Direct);
        if pg.get_hosts().is_empty() {
            // (It wants a name for that.)
            for ip in pg.get_hostaddrs().to_vec() {
                pg.host(ip.to_string());
            }
        }
    }
    let (c, conn) = rt.block_on(pg.connect(Wires { tls, over: notes.over.clone() }))?;
    rt.spawn(heard.all(conn));
    Ok((c, notes))
}

/// The longest message a server may send: a whole answer, and room to spare.
/// The client keeps all of one (they go to 2 GB) before anyone here sees any
/// of it, and the server is whoever a tenant's URL names.
const MAX_MESSAGE: usize = pgstmt::MAX_ANSWER + (1 << 20);

type Rustls = tokio_postgres_rustls::MakeRustlsConnect;
type Tls = <Rustls as MakeTlsConnect<Socket>>::Stream;

/// Connects as `tls` says, or plainly, with `Wired` around it.
struct Wires {
    tls: Option<Rustls>,
    over: Arc<AtomicBool>,
}

struct Wire {
    tls: Option<<Rustls as MakeTlsConnect<Socket>>::TlsConnect>,
    over: Arc<AtomicBool>,
}

/// A server's connection, whose messages are measured as they come: past
/// `MAX_MESSAGE` it breaks (`over`).
struct Wired {
    s: Plain,
    /// The next message's kind and length, as much of it as is here.
    head: [u8; 5],
    have: usize,
    /// What's still to come of this one.
    left: usize,
    over: Arc<AtomicBool>,
}

enum Plain {
    Tcp(Socket),
    Tls(Box<Tls>),
    #[cfg(test)]
    None,
}

type Boxed = Box<dyn std::error::Error + Send + Sync>;

impl MakeTlsConnect<Socket> for Wires {
    type Stream = Wired;
    type TlsConnect = Wire;
    type Error = Boxed;
    fn make_tls_connect(&mut self, name: &str) -> Result<Wire, Boxed> {
        let tls = self.tls.as_mut().map(|t| MakeTlsConnect::<Socket>::make_tls_connect(t, name)).transpose()?;
        Ok(Wire { tls, over: self.over.clone() })
    }
}

impl TlsConnect<Socket> for Wire {
    type Stream = Wired;
    type Error = Boxed;
    type Future = Pin<Box<dyn Future<Output = Result<Wired, Boxed>> + Send>>;
    fn connect(self, s: Socket) -> Self::Future {
        Box::pin(async move {
            let s = match self.tls {
                Some(t) => Plain::Tls(Box::new(t.connect(s).await?)),
                None => Plain::Tcp(s),
            };
            Ok(Wired { s, head: [0; 5], have: 0, left: 0, over: self.over })
        })
    }
}

impl TlsStream for Wired {
    fn channel_binding(&self) -> ChannelBinding {
        match &self.s {
            Plain::Tcp(_) => ChannelBinding::none(),
            Plain::Tls(t) => t.channel_binding(),
            #[cfg(test)]
            Plain::None => unreachable!(),
        }
    }
}

impl Wired {
    /// `b` came next. False: a message in it is too long.
    fn fits(&mut self, mut b: &[u8]) -> bool {
        while !b.is_empty() {
            let of = if self.left > 0 { self.left } else { 5 - self.have }.min(b.len());
            if self.left > 0 {
                self.left -= of;
            } else {
                self.head[self.have..][..of].copy_from_slice(&b[..of]);
                self.have += of;
                if self.have == 5 {
                    // (Its length counts itself. One under that is the client's
                    // to refuse.)
                    let n = u32::from_be_bytes(self.head[1..].try_into().unwrap()) as usize;
                    if n > MAX_MESSAGE {
                        return false;
                    }
                    (self.have, self.left) = (0, n.saturating_sub(4));
                }
            }
            b = &b[of..];
        }
        true
    }

    fn inner(self: Pin<&mut Self>) -> Pin<&mut (dyn Both + Send)> {
        match &mut self.get_mut().s {
            Plain::Tcp(s) => Pin::new(s),
            Plain::Tls(s) => Pin::new(&mut **s),
            #[cfg(test)]
            Plain::None => unreachable!(),
        }
    }
}

trait Both: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Both for T {}

impl AsyncRead for Wired {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let was = buf.filled().len();
        std::task::ready!(self.as_mut().inner().poll_read(cx, buf))?;
        if self.fits(&buf.filled()[was..]) {
            return Poll::Ready(Ok(()));
        }
        self.over.store(true, Relaxed);
        Poll::Ready(Err(std::io::Error::other("a message too long")))
    }
}

impl AsyncWrite for Wired {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<std::io::Result<usize>> {
        self.inner().poll_write(cx, b)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner().poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.inner().poll_shutdown(cx)
    }
}

/// Why it didn't connect, for the node's log: on its own, the client says only
/// what it was doing ("error performing TLS handshake").
fn why(e: &tokio_postgres::Error) -> String {
    std::error::Error::source(e).map_or_else(|| e.to_string(), |s| format!("{e}: {s}"))
}

/// What a pool's members connect to: Postgres here, Redis in `redis.rs`.
#[derive(Clone)]
enum Target {
    Pg(Box<Config>, Arc<rustls::ClientConfig>),
    Redis(crate::redis::Target, crate::redis::Times),
}

/// A member's connection.
pub enum Link {
    Pg(PgLink),
    Redis(Box<crate::redis::Conn>),
}

pub struct PgLink {
    rt: tokio::runtime::Runtime,
    client: tokio_postgres::Client,
    stmts: Stmts,
    broken: bool,
    notes: Notes,
}

/// What a server says on its own (`NOTIFY`): kept only once a source listens
/// (`on`), this many at most.
const MAX_NOTES: usize = 100;
/// Postgres's own limit on one is under 8,000 bytes.
const MAX_NOTE: usize = 8 << 10;

pub struct Notes {
    rx: tokio::sync::mpsc::Receiver<(String, String)>,
    on: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    /// The connection broke because the server began a message too long to
    /// take (`Wired`).
    over: Arc<AtomicBool>,
}

struct Heard {
    tx: tokio::sync::mpsc::Sender<(String, String)>,
    on: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl Notes {
    fn new() -> (Notes, Heard) {
        let (tx, rx) = tokio::sync::mpsc::channel(MAX_NOTES);
        let (on, dropped) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        (Notes { rx, on: on.clone(), dropped: dropped.clone(), over: Arc::default() }, Heard { tx, on, dropped })
    }
}

impl Heard {
    /// Run the connection to its end.
    async fn all<S, T>(self, mut conn: tokio_postgres::Connection<S, T>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
        T: AsyncRead + AsyncWrite + Unpin,
    {
        while let Some(Ok(m)) = std::future::poll_fn(|cx| conn.poll_message(cx)).await {
            self.take(m);
        }
    }

    fn take(&self, m: tokio_postgres::AsyncMessage) {
        if let tokio_postgres::AsyncMessage::Notification(n) = m {
            if self.on.load(Relaxed) && (n.channel().len() + n.payload().len() > MAX_NOTE || self.tx.try_send((n.channel().into(), n.payload().into())).is_err()) {
                self.dropped.store(true, Relaxed);
            }
        }
    }
}

/// A source's (`source.rs`).
impl PgLink {
    /// Run `sql` (its `LISTEN`s; or nothing, to see that the server's
    /// there), and keep what it says from here on.
    pub fn listen(&mut self, sql: &str, within: Duration) -> Result<(), String> {
        self.notes.on.store(true, Relaxed);
        let r = self.rt.block_on(async { tokio::time::timeout(within, self.client.batch_execute(sql)).await });
        match r {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.as_db_error().map_or_else(|| e.to_string(), |d| d.message().to_string())),
            Err(_) => Err("Postgres took too long".into()),
        }
    }

    /// The next notification, if one comes within `wait`: (channel, payload).
    pub fn note(&mut self, wait: Duration) -> Result<Option<(String, String)>, String> {
        match self.rt.block_on(async { tokio::time::timeout(wait, self.notes.rx.recv()).await }) {
            Ok(Some(n)) => Ok(Some(n)),
            Ok(None) => Err("Postgres closed the connection".into()),
            Err(_) => Ok(None),
        }
    }

    /// Were there more than could be kept, since it was last asked?
    pub fn dropped(&self) -> bool {
        self.notes.dropped.swap(false, Relaxed)
    }
}

impl Target {
    /// `egress`: in a fleet, only where the operator allows. The error: is
    /// it that the database has all the clients it takes?
    fn open(&self, egress: Option<Egress>, retries: u32) -> Result<Link, bool> {
        let mut tries = 0;
        // A failed connect is tried again, 100 ms then doubling, `retries`
        // times. "Too many clients" isn't: the pool puts the ask back in line.
        let mut again = |full: bool, what: &str, why: String| {
            if !full && tries < retries {
                std::thread::sleep(Duration::from_millis(100 << tries));
                tries += 1;
                return true;
            }
            if !full {
                // (Some of it is the server's own words.)
                eprintln!("combd     {what}: can't connect: {}", crate::applog::brief(&why));
            }
            false
        };
        match self {
            Target::Redis(to, times) => loop {
                match crate::redis::Conn::open(to, egress.clone(), *times) {
                    Ok(c) => return Ok(Link::Redis(Box::new(c))),
                    Err(e) => {
                        if !again(e.full, "redis", e.why) {
                            return Err(e.full);
                        }
                    }
                }
            },
            Target::Pg(pg, tls) => {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| false)?;
                let pg = egress.map_or_else(|| no_metadata(pg), |e| e.pin(pg)).map_err(|e| {
                    eprintln!("combd     postgres: won't connect: {e}");
                    false
                })?;
                loop {
                    match connect(&rt, &pg, tls) {
                        Ok((client, notes)) => return Ok(Link::Pg(PgLink { rt, client, stmts: Stmts::default(), broken: false, notes })),
                        Err(e) => {
                            let full = e.code() == Some(&SqlState::TOO_MANY_CONNECTIONS);
                            if !again(full, "postgres", why(&e)) {
                                return Err(full);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Link {
    /// Its session, transaction, and locks are gone.
    fn broken(&self) -> bool {
        match self {
            // (Or it's in the middle of a result nobody will read.)
            Link::Pg(p) => p.broken || p.stmts.busy(),
            Link::Redis(c) => c.broken,
        }
    }

    /// As new, for the next holder. False: it's broken.
    fn reset(&mut self) -> bool {
        match self {
            Link::Pg(p) => {
                p.stmts.reset();
                p.broken |= p.rt.block_on(p.client.batch_execute(RESET)).is_err();
                !p.broken
            }
            Link::Redis(c) => c.reset(),
        }
    }

    /// One statement (or a batch of Redis commands): its answer, as the
    /// caller gets it. `dirty`: the last holder's session is reset first.
    /// `leased`: the caller has the connection to itself.
    fn exec(&mut self, req: &[u8], dirty: bool, leased: bool) -> Vec<u8> {
        let p = match self {
            Link::Redis(c) => {
                if dirty {
                    c.reset();
                }
                return c.exec(req, leased);
            }
            Link::Pg(p) => p,
        };
        if p.broken {
            return pgstmt::refuse(req, LOST);
        }
        let answer = if dirty {
            // The reset, then the statement, sent back to back: the
            // server runs them in order, so it starts clean.
            p.stmts.reset();
            let (r, a) = p.rt.block_on(in_order(p.client.batch_execute(RESET), run(&p.client, &mut p.stmts, req, leased)));
            if r.is_err() {
                p.broken = true;
                pgstmt::refuse(req, LOST)
            } else {
                a
            }
        } else {
            p.rt.block_on(run(&p.client, &mut p.stmts, req, leased))
        };
        p.broken |= p.client.is_closed() || p.stmts.lost;
        // (All the client knows is that the connection closed.)
        if p.notes.over.load(Relaxed) { pgstmt::refuse(req, pgstmt::TOO_LARGE) } else { answer }
    }
}

/// One member: a connection on its own thread, leased to one holder at a
/// time, from its first lease (the ask it started for).
#[allow(clippy::too_many_arguments)]
fn run_member(id: Key, to: Target, egress: Option<Egress>, retries: u32, first: u64, lease_ms: u64, jobs: Receiver<Job>, pool: Sender<Msg>, work: Arc<Work<Item>>, let_go: Arc<AtomicBool>) {
    // A broken connection serves out its lease with errors, then the member
    // stops.
    let mut link = match to.open(egress, retries) {
        Ok(l) => l,
        Err(full) => return drop(pool.send(Msg::Started(id, Err(full)))),
    };
    let mut lease = Some((first, Instant::now() + Duration::from_millis(lease_ms)));
    let _ = pool.send(Msg::Started(id, Ok(())));
    // The last holder's session still needs its reset, by this time.
    let mut dirty: Option<Instant> = None;
    // A lease is over: the member is free at once, and its reset waits a
    // moment for the next holder's first statement.
    // A session's end resets the connection; a pooled statement's doesn't
    // (`reset`: see the top of this file).
    let end_lease = |lease: &mut Option<(u64, Instant)>, dirty: &mut Option<Instant>, broken: bool, reset: bool| -> bool {
        *lease = None;
        if broken {
            return false;
        }
        if reset {
            *dirty = Some(Instant::now() + DEFER);
        }
        let _ = pool.send(Msg::Free(id));
        true
    };
    loop {
        let wake = [lease.map(|l| l.1), dirty].into_iter().flatten().min();
        let job = match wake {
            Some(t) => match jobs.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Ok(j) => Some(j),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match jobs.recv() {
                Ok(j) => Some(j),
                Err(_) => break,
            },
        };
        // No statement came: reset alone.
        if dirty.is_some_and(|t| Instant::now() >= t) {
            if !link.reset() {
                break;
            }
            dirty = None;
        }
        // Past its time: take it back.
        if lease.is_some_and(|(_, until)| Instant::now() >= until) && !end_lease(&mut lease, &mut dirty, link.broken(), true) {
            break;
        }
        match job {
            None => {}
            Some(Job::Lease(l)) => lease = Some((l, Instant::now() + Duration::from_millis(lease_ms))),
            Some(Job::Query { lease: l, req, reply, release }) => {
                if lease.map(|x| x.0) != Some(l) {
                    reply(json!({ "error": "the database lease ran out or was released" }).to_string().into_bytes());
                    continue;
                }
                reply(link.exec(&req, dirty.take().is_some(), !release));
                if release && !end_lease(&mut lease, &mut dirty, link.broken(), false) {
                    break;
                }
            }
            // Pooled statements from the line, one after another, with no
            // word to anyone between them (and no reset: see the top).
            Some(Job::Pull(l)) => {
                // Not this lease (it ran out): no pulling, and the lease it
                // has now isn't this one's to end.
                if lease.map(|x| x.0) != Some(l) {
                    work.stop_pulling();
                    continue;
                }
                // A session's reset first: waiting on the line, nothing would
                // send it (its locks would be held as long as it waits).
                if dirty.take().is_some() {
                    link.reset();
                }
                // An empty line: it waits for the next (a push wakes it), as
                // long as a free member is kept here otherwise.
                loop {
                    if link.broken() {
                        work.stop_pulling();
                        break;
                    }
                    let Some((req, reply)) = work.pull_wait(KEEP, &let_go) else { break };
                    reply(link.exec(&req, dirty.take().is_some(), false));
                }
                if !end_lease(&mut lease, &mut dirty, link.broken(), false) {
                    break;
                }
            }
            Some(Job::Release(l)) => {
                if lease.map(|x| x.0) == Some(l) && !end_lease(&mut lease, &mut dirty, link.broken(), true) {
                    break;
                }
            }
            // A source's, until it's done or told to go; the connection isn't
            // one for the next holder after that.
            Some(Job::Hold(l, f)) => {
                if lease.map(|x| x.0) != Some(l) {
                    f(Err("the pool's lease ran out".into()), &let_go);
                    continue;
                }
                let _ = pool.send(Msg::Held(id));
                let clean = dirty.take().is_none() || link.reset();
                f(if clean { Ok(&mut link) } else { Err("the pool's connection was lost".into()) }, &let_go);
                break;
            }
            Some(Job::StopOn(l)) if lease.map(|x| x.0) != Some(l) => {}
            Some(Job::Stop | Job::StopOn(_)) => break,
        }
    }
    let _ = pool.send(Msg::Gone(id));
}

/// Run two futures at once, polling `a` first each time, so whatever `a`
/// sends goes out before `b`'s (the client sends in the order it's asked).
pub async fn in_order<A: std::future::Future, B: std::future::Future>(a: A, b: B) -> (A::Output, B::Output) {
    use std::task::Poll;
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                ra = Some(v);
            }
        }
        if rb.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                rb = Some(v);
            }
        }
        if ra.is_some() && rb.is_some() {
            Poll::Ready((ra.take().unwrap(), rb.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tls_tests {
    use super::*;
    use combd_sdk::pg::host;

    /// On a machine of Google's, a pool can't reach its metadata server by the
    /// names that lead there, though the owner's list has everything in it.
    /// (`on_googles_machine_an_app_cant_ask_for_its_token` shows that it's there.)
    #[test]
    #[ignore = "needs a machine on Google"]
    fn on_googles_machine_a_pool_cant_reach_its_metadata() {
        let wide = Egress::parse("0.0.0.0/0, ::/0, 169.254.169.254/32");
        for host in ["169.254.169.254", "metadata.google.internal", "metadata"] {
            let named: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&(host, 80)).expect(host).collect();
            assert!(named.iter().any(|a| crate::fetch::metadata(a.ip())), "{host}: {named:?}");
            let pg = format!("postgres://u@{host}:80/db").parse::<Config>().unwrap();
            assert!(wide.pin(&pg).is_err() && no_metadata(&pg).is_err(), "{host}");
            let to = crate::redis::Target::parse(&format!("redis://{host}:80")).unwrap();
            for e in [None, Some(wide.clone())] {
                let times = crate::redis::Times { connect: Duration::from_secs(1), request: Duration::from_secs(1) };
                let why = crate::redis::Conn::open(&to, e, times).err().expect(host).why;
                assert!(why.contains("isn't allowed"), "{host}: {why}");
            }
            println!("{host}: refused");
        }
    }

    /// A fleet's pools reach public and private networks, and loopback
    /// only where the operator lists it, never link-local or a metadata
    /// service (not even dressed as IPv6), and connect to the address they
    /// checked.
    #[test]
    fn a_fleet_pool_connects_only_where_allowed() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        let none = Egress::default();
        for s in ["127.0.0.1", "127.9.9.9", "169.254.169.254", "100.100.100.200", "0.0.0.0", "255.255.255.255", "::1", "::", "fe80::1", "fd00:ec2::254", "::ffff:169.254.169.254", "64:ff9b::a9fe:a9fe", "::ffff:127.0.0.1"] {
            assert!(!none.allows(ip(s)), "{s}");
        }
        for s in ["8.8.8.8", "10.1.2.3", "172.16.0.1", "192.168.1.1", "100.64.0.1", "::ffff:10.0.0.1", "fd00::1", "2606:4700::1111"] {
            assert!(none.allows(ip(s)), "{s}");
        }
        // This machine's own address, whatever it is (none sent: UDP).
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        if let Ok(me) = s.connect("192.0.2.1:9").and_then(|()| s.local_addr()) {
            assert!(!none.allows(me.ip()), "{me}");
            assert!(Egress::parse(&format!("{}/32", me.ip())).allows(me.ip()));
        }
        let lan = Egress::parse("127.0.0.1/32, junk, 1.2.3.4/40");
        assert_eq!(lan.0.len(), 1, "bad entries left out");
        for (s, ok) in [("127.0.0.1", true), ("::ffff:127.0.0.1", true), ("127.0.0.2", false), ("169.254.169.254", false)] {
            assert_eq!(lan.allows(ip(s)), ok, "{s}");
        }
        // Lists that have a cloud's metadata service in them open the rest.
        let wide = Egress::parse("0.0.0.0/0, ::/0, 169.254.169.254/32, fd20:ce::254/128");
        for s in crate::fetch::tests::METADATA {
            assert!(!none.allows(ip(s)) && !wide.allows(ip(s)), "{s}");
            let (host, url) = (if s.contains(':') { format!("[{s}]") } else { s.to_string() }, |h: &str| format!("postgres://u@{h}/db").parse::<Config>());
            // (Postgres's URLs have no address in brackets: `hostaddr` has it.)
            let pg = if s.contains(':') { format!("host=x hostaddr={s} user=u").parse() } else { url(&host) }.unwrap();
            assert!(wide.pin(&pg).is_err() && no_metadata(&pg).is_err(), "{s}");
            let to = crate::redis::Target::parse(&format!("redis://{host}:6379")).unwrap();
            let times = crate::redis::Times { connect: Duration::from_millis(50), request: Duration::from_millis(50) };
            for e in [None, Some(wide.clone())] {
                assert!(crate::redis::Conn::open(&to, e, times).err().unwrap().why.contains("isn't allowed"), "{s}");
            }
        }
        for name in ["2852039166", "0xa9fea9fe"] {
            let pg = format!("postgres://u@{name}/db").parse().unwrap();
            assert!(wide.pin(&pg).is_err() && no_metadata(&pg).is_err(), "{name}, as the system reads it");
        }
        for s in ["127.0.0.1", "169.254.1.1", "169.254.169.253", "100.100.100.201", "fe80::1", "fd00:ec2::253", "fd20:ce::1"] {
            assert!(wide.allows(ip(s)), "{s}");
        }
        assert!(no_metadata(&"postgres://u@localhost/db".parse().unwrap()).is_ok() && no_metadata(&"host=/tmp user=u".parse().unwrap()).is_ok());
        // On one node too, before it connects to any of its addresses.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pg = format!("host=a,b hostaddr=127.0.0.1,169.254.169.254 port={} user=u connect_timeout=1", l.local_addr().unwrap().port()).parse().unwrap();
        let came = Arc::new(AtomicBool::new(false));
        let saw = came.clone();
        std::thread::spawn(move || l.incoming().for_each(|_| saw.store(true, Relaxed)));
        assert!(Target::Pg(Box::new(pg), crate::s3::tls_config()).open(None, 0).is_err());
        assert!(!came.load(Relaxed), "nobody connected");
        let pin = |e: &Egress, url: &str| e.pin(&url.parse().unwrap());
        for url in ["postgres://u@localhost/db", "postgres://u@169.254.169.254/db", "postgres://u@db.example.com/db?hostaddr=127.0.0.1", "host=/tmp user=u"] {
            assert!(pin(&none, url).is_err(), "{url}");
        }
        assert_eq!(pin(&lan, "postgres://u@localhost:5433/db").unwrap().get_hostaddrs(), [ip("127.0.0.1")]);
    }

    /// What crosses to another node's connection comes out as it went in,
    /// and a node from before 0.2.1 reads a binary one as a bad request.
    #[test]
    fn a_call_on_another_node_is_what_it_was() {
        for b in [&b"{\"q\":\"SELECT '\xc3\xa9'\"}"[..], b"", b"\x01", b"\x01\x00\xff\x01"] {
            assert_eq!(from_wire(to_wire(b)), b);
            assert!(combd_sdk::pg::host::is(b) == serde_json::from_str::<Json>(&to_wire(b)).is_err_and(|e| e.to_string() == "expected value at line 1 column 1"));
        }
        // (One that lies: an empty request, which is refused.)
        assert_eq!(from_wire("\u{1}!".into()), [1]);
    }

    /// `sslmode=require` means TLS or nothing: against a server without it
    /// (the test Postgres), no connection, not a quiet fall back to plain.
    /// Without it, plain as before. Needs `COMBD_PG_TEST=postgres://...`.
    #[test]
    fn require_means_tls_or_no_connection() {
        let Ok(url) = std::env::var("COMBD_PG_TEST") else {
            eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let sep = if url.contains('?') { '&' } else { '?' };
        assert!(connect(&rt, &url.parse().unwrap(), &crate::s3::tls_config()).is_ok(), "plain");
        let e = connect(&rt, &format!("{url}{sep}sslmode=require").parse().unwrap(), &crate::s3::tls_config()).err().expect("require: no TLS, no connection");
        assert!(e.to_string().to_lowercase().contains("tls"), "{e}");
    }

    /// A session given back in the middle of a result: its connection closes,
    /// and isn't kept busy with rows nobody reads. (`COPY` closes it too.)
    /// A read's rows are in a cursor, so its connection has nothing to read.
    #[test]
    fn half_a_result_ends_the_connection() {
        let Ok(url) = std::env::var("COMBD_PG_TEST") else {
            eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
            return;
        };
        let to = target(&PoolCfg::new("main", &url)).unwrap();
        let rows = "SELECT repeat('x', 100000) FROM generate_series(1, 20)";
        let writes = "WITH a AS (INSERT INTO w SELECT generate_series(1, 200) RETURNING id) SELECT repeat('x', 100000) FROM a";
        for (kind, q, more, broken) in [(host::PAGES, rows, true, false), (host::PAGES, writes, true, true), (host::PAGES, "SELECT 1", false, false), (host::RUN, rows, false, false), (host::RUN, "COPY (SELECT 1) TO STDOUT", false, true)] {
            let Ok(mut link) = to.open(None, 0) else { panic!("no connection") };
            host::told(link.exec(&host::asks(host::RUN, "CREATE TEMP TABLE w (id int)", &[]), false, true)).unwrap();
            let r = host::told(link.exec(&host::asks(kind, q, &[]), false, true));
            assert_eq!((r.is_ok_and(|r| r.more), link.broken()), (more, broken), "{q}");
        }
        // Read to its end, it's kept.
        let Ok(mut link) = to.open(None, 0) else { panic!("no connection") };
        let mut r = host::told(link.exec(&host::asks(host::PAGES, rows, &[]), false, true)).unwrap();
        while r.more {
            r = host::told(link.exec(&host::asks(host::NEXT, "", &[]), false, true)).unwrap();
        }
        assert!(!link.broken() && link.reset());
        // The next holder doesn't get the last one's, reset with its first
        // statement or before.
        for dirty in [true, false] {
            assert!(host::told(link.exec(&host::asks(host::PAGES, rows, &[]), false, true)).unwrap().more);
            assert!(dirty || link.reset());
            assert!(host::told(link.exec(&host::asks(host::NEXT, "", &[]), dirty, true)).is_err());
        }
        // A pooled read far over the limit isn't read to its end.
        let endless = "SELECT repeat('x', 1000000) FROM generate_series(1, 1000000)";
        let e = host::told(link.exec(&host::asks(host::RUN, endless, &[]), false, false)).unwrap_err();
        assert!(e.message == "result too large" && link.broken(), "{e}");
        // One value past the limit leaves the connection as it was, up to
        // where the client would keep too much of it.
        for (mb, message, broken) in [(15, "", false), (16, "result too large", false), (18, "result too large", true)] {
            let Ok(mut link) = to.open(None, 0) else { panic!("no connection") };
            let q = format!("INSERT INTO w VALUES (1) RETURNING repeat('x', {mb} << 20)");
            host::told(link.exec(&host::asks(host::RUN, "CREATE TEMP TABLE w (id int)", &[]), false, true)).unwrap();
            let e = host::told(link.exec(&host::asks(host::RUN, &q, &[]), false, true)).err().map_or(String::new(), |e| e.message);
            assert_eq!((&e[..], link.broken()), (message, broken), "{mb} MB");
        }
    }

    /// However its bytes come: each message is measured by its own header.
    #[test]
    fn a_message_too_long_is_seen_at_its_header() {
        let msg = |n: usize| [&b"D"[..], &(n as u32 + 4).to_be_bytes(), &vec![0xff; n]].concat();
        let fine = [msg(0), msg(1), msg(70_000), msg(3)].concat();
        let long = [&b"D"[..], &(MAX_MESSAGE as u32 + 1).to_be_bytes()].concat();
        let most = [&b"D"[..], &(MAX_MESSAGE as u32).to_be_bytes()].concat();
        for step in [1, 2, 5, 7, 4096, 1 << 20] {
            let new = || Wired { s: Plain::None, head: [0; 5], have: 0, left: 0, over: Arc::default() };
            let mut w = new();
            assert!(fine.chunks(step).all(|b| w.fits(b)) && (w.have, w.left) == (0, 0), "{step}");
            assert!(most.chunks(step).all(|b| w.fits(b)) && w.left == MAX_MESSAGE - 4, "{step}");
            let (mut w, all) = (new(), [&fine[..], &long].concat());
            let took = all.chunks(step).take_while(|b| w.fits(b)).count();
            assert_eq!(took, (all.len() - 1) / step, "{step}: all but the last piece");
        }
    }

    /// A server that says a gigabyte is coming, before the login or after:
    /// the connection breaks at once. And one whose error is a line of ours.
    #[test]
    fn a_server_cant_fill_the_memory() {
        use std::io::{Read, Write};
        let serve = |login: bool| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("postgres://u:p@{}/x", l.local_addr().unwrap());
            let sent = std::thread::spawn(move || {
                let (mut s, _) = l.accept().unwrap();
                let _ = s.read(&mut [0; 1024]);
                if login {
                    s.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").unwrap();
                    let _ = s.read(&mut [0; 1024]);
                }
                let mut n = 0;
                let _ = s.write_all(b"T\x40\0\0\0");
                while n < 1 << 30 && s.write_all(&[0; 65536]).is_ok() {
                    n += 65536;
                }
                n
            });
            (target(&PoolCfg::new("main", &url)).unwrap(), sent)
        };
        let (to, sent) = serve(true);
        let Ok(mut link) = to.open(None, 0) else { panic!("no connection") };
        let e = host::told(link.exec(&host::asks(host::RUN, "SELECT 1", &[]), false, true)).unwrap_err();
        assert!(e.message == "result too large" && link.broken(), "{e}");
        assert!(sent.join().unwrap() < 64 << 20);
        let (to, sent) = serve(false);
        assert!(to.open(None, 0).is_err());
        assert!(sent.join().unwrap() < 64 << 20);
    }

    /// Big requests are held to a total for each app, and give their place
    /// back when they're answered or dropped.
    #[test]
    fn big_requests_have_a_limit() {
        let pools = Pools::start(&PgCfg::default(), None, Arc::default());
        let ask = |app: &str, len| pools.room(|| app.into(), len, Box::new(|_| {}));
        let mut all: Vec<Reply> = (0..6).map(|_| ask("a/b", 10 << 20).unwrap_or_else(|e| panic!("{e}"))).collect();
        assert!(ask("a/b", 10 << 20).is_err() && ask("a/b", BIG - 1).is_ok() && ask("a/c", 10 << 20).is_ok());
        all.pop().unwrap()(vec![]);
        assert!(ask("a/b", 10 << 20).is_ok());
        drop(all);
        // Just under a megabyte each is no way around it.
        let held: Vec<Reply> = (0..200).filter_map(|_| ask("a/b", 1_000_000).ok()).collect();
        assert_eq!(held.len(), MAX_BIG / 1_000_000);
        drop(held);
        assert!(pools.big.lock().unwrap().is_empty());
    }

    /// A pool's `ca` alone vouches for its server: over TLS, whatever its URL
    /// says, and only for the pool that has it.
    #[test]
    fn a_private_ca() {
        use crate::tls::test_ca::Ca;
        use std::io::{Read, Write};
        let (ours, other) = (Ca::new(), Ca::new());
        // As much of Postgres as a connect needs: yes to TLS, then come in.
        let server = |name: &str, ended| {
            let yes = |s: &mut std::net::TcpStream| {
                let mut ask = [0u8; 8];
                s.read_exact(&mut ask).unwrap();
                assert_eq!(ask, [0, 0, 0, 8, 4, 210, 22, 47], "it asked for TLS first");
                s.write_all(b"S").unwrap();
            };
            let come_in = |s: &mut dyn crate::tls::test_ca::Both| {
                let _ = s.read(&mut [0u8; 1024]);
                let _ = s.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I");
                let _ = s.flush();
            };
            ours.serve_after(name, ended, yes, come_in)
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let open = |port: u16, more: &str, ca: Option<&Ca>| {
            let cfg = PoolCfg { ca: ca.map(Ca::pem), ..PoolCfg::new("acme/shop/main", &format!("postgres://u:sekret@localhost:{port}/x{more}")) };
            let Ok(Target::Pg(pg, tls)) = target(&cfg) else { panic!("no target") };
            connect(&rt, &pg, &tls).map(|_| ()).map_err(|e| why(&e))
        };
        let good = server("localhost", false);
        for url in ["?sslmode=require", "", "?sslmode=disable"] {
            assert_eq!(open(good, url, Some(&ours)), Ok(()), "{url}");
        }
        let need = "?sslmode=require";
        for (port, ca, why) in [(good, None, "UnknownIssuer"), (good, Some(&other), "certificate"), (server("db.example.com", false), Some(&ours), "not valid for name"), (server("localhost", true), Some(&ours), "expired")] {
            let e = open(port, need, ca).unwrap_err();
            assert!(e.contains(why) && !e.contains("sekret"), "want {why}: {e}");
        }
        // Another CA is another pool: the old one's connections go.
        let cfg = |ca: &Ca| PoolCfg { ca: Some(ca.pem()), ..PoolCfg::new("main", "postgres://u@h/x") };
        assert!(cfg(&ours) == cfg(&ours) && cfg(&ours) != cfg(&other));
        assert!(target(&PoolCfg { ca: Some("ca.pem".into()), ..PoolCfg::new("main", "postgres://u@h/x") }).is_err());
        // libpq's names for what `require` checks here, and an option that isn't
        // the database's.
        for mode in ["require", "verify-ca", "verify-full"] {
            let Ok(Target::Pg(pg, _)) = target(&PoolCfg::new("main", &format!("postgres://u:sekret@h/x?sslmode={mode}"))) else { panic!("{mode}") };
            assert!(matches!(pg.get_ssl_mode(), tokio_postgres::config::SslMode::Require), "{mode}");
        }
        let e = target(&PoolCfg::new("main", "postgres://u:sekret@h/x?statement-cache-capacity=100")).err().unwrap();
        assert!(e.contains("option") && !e.contains("sekret"), "{e}");
    }
}

#[cfg(test)]
mod agent_tests {
    use super::*;
    use crate::msg::{CellReq, Reply as Answer};
    use crate::own::{PeerCall, PeerRes};

    /// A bucket in memory, and a wire with nobody on it.
    #[derive(Default)]
    struct Mem(Mutex<(HashMap<String, (Vec<u8>, String)>, u64)>);

    impl crate::kv::Store for Mem {
        fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>, String> {
            Ok(self.0.lock().unwrap().0.get(key).cloned())
        }
        fn put(&self, key: &str, v: &[u8], cond: &crate::s3::Cond) -> Result<Result<String, ()>, String> {
            use crate::s3::Cond::*;
            let mut m = self.0.lock().unwrap();
            let now = m.0.get(key).map(|x| x.1.clone());
            if matches!(cond, IfAbsent if now.is_some()) || matches!(cond, IfMatch(e) if now.as_ref() != Some(e)) {
                return Ok(Err(()));
            }
            m.1 += 1;
            let tag = m.1.to_string();
            m.0.insert(key.into(), (v.into(), tag.clone()));
            Ok(Ok(tag))
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().0.remove(key);
            Ok(())
        }
    }

    struct Nobody;

    impl crate::wire::Sink for Nobody {
        fn forward(&self, _: usize, _: u64, _: String, _: CellReq, _: Option<u32>) {}
        fn reply(&self, _: usize, _: u64, _: Answer) {}
        fn peer(&self, _: usize, _: u64, _: PeerCall) {}
        fn peer_reply(&self, _: usize, _: u64, _: Option<PeerRes>) {}
        fn ws_push(&self, _: String, _: u64, _: u8, _: Vec<u8>) {}
        fn ws_lost(&self, _: String, _: u64) {}
        fn catalog(&self, _: u64, _: Vec<u8>) {}
        fn heartbeat(&self, _: u32, _: u64) {}
        fn pool(&self, _: Vec<u8>) {}
    }

    /// Another node's ask comes before this one knows it manages the pool:
    /// two nodes claimed it at once and the other heard first, or this one
    /// has just restarted, with nothing to ask for itself. The ask is never
    /// sent again under that epoch, so dropping it failed it after `wait_ms`
    /// (and all after it, until the restarted node asked for something).
    #[test]
    fn an_ask_that_comes_early_is_kept() {
        let dir = crate::store::tempdir::Dir::new();
        let cat = crate::catnode::CatNode::start(Arc::new(Mem::default()), dir.0.join("c.snap"), vec![]);
        assert!(cat.ready(Duration::from_secs(20)));
        let wire = crate::wire::start(0, HashMap::new(), None, Nobody).unwrap();
        let fleet = Arc::new(PoolFleet { me: 0, wire, cat: cat.clone(), heard: Default::default(), lease_ms: 60_000, egress: Egress::default() });
        let agent = || {
            let (tx, rx) = channel();
            let cfg = PoolCfg::new("acme/shop/main", "postgres://u@127.0.0.1:1/x");
            let to = target(&cfg).unwrap();
            (Agent::new(cfg, to, Some(fleet.clone()), tx, Arc::default(), Arc::default(), Arc::new(Work::default())), rx)
        };
        let ask = |a: &mut Agent, epoch, ask| a.net(Env { pool: "acme/shop/main".into(), epoch, from: 1, m: Net::Ask { ask, near: vec![] } });
        // As `run` does, until the pool is this node's.
        let turn = |a: &mut Agent, rx: &Receiver<Msg>, epoch| {
            let t = Instant::now();
            while a.managing.as_ref().map(|g| g.epoch) != Some(epoch) {
                assert!(t.elapsed() < Duration::from_secs(20), "epoch {epoch} was never claimed");
                if let Ok(m) = rx.recv_timeout(Duration::from_millis(5)) {
                    a.on(m);
                }
                a.tick();
            }
            while let Some(e) = a.local.pop_front() {
                a.net(e);
            }
            a.managing.as_ref().unwrap().asks.values().copied().collect::<Vec<_>>()
        };
        let (mut a, rx) = agent();
        ask(&mut a, 1, 7);
        ask(&mut a, 1, 8);
        a.net(Env { pool: "acme/shop/main".into(), epoch: 1, from: 1, m: Net::Cancel { ask: 8 } });
        assert_eq!(turn(&mut a, &rx, 1), [(1, 7)], "the one still waiting is served");
        // Restarted: the catalog still names it, for an epoch it didn't claim.
        let (mut a, rx) = agent();
        a.tick();
        assert_eq!(a.mgr, Some((0, 1)));
        ask(&mut a, 1, 9);
        // (Its node asks the new epoch's manager itself.)
        assert_eq!(turn(&mut a, &rx, 2), []);
        assert!(a.early.is_empty());
    }
}

#[cfg(test)]
#[path = "tests/pool.rs"]
mod pool_tests;
