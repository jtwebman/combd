//! What a node serves: its tenants' apps, every app's processes, the
//! programs they run (as bytes: only the cells' side loads them, into
//! `cells::Code`), and the routes that reach them (from each app's
//! manifest). With no manifest it's one program and the old fixed routes:
//! `/do/<name>` for objects, everything else for the cell.
//!
//! Everything is scoped to its app, `<org>/<app>`: object names
//! (`<org>/<app>/<process>/<id>`), pools, env vars, `call`s and leases. An
//! app's routes match only its own domains, and no two apps share one. The
//! org is the tenant, and comes from who deployed (here, the folder an app is
//! in), never from the app's own manifest.
//!
//! A deploy makes a new `App` from the old one, append-only: the new
//! version's processes are added, the old version's are marked `retired`,
//! and nothing moves. So a cell from the old version still points at a real
//! process: it finishes what it's doing on the old code, and is dropped
//! instead of going back to a pool. New requests route only to live
//! processes. ponytail: retired processes and their programs stay until the
//! node restarts; collect them once nothing uses them, if deploys get frequent.

use crate::manifest::{Resolved, Route, Seg};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Where a pinned process's objects may live (`placement = "pin"`).
#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    /// Regions, or areas of them (`COMBD_AREAS`).
    pub places: Vec<String>,
    /// `fallback = "nearest"` (the default): with none of them up, an
    /// object runs elsewhere, and goes back once one is. `"none"`: it waits
    /// (data that must not leave them).
    pub fallback: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub name: String,
    /// An older version's: it runs out what it has, and takes nothing new.
    pub retired: bool,
    /// Its app (`App::tenants`).
    pub tenant: usize,
    /// Index into `App::progs` (and `cells::Code::progs`).
    pub prog: usize,
    pub durable: bool,
    /// One instance per WebSocket (a session), in memory on the loop that
    /// holds the socket; idle past `hibernate`, it keeps up to `state_max`
    /// bytes and its cell goes.
    pub socket: bool,
    /// http: a fresh cell for every request, so nothing one leaves reaches
    /// the next (and no warm cache either).
    pub fresh: bool,
    /// http, `stream_mb`: bodies go through as streams, a request's up to
    /// this many bytes. 0: whole, as `Limits::max_body` allows.
    pub stream_max: u64,
    pub hibernate: Duration,
    pub sleep: Sleep,
    /// A ws session hears its socket close (`WSCLOSE`); `on_close = "drop"`:
    /// it just ends, unwoken (its subscriptions expire on their own).
    pub wake_on_close: bool,
    pub state_max: usize,
    /// `mailbox`: the most requests that may wait for an instance. Past it,
    /// new ones are refused (503, "overloaded") rather than queued, so a
    /// busy object sheds load instead of piling it up.
    pub mailbox: usize,
    /// `batch`: the most waiting requests an object takes at once, if its
    /// module exports `handle_batch` (one run, one transaction).
    pub batch: usize,
    /// `placement = "spread"`: in a fleet, a new object starts on the node
    /// rendezvous hashing picks for its name, not the one that asked first,
    /// among the nodes in `scope` of the one that asked (its zone, its
    /// region, or the whole fleet).
    pub spread: Option<crate::fleet::Scope>,
    /// `placement = "nearest"` (the default): in a fleet, an object moves to
    /// the node most of its requests come in through (`COMBD_PLACE_MS`).
    /// `"first"`: it stays where it started.
    pub nearest: bool,
    /// `placement = "pin"`: an object lives on a node in these regions
    /// (`pin = "fra1,ams3"`, or an area: `COMBD_AREAS`).
    pub pin: Option<Pin>,
    /// `memory_kb`, in Wasm pages: the most a cell may grow to.
    pub memory_pages: Option<u32>,
    /// How its module runs (`[modules.<name>] engine`).
    pub engine: crate::engine::Kind,
    pub max_concurrent: usize,
    pub timeout: Duration,
    /// `cpu = true`: its requests run on the CPU threads (`cpu.rs`).
    pub cpu: Option<CpuCfg>,
    /// Processes (of its app) that may `call` or `send` to this one.
    pub callers: Vec<usize>,
    /// Pools (of its app) this one may lease from.
    pub owns: Vec<String>,
    /// The hosts it may reach over HTTP. The node's to check: the cells
    /// aren't told (`line.rs`).
    pub fetch: Vec<crate::fetch::Rule>,
    /// An object combd ships (`builtin.rs`), and its config's revision. The
    /// node's too.
    pub builtin: Option<u32>,
    /// Its objects go by an `id` (all but combd's own, most of which are one).
    pub ids: bool,
    /// What it subscribes to, if it's a source (`source.rs`). The node's too.
    pub source: Option<Arc<crate::source::Cfg>>,
}

/// How an idle session sleeps (`hibernate`): the host keeps what its cell
/// changed (`Auto`), the app hands back its state (`App`), or it stays warm.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct CpuCfg {
    /// `run_ms`: the longest a job may have its thread, waits and all.
    pub run: Duration,
    /// `queue`: the most that may wait for a thread. Past it, 503.
    pub queue: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Sleep {
    Auto,
    App,
    Off,
}

/// One app of one org.
#[derive(Clone)]
pub struct Tenant {
    pub org: String,
    pub app: String,
    pub domains: Vec<String>,
    /// Its env vars, as WASI hands them out.
    pub environ: Arc<Vec<Vec<u8>>>,
    /// Its Postgres pools (named `<org>/<app>/<pool>`).
    pub pools: Vec<crate::pg::PoolCfg>,
    /// Its `static/` files, if it has any.
    pub statics: Option<Arc<crate::statics::Static>>,
}

impl Tenant {
    /// `<org>/<app>`: the prefix of everything it owns.
    pub fn key(&self) -> String {
        format!("{}/{}", self.org, self.app)
    }
}

/// A module, as deployed: what the cells' side loads.
#[derive(Clone, Debug, PartialEq)]
pub struct Prog {
    pub wasm: Arc<[u8]>,
    /// As its manifest says, or (`None`: no manifest) as the engine likes.
    pub kind: Option<crate::engine::Kind>,
    /// Which module, for errors: `<org>/<app>: modules/<name>.wasm`.
    pub what: String,
}

pub struct App {
    pub progs: Vec<Prog>,
    pub procs: Vec<Proc>,
    pub tenants: Vec<Tenant>,
    pub router: Router,
    /// Programs by the hash of their bytes: the same module loads once,
    /// across apps and versions.
    by_hash: HashMap<([u8; 32], crate::engine::Kind), usize>,
    /// Apps taken down: (`tenants` index); their processes are retired.
    gone: Vec<usize>,
}

/// Where a request goes. Non-generic, so the (fuzzed) parser can use it.
pub struct Router {
    /// Most specific first.
    routes: Vec<Target>,
    /// Each app's domains, by app (`App::tenants`).
    domains: Vec<Vec<String>>,
    /// No manifest: the old fixed routes, all to process 0.
    pub legacy: bool,
    /// `legacy`'s module takes headers.
    pub headers: bool,
    /// Each app's static files, by app (`App::tenants`).
    statics: Vec<Option<Arc<crate::statics::Static>>>,
}

/// The export that says a module takes requests with their headers.
pub const HEADERS: &str = "combd_headers";

/// What a route says of the requests that take it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Way {
    /// Its module takes headers. (Else they aren't even copied.)
    pub headers: bool,
    /// `body_kb`: the most a body from the internet may be, in bytes, if
    /// that's less than the node takes.
    pub body_max: usize,
}

impl Default for Way {
    fn default() -> Way {
        Way { headers: false, body_max: usize::MAX }
    }
}

/// Does a module export function `name`? Read by hand, and never trusted:
/// the node itself doesn't parse modules, its cells' process does.
fn exports(wasm: &[u8], name: &str) -> bool {
    fn leb(b: &mut &[u8]) -> Option<usize> {
        let mut n = 0u32;
        for i in 0..5 {
            let (&x, rest) = b.split_first()?;
            *b = rest;
            n |= u32::from(x & 0x7f).checked_shl(7 * i)?;
            if x < 0x80 {
                return Some(n as usize);
            }
        }
        None
    }
    fn find(wasm: &[u8], name: &[u8]) -> Option<bool> {
        let mut b = wasm.strip_prefix(b"\0asm\x01\0\0\0")?;
        while let Some((&id, rest)) = b.split_first() {
            b = rest;
            let n = leb(&mut b)?;
            let mut s = b.get(..n)?;
            b = &b[n..];
            if id != 7 {
                continue;
            }
            for _ in 0..leb(&mut s)? {
                let n = leb(&mut s)?;
                let got = s.get(..n)?;
                let (&kind, rest) = s[n..].split_first()?;
                s = rest;
                leb(&mut s)?;
                if got == name {
                    return Some(kind == 0);
                }
            }
        }
        Some(false)
    }
    find(wasm, name.as_bytes()) == Some(true)
}

#[derive(Clone)]
struct Target {
    route: Route,
    proc: usize,
    tenant: usize,
    /// `<org>/<app>/<process>`.
    name: String,
    durable: bool,
    /// Its process's (`Proc::stream_max`).
    stream_max: u64,
    way: Way,
}

pub enum Hit {
    /// A worker process, and the whole path.
    Cell(usize),
    /// A worker whose bodies are streams, and the most a request's may be.
    Stream(usize, u64),
    /// A durable process's object `<org>/<app>/<process>/<id>`, and the path inside it.
    Object(String, String),
}

/// One app to load: its org (the tenant), its folder, its resolved manifest.
pub struct AppDir<'a> {
    pub org: &'a str,
    pub dir: &'a Path,
    pub resolved: &'a Resolved,
    pub app: &'a str,
    pub domains: &'a [String],
}

/// What the cells need of an `App` (its routes, domains, pools, and
/// static files are the node's): a deploy sends this, with only the
/// programs they don't have yet.
#[derive(Debug, PartialEq)]
pub struct ForCells {
    /// The programs from this one on (`App::progs`).
    pub from: usize,
    pub progs: Vec<Prog>,
    pub procs: Vec<Proc>,
    /// Each app's org, name, and env vars.
    pub tenants: Vec<(String, String, Arc<Vec<Vec<u8>>>)>,
    pub legacy: bool,
    pub gone: Vec<usize>,
}

impl Proc {
    /// A cell that waits (`on_request`): how long a request has to be
    /// answered, `timeout_ms` if that's over the 30 s any gets.
    pub fn answer_in(&self) -> Duration {
        self.timeout.max(Duration::from_secs(30))
    }

    /// And how long in all, work after the answer included. (The SDK's
    /// `task::request_ms` is this.)
    pub fn lasts(&self) -> Duration {
        self.answer_in() + Duration::from_secs(30)
    }

    /// Its objects take other requests while one waits.
    pub fn many(&self) -> bool {
        self.durable && self.max_concurrent > 1
    }
}

impl App {
    /// What the cells need of this `App`, if they have its programs up to
    /// `from`.
    pub fn for_cells(&self, from: usize) -> ForCells {
        ForCells {
            from,
            progs: self.progs[from.min(self.progs.len())..].to_vec(),
            procs: self.procs.clone(),
            tenants: self.tenants.iter().map(|t| (t.org.clone(), t.app.clone(), t.environ.clone())).collect(),
            legacy: self.router.legacy,
            gone: self.gone.clone(),
        }
    }

    /// The cells' `App`, from the one they had and what the node sent:
    /// `None` if it doesn't follow on from it, or points past itself.
    pub fn from_node(prev: &App, d: ForCells) -> Option<App> {
        if d.from != prev.progs.len() {
            return None;
        }
        let progs: Vec<Prog> = prev.progs.iter().cloned().chain(d.progs).collect();
        let ok = d.procs.iter().all(|p| p.prog < progs.len() && p.tenant < d.tenants.len() && p.callers.iter().all(|&c| c < d.procs.len())) && d.gone.iter().all(|&t| t < d.tenants.len());
        if !ok {
            return None;
        }
        let tenants = d.tenants.into_iter().map(|(org, app, environ)| Tenant { org, app, domains: vec![], environ, pools: vec![], statics: None }).collect();
        let router = Router { routes: vec![], domains: vec![], legacy: d.legacy, headers: false, statics: vec![] };
        Some(App { progs, procs: d.procs, tenants, router, by_hash: HashMap::new(), gone: d.gone })
    }

    /// One program, the old routes.
    pub fn single(wasm: &[u8], max_concurrent: usize) -> App {
        let proc = Proc { name: "main".into(), retired: false, tenant: 0, prog: 0, durable: false, socket: false, fresh: false, stream_max: 0, hibernate: Duration::ZERO, sleep: Sleep::Off, wake_on_close: true, state_max: 0, mailbox: usize::MAX, batch: 100, spread: None, nearest: true, pin: None, memory_pages: None, engine: crate::engine::Kind::Interpreted, max_concurrent, timeout: Duration::from_secs(30), cpu: None, callers: vec![], owns: vec![], fetch: vec![], builtin: None, ids: true, source: None };
        let tenant = Tenant { org: String::new(), app: "main".into(), domains: vec![], environ: Arc::default(), pools: vec![], statics: None };
        let prog = Prog { wasm: wasm.into(), kind: None, what: "the module".into() };
        App { progs: vec![prog], procs: vec![proc], tenants: vec![tenant], router: Router { headers: exports(wasm, HEADERS), ..Router::legacy() }, by_hash: HashMap::new(), gone: vec![] }
    }

    /// For `fuzz-ipc`: `single`, but by a manifest's kind of routes: objects at
    /// `/do/:id/*`, and a worker at `/up/*` whose bodies are streams.
    pub fn streaming(wasm: &[u8], max: u64) -> App {
        let mut a = App::single(wasm, 4);
        a.procs.push(Proc { name: "up".into(), stream_max: max, ..a.procs[0].clone() });
        a.procs[0].durable = true;
        let target = |proc: usize, route: &str, name: &str| Target { route: crate::manifest::parse_route(route).unwrap(), proc, tenant: 0, name: format!("{}/{name}", a.tenants[0].key()), durable: proc == 0, stream_max: if proc == 1 { max } else { 0 }, way: Way::default() };
        let routes = vec![target(0, "/do/:id/*", "main"), target(1, "/up/*", "up")];
        a.router = Router::new(routes, vec![vec![]]);
        a
    }

    /// No apps yet.
    pub fn empty() -> App {
        App { progs: vec![], procs: vec![], tenants: vec![], router: Router::new(vec![], vec![]), by_hash: HashMap::new(), gone: vec![] }
    }

    /// Every app, from its resolved manifest: each module loaded once (the
    /// same bytes in two apps are one program), each process with its
    /// settings and rights, all scoped to its app.
    pub fn from_apps(apps: &[AppDir]) -> Result<App, String> {
        let mut seen = std::collections::HashSet::new();
        for a in apps {
            if !seen.insert((a.org, a.app)) {
                return Err(format!("{}/{}: two apps with the same name in one org", a.org, a.app));
            }
        }
        App::empty().with_apps(apps, &[])
    }

    /// A new `App`: this one, with `apps` deployed (new, or new versions of
    /// apps it has) and the apps in `remove` taken down. Append-only: see the
    /// module's notes.
    pub fn with_apps(&self, apps: &[AppDir], remove: &[(String, String)]) -> Result<App, String> {
        let mut progs = self.progs.clone();
        let mut by_hash = self.by_hash.clone();
        let mut procs = self.procs.clone();
        let mut tenants = self.tenants.clone();
        let mut gone = self.gone.clone();
        let find = |tenants: &[Tenant], org: &str, app: &str| tenants.iter().position(|x| x.org == org && x.app == app);
        let changed: Vec<usize> = apps.iter().filter_map(|a| find(&tenants, a.org, a.app)).chain(remove.iter().filter_map(|(o, a)| find(&tenants, o, a))).collect();
        for p in procs.iter_mut().filter(|p| changed.contains(&p.tenant)) {
            p.retired = true;
        }
        for (o, a) in remove {
            if let Some(t) = find(&tenants, o, a) {
                gone.push(t);
            }
        }
        for a in apps {
            let environ = Arc::new(a.resolved.environ.iter().map(|(k, v)| format!("{k}={v}").into_bytes()).collect());
            let pools = crate::pg::PgCfg::from_manifest(a.resolved, &format!("{}/{}", a.org, a.app)).map(|c| c.pools).unwrap_or_default();
            let statics = crate::statics::Static::load(a.dir).map_err(|e| format!("{}/{}: {e}", a.org, a.app))?.map(Arc::new);
            let tenant = Tenant { org: a.org.into(), app: a.app.into(), domains: a.domains.to_vec(), environ, pools, statics };
            match find(&tenants, a.org, a.app) {
                Some(t) => {
                    tenants[t] = tenant;
                    gone.retain(|&g| g != t);
                }
                None => tenants.push(tenant),
            }
        }
        // Domains: each app's own, no two the same, and an app with none
        // only when it's alone.
        let live: Vec<usize> = (0..tenants.len()).filter(|t| !gone.contains(t)).collect();
        let mut owner_of: HashMap<&str, String> = HashMap::new();
        for &t in &live {
            let x = &tenants[t];
            for d in &x.domains {
                if let Some(other) = owner_of.insert(d, x.key()) {
                    return Err(format!("{}: domain {d} is already {other}'s", x.key()));
                }
            }
            if live.len() > 1 && x.domains.is_empty() {
                return Err(format!("{}: with more than one app, each one names its domains ([app] domains)", x.key()));
            }
        }
        for a in apps {
            let t = find(&tenants, a.org, a.app).unwrap();
            let key = tenants[t].key();
            let user: Vec<(&String, &crate::manifest::Process)> = a.resolved.processes.iter().filter(|(_, p)| p.ty() != "pool").collect();
            let first = procs.len();
            let index = |n: &str| user.iter().position(|(name, _)| *name == n).map(|i| first + i);
            for (name, p) in &user {
                let (wasm, builtin) = match crate::builtin::find(&p.kind) {
                    Some(k) => {
                        let (config, rev) = (k.config)(a.dir, name, p).map_err(|e| format!("{key}/{name}: {e}"))?;
                        (crate::builtin::module(k, &config).map_err(|e| format!("{key}/{name}: {e}"))?, Some(rev))
                    }
                    None => {
                        let path = crate::manifest::module_path(a.dir, &p.kind);
                        (std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?, None)
                    }
                };
                let hash: [u8; 32] = {
                    use sha2::Digest;
                    sha2::Sha256::digest(&wasm).into()
                };
                // The same bytes run compiled and interpreted are two programs.
                let kind = a.resolved.modules.get(&p.kind).copied().unwrap_or_default();
                let prog = match by_hash.get(&(hash, kind)) {
                    Some(&i) => i,
                    None => {
                        progs.push(Prog { wasm: wasm.into(), kind: Some(kind), what: format!("{key}: modules/{}.wasm", p.kind) });
                        by_hash.insert((hash, kind), progs.len() - 1);
                        progs.len() - 1
                    }
                };
                let n = |k: &str| p.settings[k].as_u64().unwrap_or(0);
                let durable = p.settings["durable"].as_bool() == Some(true);
                procs.push(Proc {
                    name: (*name).clone(),
                    retired: false,
                    tenant: t,
                    prog,
                    durable,
                    socket: p.settings["socket"].as_bool() == Some(true),
                    fresh: p.settings.get("fresh").and_then(serde_json::Value::as_bool) == Some(true),
                    stream_max: p.settings.get("stream_mb").and_then(serde_json::Value::as_u64).unwrap_or(0) << 20,
                    hibernate: Duration::from_millis(n("hibernate_ms")),
                    wake_on_close: p.settings.get("on_close").and_then(serde_json::Value::as_str) != Some("drop"),
                    sleep: match p.settings.get("hibernate").and_then(serde_json::Value::as_str) {
                        Some("app") => Sleep::App,
                        Some("off") => Sleep::Off,
                        _ => Sleep::Auto,
                    },
                    state_max: n("state_kb") as usize * 1024,
                    nearest: matches!(p.settings.get("placement").and_then(serde_json::Value::as_str), None | Some("nearest")),
                    pin: (p.settings.get("placement").and_then(serde_json::Value::as_str) == Some("pin")).then(|| Pin {
                        places: p.settings.get("pin").and_then(serde_json::Value::as_str).unwrap_or("").split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect(),
                        fallback: p.settings.get("fallback").and_then(serde_json::Value::as_str) != Some("none"),
                    }),
                    spread: (p.settings.get("placement").and_then(serde_json::Value::as_str) == Some("spread")).then(|| match p.settings.get("scope").and_then(serde_json::Value::as_str) {
                        Some("zone") => crate::fleet::Scope::Zone,
                        Some("fleet") => crate::fleet::Scope::Fleet,
                        _ => crate::fleet::Scope::Region,
                    }),
                    batch: p.settings.get("batch").and_then(serde_json::Value::as_u64).map_or(1, |n| n as usize),
                    mailbox: p.settings.get("mailbox").and_then(serde_json::Value::as_u64).map_or(usize::MAX, |n| n as usize),
                    engine: kind,
                    memory_pages: p.settings.get("memory_kb").and_then(serde_json::Value::as_u64).map(|kb| kb.div_ceil(64) as u32),
                    cpu: (p.settings.get("cpu").and_then(serde_json::Value::as_bool) == Some(true)).then(|| {
                        let or = |k: &str, d: u64| p.settings.get(k).and_then(serde_json::Value::as_u64).unwrap_or(d);
                        CpuCfg { run: Duration::from_millis(or("run_ms", 60_000)), queue: or("queue", 100) as usize }
                    }),
                    max_concurrent: n("max_concurrent").max(1) as usize,
                    timeout: Duration::from_millis(n("timeout_ms")),
                    callers: p.callers.iter().filter_map(|c| index(c)).collect(),
                    fetch: p.fetch.clone(),
                    builtin,
                    ids: builtin.is_none() || crate::builtin::has_ids(&p.kind),
                    source: match p.kind == crate::source::KIND.name {
                        true => Some(Arc::new(crate::source::cfg(name, &a.resolved.processes).map_err(|e| format!("{key}/{name}: {e}"))?)),
                        false => None,
                    },
                    owns: a.resolved.pools.iter().filter(|(_, pool)| pool.owners.contains(name)).map(|(n, _)| n.clone()).collect(),
                });
                for r in &p.routes {
                    if let Some(h) = &r.host {
                        if !a.domains.is_empty() && !a.domains.contains(h) {
                            return Err(format!("{key}: route {} is on {h}, which isn't one of its domains", r.text));
                        }
                    }
                }
            }
        }
        // Routes: every live process's, from its manifest.
        let mut targets = vec![];
        for (t, a) in apps.iter().map(|a| (find(&tenants, a.org, a.app).unwrap(), a)) {
            for (name, p) in a.resolved.processes.iter().filter(|(_, p)| p.ty() != "pool") {
                let i = procs.iter().position(|x| x.tenant == t && !x.retired && &x.name == name).unwrap();
                let (durable, stream_max) = (procs[i].durable, procs[i].stream_max);
                let way = Way {
                    headers: exports(&progs[procs[i].prog].wasm, HEADERS),
                    body_max: p.settings.get("body_kb").and_then(serde_json::Value::as_u64).map_or(usize::MAX, |kb| (kb as usize) << 10),
                };
                targets.extend(p.routes.iter().map(|r| Target { route: r.clone(), proc: i, tenant: t, name: format!("{}/{name}", tenants[t].key()), durable, stream_max, way }));
            }
        }
        // ...and those of apps this deploy didn't touch.
        targets.extend(self.router.routes.iter().filter(|x| !procs[x.proc].retired && !gone.contains(&x.tenant)).cloned());
        let domains = tenants.iter().enumerate().map(|(t, x)| if gone.contains(&t) { vec![] } else { x.domains.clone() }).collect();
        let mut router = Router::new(targets, domains);
        router.statics = tenants.iter().enumerate().map(|(t, x)| if gone.contains(&t) { None } else { x.statics.clone() }).collect();
        Ok(App { progs, procs, tenants, router, by_hash, gone })
    }

    /// Every live app's pools.
    pub fn pools(&self) -> Vec<crate::pg::PoolCfg> {
        self.tenants.iter().enumerate().filter(|(t, _)| !self.gone.contains(t)).flat_map(|(_, x)| x.pools.clone()).collect()
    }

    /// Process `name` of app `tenant`: a call or a lease never leaves its app.
    pub fn proc_in(&self, tenant: usize, name: &str) -> Option<usize> {
        self.procs.iter().position(|p| p.tenant == tenant && !p.retired && p.name == name)
    }

    /// The process an object belongs to: `<org>/<app>/<process>/<id>`, or 0
    /// (no manifest). `None`: its app was taken down, or has no such process
    /// any more. Nothing runs on it then: no other process may stand in.
    pub fn object_proc(&self, obj: &str) -> Option<usize> {
        if self.router.legacy {
            return Some(0);
        }
        let mut parts = obj.splitn(4, '/');
        let (Some(org), Some(app), Some(proc)) = (parts.next(), parts.next(), parts.next()) else { return None };
        let tenant = self.tenants.iter().enumerate().position(|(i, t)| t.org == org && t.app == app && !self.gone.contains(&i));
        tenant.and_then(|t| self.proc_in(t, proc))
    }

    /// The same, as the process itself.
    pub fn proc_of(&self, obj: &str) -> Option<&Proc> {
        self.procs.get(self.object_proc(obj)?)
    }

    /// The name an object of process `proc` goes by.
    pub fn object_name(&self, proc: usize, id: &str) -> String {
        let p = &self.procs[proc];
        format!("{}/{}/{id}", self.tenants[p.tenant].key(), p.name)
    }

    /// The node-wide name of pool `pool` of `proc`'s app (no manifest: as is).
    pub fn pool_key(&self, proc: usize, pool: &str) -> String {
        if self.router.legacy {
            return pool.to_string();
        }
        format!("{}/{pool}", self.tenants[self.procs[proc].tenant].key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_modules_exports_are_found_and_a_broken_one_has_none() {
        let wasm = wat::parse_str(r#"(module (memory (export "combd_header") 1) (global (export "g") i32 (i32.const 0)) (func (export "a")) (func (export "combd_headers")) (data (i32.const 0) "combd_bytes"))"#).unwrap();
        assert!(exports(&wasm, "combd_headers") && exports(&wasm, "a"));
        for no in ["combd_bytes", "combd_header", "g", "", "combd_headersx"] {
            assert!(!exports(&wasm, no), "{no:?}");
        }
        // Cut anywhere, or with any byte changed to a few others: an answer,
        // never a panic.
        for i in 0..wasm.len() {
            exports(&wasm[..i], "combd_headers");
            for x in [0, 1, 7, 0x7f, 0x80, 0xff] {
                let mut w = wasm.clone();
                w[i] = x;
                exports(&w, "combd_headers");
            }
        }
        assert!(!exports(b"\0asm\x01\0\0\0\x07\xff\xff\xff\xff\xff", "x"));
    }
}

impl Router {
    /// Most specific first: a host beats any host, then segment by segment
    /// a literal beats a capture beats the rest.
    fn new(mut routes: Vec<Target>, domains: Vec<Vec<String>>) -> Router {
        let key = |r: &Route| {
            let segs: Vec<u8> = r
                .segs
                .iter()
                .map(|s| match s {
                    Seg::Lit(_) => 2,
                    Seg::Param(_) => 1,
                    Seg::Rest => 0,
                })
                .collect();
            (r.host.is_some(), segs)
        };
        routes.sort_by(|a, b| key(&b.route).cmp(&key(&a.route)));
        Router { routes, domains, legacy: false, headers: false, statics: vec![] }
    }

    pub fn legacy() -> Router {
        Router { routes: vec![], domains: vec![], legacy: true, headers: false, statics: vec![] }
    }

    /// Routes straight from text, for tests: (route, process name, durable),
    /// all one app with no domains.
    #[cfg(test)]
    pub fn from(routes: &[(&str, &str, bool)]) -> Router {
        let routes = routes.iter().enumerate().map(|(i, (r, n, d))| Target { route: crate::manifest::parse_route(r).unwrap(), proc: i, tenant: 0, name: n.to_string(), durable: *d, stream_max: 0, way: Way::default() }).collect();
        Router::new(routes, vec![vec![]])
    }

    /// The static files of the app at `host` (its domains, or any host for
    /// an app that names none), if it has some.
    pub fn statics(&self, host: &str) -> Option<&Arc<crate::statics::Static>> {
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let has = |t: usize| self.statics.get(t).and_then(Option::as_ref);
        match self.domains.iter().position(|d| d.contains(&host)) {
            Some(t) => has(t),
            None => (0..self.domains.len()).filter(|&t| self.domains[t].is_empty()).find_map(has),
        }
    }

    /// The route for `host` and `path` (no query string), if any. A route
    /// with no host matches only its app's domains (any host, for an app
    /// that names none: one app alone on a node).
    pub fn route(&self, host: &str, path: &str) -> Option<(Hit, Way)> {
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let parts: &[&str] = if parts == [""] { &[] } else { &parts };
        'routes: for t in &self.routes {
            let r = &t.route;
            match &r.host {
                Some(h) if *h != host => continue,
                None if !self.domains[t.tenant].is_empty() && !self.domains[t.tenant].contains(&host) => continue,
                _ => {}
            }
            let (mut id, mut rest) = (None, None);
            for (i, seg) in r.segs.iter().enumerate() {
                match seg {
                    Seg::Rest => {
                        rest = Some(format!("/{}", parts[i.min(parts.len())..].join("/")));
                        break;
                    }
                    _ if i >= parts.len() => continue 'routes,
                    Seg::Lit(l) if l != parts[i] => continue 'routes,
                    Seg::Lit(_) => {}
                    Seg::Param(n) => {
                        if parts[i].is_empty() {
                            continue 'routes;
                        }
                        if n == "id" {
                            id = Some(parts[i]);
                        }
                    }
                }
            }
            if rest.is_none() && r.segs.len() != parts.len() {
                continue;
            }
            let hit = if t.durable {
                Hit::Object(format!("{}/{}", t.name, id?), rest.unwrap_or_else(|| "/".into()))
            } else if t.stream_max > 0 {
                Hit::Stream(t.proc, t.stream_max)
            } else {
                Hit::Cell(t.proc)
            };
            return Some((hit, t.way));
        }
        None
    }
}
