//! Sources through real nodes, a real Redis, and a real Postgres:
//! guest-sdk's worker counts what it hears in an object named for the
//! source, or an object counts for itself.

use super::jobs::kv;
use super::sdk::{app, post, GUEST_SDK};
use super::*;
use crate::redis::{Conn, Target, Times, Val};
use serde_json::json;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Mutex;

struct Redis(Mutex<Conn>, String);

impl Redis {
    fn new() -> Option<Redis> {
        let Ok(url) = std::env::var("COMBD_REDIS_TEST") else {
            eprintln!("skipping: set COMBD_REDIS_TEST to a Redis URL");
            return None;
        };
        let t = Duration::from_secs(20);
        let c = Conn::open(&Target::parse(&url).unwrap(), None, Times { connect: t, request: t }).unwrap_or_else(|e| panic!("{}", e.why));
        Some(Redis(Mutex::new(c), url))
    }

    fn ask(&self, cmd: &[&str]) -> Val {
        self.0.lock().unwrap().ask(cmd, Duration::ZERO).unwrap()
    }

    /// Handed out, and not acknowledged.
    fn pending(&self, key: &str) -> i64 {
        match self.ask(&["XPENDING", key, "feed"]) {
            Val::List(l) => if let Val::Int(n) = l[0] { n } else { panic!("{l:?}") },
            _ => -1,
        }
    }

    /// How many got it.
    fn publish(&self, channel: &str, m: &str) -> i64 {
        if let Val::Int(n) = self.ask(&["PUBLISH", channel, m]) { n } else { panic!() }
    }
}

/// A name no other test has.
fn name(what: &str) -> String {
    format!("combd-{what}-{}-{}", std::process::id(), free_ports(1)[0])
}

/// The way to a server, which can be shut.
struct Way(u16, Arc<AtomicBool>, Arc<Mutex<Vec<TcpStream>>>);

impl Way {
    /// To where `url` points; and that URL, by this way.
    fn to(url: &str) -> (Way, String) {
        let (scheme, rest) = url.split_once("://").unwrap();
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (who, at) = rest[..end].rsplit_once('@').map_or(("", &rest[..end]), |(w, a)| (w, a));
        let (l, at) = (TcpListener::bind("127.0.0.1:0").unwrap(), at.to_string());
        let way = Way(l.local_addr().unwrap().port(), Arc::new(AtomicBool::new(true)), Arc::default());
        let (open, all) = (way.1.clone(), way.2.clone());
        std::thread::spawn(move || {
            for a in l.incoming().flatten() {
                if !open.load(SeqCst) {
                    continue;
                }
                let b = TcpStream::connect(&at).unwrap();
                all.lock().unwrap().extend([a.try_clone().unwrap(), b.try_clone().unwrap()]);
                for (mut from, mut to) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        let who = if who.is_empty() { String::new() } else { format!("{who}@") };
        let url = format!("{scheme}://{who}127.0.0.1:{}{}", way.0, &rest[end..]);
        (way, url)
    }

    fn shut(&self) {
        self.1.store(false, SeqCst);
        self.2.lock().unwrap().drain(..).for_each(|s| drop(s.shutdown(Shutdown::Both)));
    }

    fn open(&self) {
        self.1.store(true, SeqCst);
    }
}

/// guest-sdk's app, its worker with a second for each request, and these.
fn manifest(more: &str) -> String {
    format!("{}{more}", GUEST_SDK.replace("max_concurrent = 1000", "max_concurrent = 1000\ntimeout_ms = 1000"))
}

/// How often `id` heard `k`.
fn heard(port: u16, id: &str, k: &str) -> u64 {
    kv(port, id).as_array().into_iter().flatten().find(|r| r[0] == k).map_or(0, |r| r[1].as_u64().unwrap())
}

#[test]
fn a_stream_is_acknowledged_once_its_done() {
    let Some(r) = Redis::new() else { return };
    let key = name("stream");
    // There before the source: a new group starts at the beginning.
    r.ask(&["XADD", &key, "*", "k", "a"]);
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest(&format!("[durable.feed]\nmodule = \"combd:source\"\npool = \"cache\"\nstream = \"{key}\"\nconsumer = \"worker\"\n"))));
    // No request asked for it.
    assert!(eventually(10_000, || heard(port, "feed", "a") == 1), "{}", kv(port, "feed"));
    assert!(eventually(5000, || r.pending(&key) == 0));
    // One that fails twice comes three times; one that's too big comes
    // without its fields, once; and those behind them don't wait.
    r.ask(&["XADD", &key, "*", "k", "b", "fail", "2"]);
    r.ask(&["XADD", &key, "*", "k", &"x".repeat(2 << 20)]);
    r.ask(&["XADD", &key, "*", "k", &"x".repeat(20 << 20)]);
    r.ask(&["XADD", &key, "*", "k", "c"]);
    assert!(eventually(20_000, || heard(port, "feed", "c") == 1), "{}", kv(port, "feed"));
    assert!(heard(port, "feed", "b") < 3, "{}", kv(port, "feed"));
    assert!(eventually(40_000, || r.pending(&key) == 0), "{}", kv(port, "feed"));
    assert_eq!(kv(port, "feed"), json!([["a", 1], ["b", 3], ["c", 1], ["too_big:1", 2]]));
    // The stream goes, and comes back: so does its group.
    r.ask(&["DEL", &key]);
    r.ask(&["XADD", &key, "*", "k", "d"]);
    assert!(eventually(20_000, || heard(port, "feed", "d") == 1), "{}", kv(port, "feed"));
    r.ask(&["DEL", &key]);
}

/// At the cap it stops reading: what waits, waits in Redis.
#[test]
fn a_slow_consumer_holds_the_stream_up_and_nothing_else() {
    let Some(r) = Redis::new() else { return };
    let key = name("slow");
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest(&format!("[durable.feed]\nmodule = \"combd:source\"\npool = \"cache\"\nstream = \"{key}\"\nconsumer = \"worker\"\nmax_concurrency = 2\n"))));
    for i in 0..12 {
        r.ask(&["XADD", &key, "*", "k", &format!("m{i:02}"), "slow", "300"]);
    }
    let mut most = 0;
    assert!(eventually(20_000, || kv(port, "feed").as_array().is_some_and(|a| !a.is_empty())));
    let t = Instant::now();
    while kv(port, "feed").as_array().unwrap().len() < 12 {
        most = most.max(r.pending(&key));
        assert!(t.elapsed() < PATIENCE, "{}", kv(port, "feed"));
    }
    assert!((1..=2).contains(&most), "{most} at once");
    assert!(eventually(5000, || r.pending(&key) == 0));
    assert!(kv(port, "feed").as_array().unwrap().iter().all(|m| m[1] == 1), "{}", kv(port, "feed"));
    r.ask(&["DEL", &key]);
}

/// A channel's messages go to an object; what a gap may have cost is told.
#[test]
fn channels_say_when_some_were_missed() {
    let Some(r) = Redis::new() else { return };
    let ch = name("news");
    let (way, url) = Way::to(&r.1);
    let (port, _keep) = app(
        "guest-sdk",
        "guest",
        Some(&manifest(&format!("[pool.wire]\nmodule = \"combd:redis\"\nurl = \"{url}\"\nmax = 1\n[durable.feed]\nmodule = \"combd:source\"\npool = \"wire\"\nchannels = [\"{ch}\"]\npatterns = [\"{ch}.*\"]\nconsumer = \"object\"\nid = \"inbox\"\n"))),
    );
    // The first connection is a gap too.
    let missed = |n: u64| assert!(eventually(20_000, || heard(port, "inbox", "missed") == n), "{n}: {}", kv(port, "inbox"));
    missed(1);
    assert_eq!((r.publish(&ch, "hi"), r.publish(&format!("{ch}.eu"), "ho")), (1, 1), "one reader");
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:hi")) == 1 && heard(port, "inbox", &format!("{ch}.eu:ho{ch}.*")) == 1), "{}", kv(port, "inbox"));
    // One too big to hand on is missed, and the connection goes on.
    r.publish(&ch, &"x".repeat(2 << 20));
    missed(2);
    assert_eq!(r.publish(&ch, "on"), 1);
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:on")) == 1), "{}", kv(port, "inbox"));
    // Cut, and the way shut for a while: the node goes on, and it connects
    // again by itself.
    way.shut();
    assert!(eventually(10_000, || r.publish(&ch, "lost") == 0));
    std::thread::sleep(Duration::from_secs(2));
    way.open();
    missed(3);
    assert_eq!(r.publish(&ch, "back"), 1);
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:back")) == 1), "{}", kv(port, "inbox"));
    assert_eq!(heard(port, "inbox", &format!("{ch}:lost")), 0);
}

#[test]
fn postgres_notifies() {
    let Ok(url) = std::env::var("COMBD_PG_TEST") else {
        eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
        return;
    };
    let mut pg = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    // A name is taken as it's written, whatever is in it.
    let ch = format!("It's \"{}\"; x", std::process::id());
    let (way, by) = Way::to(&url);
    let m = manifest(&format!("[pool.wire]\nmodule = \"combd:postgres\"\nurl = \"{by}\"\nmax = 1\n[durable.feed]\nmodule = \"combd:source\"\npool = \"wire\"\nchannels = [{ch:?}, \"other\"]\nconsumer = \"object\"\nid = \"inbox\"\n"));
    let (port, _keep) = app("guest-sdk", "guest", Some(&m));
    let mut tell = |m: &str| assert_eq!(pg.execute("SELECT pg_notify($1, $2)", &[&ch, &m]).unwrap(), 1);
    let missed = |n: u64| assert!(eventually(20_000, || heard(port, "inbox", "missed") == n), "{n}: {}", kv(port, "inbox"));
    missed(1);
    tell("hi");
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:hi")) == 1), "{}", kv(port, "inbox"));
    // A quiet while, longer than it takes to try the connection.
    std::thread::sleep(Duration::from_secs(12));
    tell("still");
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:still")) == 1), "{}", kv(port, "inbox"));
    assert_eq!(heard(port, "inbox", "missed"), 1);
    way.shut();
    std::thread::sleep(Duration::from_millis(200));
    tell("lost");
    way.open();
    missed(2);
    tell("back");
    assert!(eventually(10_000, || heard(port, "inbox", &format!("{ch}:back")) == 1), "{}", kv(port, "inbox"));
    assert_eq!(heard(port, "inbox", &format!("{ch}:lost")), 0);
}

/// A broker that's down, or won't have us, costs the app nothing: and it's
/// there once the broker is.
#[test]
fn a_broker_thats_down_is_waited_for() {
    let Some(r) = Redis::new() else { return };
    let key = name("down");
    r.ask(&["XADD", &key, "*", "k", "a"]);
    let (way, url) = Way::to(&r.1);
    way.shut();
    let (_, bad) = Way::to(&r.1);
    let bad = format!("redis://nobody:wrong@{}", bad.rsplit_once('@').map_or(bad.trim_start_matches("redis://"), |(_, at)| at));
    let source = |s: &str, pool: &str| format!("[durable.{s}]\nmodule = \"combd:source\"\npool = \"{pool}\"\nstream = \"{key}\"\ngroup = \"{s}\"\nconsumer = \"worker\"\n");
    let pool = |p: &str, url: &str| format!("[pool.{p}]\nmodule = \"combd:redis\"\nurl = \"{url}\"\nconnection.retries = 0\n");
    let m = manifest(&[pool("wire", &url), pool("shut", &bad), source("feed", "wire"), source("never", "shut")].concat());
    let (port, _keep) = app("guest-sdk", "guest", Some(&m));
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(4) {
        let (at, (got, took)) = (t.elapsed(), timed(|| http(port, "GET", "/hits", "").0));
        assert!(got == 200 && took < Duration::from_secs(2), "{got} in {took:?}, asked at {at:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(heard(port, "feed", "a"), 0);
    way.open();
    assert!(eventually(20_000, || heard(port, "feed", "a") == 1), "{}", kv(port, "feed"));
    assert_eq!(heard(port, "never", "a"), 0);
    r.ask(&["DEL", &key]);
}

fn guest(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
    std::fs::copy(built, manifest::module_path(dir, "guest")).unwrap();
}

const APP: &str = "[app]\nname = \"sdk\"\n[http.worker]\nmodule = \"guest\"\nroutes = [\"/call\", \"/pg\"]\ncallers = [\"object\"]\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\ncallers = [\"worker\"]\n";

/// A deploy in the middle of a message: it's done, and acknowledged, once.
/// Then the source hears what the new version says, and one that's gone from
/// the manifest, or whose app is, hears nothing.
#[test]
fn a_deploy_changes_and_stops_it() {
    let Some(r) = Redis::new() else { return };
    let (key, ch) = (name("deploy"), name("deploy-ch"));
    let eng = interp::Interp { max_pages: 16384 };
    let d = store::tempdir::Dir::new();
    guest(&d.0);
    let version = |cap: u32, chat: Option<&str>| {
        let chat = chat.map_or(String::new(), |c| format!("[durable.chat]\nmodule = \"combd:source\"\npool = \"cache\"\nchannels = [\"{c}\"]\nconsumer = \"worker\"\n"));
        std::fs::write(d.0.join("combd.toml"), format!("{APP}[pool.cache]\nmodule = \"combd:redis\"\nurl = \"{}\"\nmax = 4\ncallers = [\"worker\"]\n[durable.feed]\nmodule = \"combd:source\"\npool = \"cache\"\nstream = \"{key}\"\nconsumer = \"worker\"\nmax_concurrency = {cap}\n{chat}", r.1)).unwrap();
    };
    version(3, Some(&ch));
    let (a, pg) = http::load_app(&eng, &d.0).unwrap_or_else(|e| panic!("{e}"));
    let live = Arc::new(http::Live::new(a));
    let data = store::tempdir::Dir::new();
    let (port, l) = (free_ports(1)[0], live.clone());
    let c = http::Config { pg, ..cfg(&data.0, 2) };
    std::thread::spawn(move || http::serve_live(&interp::Interp { max_pages: 16384 }, &l, port, c));
    assert!(eventually(10_000, || r.publish(&ch, "x") == 1));
    r.ask(&["XADD", &key, "*", "k", "a", "slow", "3000"]);
    assert!(eventually(10_000, || r.pending(&key) == 1));
    let other = format!("{ch}-2");
    version(5, Some(&other));
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    assert!(eventually(10_000, || (r.publish(&ch, "x"), r.publish(&other, "y")) == (0, 1)));
    r.ask(&["XADD", &key, "*", "k", "b"]);
    assert!(eventually(10_000, || heard(port, "feed", "b") == 1), "{}", kv(port, "feed"));
    assert!(eventually(10_000, || r.pending(&key) == 0), "the old reader's message is acknowledged");
    assert_eq!(heard(port, "feed", "a"), 1);
    version(5, None);
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    assert!(eventually(10_000, || r.publish(&other, "y") == 0));
    version(5, Some(&other));
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    assert!(eventually(10_000, || r.publish(&other, "y") == 1));
    // The app, taken down.
    let gone = live.now().with_apps(&[], &[("local".into(), "sdk".into())]).unwrap();
    live.swap(gone);
    assert!(eventually(10_000, || r.publish(&other, "y") == 0));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(r.publish(&other, "y"), 0, "and it stays away");
    r.ask(&["DEL", &key]);
}

const SALES: &str = "[http.worker]\nmodule = \"guest\"\nroutes = [\"/hits\"]\ncallers = [\"object\"]\nmax_concurrent = 100\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\ncallers = [\"worker\"]\n";

/// Google Pub/Sub, whole: from a subscription to the app's own process, with
/// its key as a secret. A bad key is that source's trouble alone. A deploy in
/// the middle of a message, and one that takes the source away.
#[test]
fn a_subscription_feeds_the_app() {
    let g = crate::source::google::Google::new();
    g.counts(10);
    let d = store::tempdir::Dir::new();
    guest(&d.0);
    let secrets = |good: &str| std::fs::write(d.0.join("combd.dev.toml"), format!("[secrets]\ngood = {good:?}\nbad = \"nobody's\"\n")).unwrap();
    let version = |names: &[(&str, &str)]| {
        let all: String = names.iter().map(|(s, key)| format!("[durable.{s}]\nmodule = \"combd:source\"\nsubscription = \"{}\"\nkey = \"${key}\"\nconsumer = \"worker\"\n", g.sub)).collect();
        std::fs::write(d.0.join("combd.toml"), format!("[app]\nname = \"sdk\"\n[secrets]\nGOOD = \"good\"\nBAD = \"bad\"\n{SALES}{all}")).unwrap();
    };
    secrets(&g.key);
    version(&[("feed", "GOOD"), ("never", "BAD")]);
    let a = g.publish(b"a", json!({}), "");
    let eng = interp::Interp { max_pages: 16384 };
    let (app, pg) = http::load_app(&eng, &d.0).unwrap_or_else(|e| panic!("{e}"));
    let live = Arc::new(http::Live::new(app));
    let data = store::tempdir::Dir::new();
    let (port, l) = (free_ports(1)[0], live.clone());
    let c = http::Config { pg, ..cfg(&data.0, 2) };
    std::thread::spawn(move || http::serve_live(&interp::Interp { max_pages: 16384 }, &l, port, c));
    assert!(eventually(20_000, || g.done() == [a.clone()]), "{:?}", g.done());
    assert_eq!(heard(port, "feed", "a"), 1);
    assert!(eventually(10_000, || stat(port, "sources_down") >= 1), "the bad key isn't in the stats");
    assert_eq!(http(port, "GET", "/hits", "").0, 200);
    // One that fails twice comes three times.
    g.publish(b"b", json!({ "fail": "2" }), "");
    assert!(eventually(20_000, || g.done().len() == 2), "{}", kv(port, "feed"));
    assert_eq!(heard(port, "feed", "b"), 3);
    // A new version while one is at work: that's done once.
    g.publish(b"c", json!({ "slow": "3000" }), "");
    assert!(eventually(10_000, || g.st().all[2].tries == 1));
    version(&[("feed", "GOOD")]);
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    g.publish(b"d", json!({}), "");
    assert!(eventually(20_000, || g.done().len() == 4), "{}", kv(port, "feed"));
    assert_eq!((heard(port, "feed", "c"), heard(port, "feed", "d"), heard(port, "never", "a")), (1, 1, 0));
    version(&[]);
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    std::thread::sleep(Duration::from_secs(2));
    g.publish(b"e", json!({}), "");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!((g.done().len(), g.st().all[4].tries), (4, 0), "it's gone");
}

/// `examples/sales`: a message that comes twice is one sale, and one that
/// isn't a sale is left out.
#[test]
fn the_sales_example_counts_each_once() {
    let g = crate::source::google::Google::new();
    g.counts(10);
    let (from, d) = (concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/sales"), store::tempdir::Dir::new());
    let toml = std::fs::read_to_string(format!("{from}/combd.toml")).unwrap();
    assert!(toml.contains("projects/acme/subscriptions/sales"));
    std::fs::write(d.0.join("combd.toml"), toml.replace("domains = [\"sales.localhost\"]", "").replace("projects/acme/subscriptions/sales", &g.sub)).unwrap();
    std::fs::write(d.0.join("combd.dev.toml"), format!("[secrets]\ngoogle-key = {:?}\n", g.key)).unwrap();
    std::fs::create_dir(d.0.join("modules")).unwrap();
    std::fs::copy(format!("{from}/target/wasm32-unknown-unknown/release/sales.wasm"), manifest::module_path(&d.0, "sales")).expect("build examples/sales first");
    let eng = interp::Interp { max_pages: 16384 };
    let (a, pg) = http::load_app(&eng, &d.0).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    let (port, _, _) = server_app(eng, http::Config { pg, ..cfg(&data.0, 1) }, move |_| a);
    for m in ["{\"customer\": \"ann\", \"cents\": 1200}", "not a sale", "{\"customer\": \"ann\", \"cents\": 300}"] {
        g.publish(m.as_bytes(), json!({}), "");
    }
    assert!(eventually(20_000, || g.done().len() == 3), "{:?}", g.done());
    // The first comes again, as if Google had lost its acknowledgment.
    g.st().all[0].done = false;
    assert!(eventually(20_000, || g.st().all[0].tries == 2 && g.done().len() == 3));
    assert_eq!(super::sdk::get(port, "/api/customers/ann"), (200, json!({ "sales": 2, "cents": 1500 })));
}

/// Two nodes, one reader. Its node goes with a message in hand: the other
/// takes over within a lease or so, that message is done there, none is
/// lost, and the channel's consumer hears that some may be.
#[test]
fn a_source_outlives_its_node() {
    let (Some(base), Some(r)) = (s3::S3::from_env(), Redis::new()) else {
        eprintln!("skipping: set COMBD_S3 and COMBD_REDIS_TEST");
        return;
    };
    let (key, ch) = (name("fleet"), name("fleet-ch"));
    let dir = store::tempdir::Dir::new();
    guest(&dir.0);
    let source = |s: &str, what: &str| format!("[durable.{s}]\nmodule = \"combd:source\"\npool = \"cache\"\n{what}\nconsumer = \"worker\"\n");
    let g = crate::source::google::Google::new();
    std::fs::write(dir.0.join("combd.dev.toml"), format!("[secrets]\ngoogle = {:?}\n", g.key)).unwrap();
    let sales = format!("[durable.sales]\nmodule = \"combd:source\"\nsubscription = \"{}\"\nkey = \"$GOOGLE\"\nconsumer = \"worker\"\n[secrets]\nGOOGLE = \"google\"\n", g.sub);
    let toml = [APP.replace("callers = [\"object\"]", "callers = [\"object\"]\ntimeout_ms = 3000"), sales, format!("[pool.cache]\nmodule = \"combd:redis\"\nurl = \"{}\"\n", r.1), source("feed", &format!("stream = \"{key}\"")), source("chat", &format!("channels = [\"{ch}\"]"))].concat();
    std::fs::write(dir.0.join("combd.toml"), toml).unwrap();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let node = |n: own::Node| {
        let fc = fleet::FleetCfg { node: n, lease_ms: LEASE_MS, replicas: 0, s3: s3::S3 { bucket: bucket.clone(), ..base.clone() }, peers: peers.clone(), wire_port: wports[n as usize], wire_certs: Some(dir.0.join("certs")), insecure: false, upload_ms: 0, upload_bytes: 1 << 20, read_lease: true, regions: HashMap::new(), place_ms: 0, areas: HashMap::new() };
        let (a, pg) = http::load_app(&interp::Interp { max_pages: 16384 }, &dir.0).unwrap();
        server_app(interp::Interp { max_pages: 16384 }, http::Config { fleet: Some(fc), pg, ..cfg(&dir.0.join(format!("d{n}")), 2) }, move |_| a)
    };
    let (a, stop, t) = node(0);
    assert!(eventually(60_000, || heard(a, "chat", "missed") == 1), "{}", kv(a, "chat"));
    let (b, _, _) = node(1);
    assert!(eventually(60_000, || heard(b, "chat", "missed") == 1), "{}", kv(b, "chat"));
    // The second node asks for them too, and doesn't get them.
    for i in 0..20 {
        assert_eq!(r.publish(&ch, "x"), 1, "one reader");
        r.ask(&["XADD", &key, "*", "k", &format!("m{i:02}")]);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(eventually(20_000, || kv(b, "feed").as_array().is_some_and(|a| a.len() == 20)), "{}", kv(b, "feed"));
    (0..20).for_each(|i| drop(g.publish(format!("m{i:02}").as_bytes(), json!({}), "")));
    assert!(eventually(20_000, || g.done().len() == 20), "{}", kv(b, "sales"));
    assert!(kv(b, "sales").as_array().unwrap().iter().all(|m| m[1] == 1), "{}", kv(b, "sales"));
    g.publish(b"n00", json!({ "slow": "2000" }), "");
    assert!(eventually(10_000, || g.st().all[20].tries == 1));
    // (Slow the first time only as far as this node goes: it's cut off.)
    r.ask(&["XADD", &key, "*", "k", "n00", "slow", "2000"]);
    assert!(eventually(10_000, || r.pending(&key) == 1));
    stop.store(true, SeqCst);
    let _ = t.join();
    let gone = Instant::now();
    for i in 1..20 {
        r.ask(&["XADD", &key, "*", "k", &format!("n{i:02}")]);
    }
    assert!(eventually(LEASE_MS * 4, || r.publish(&ch, "y") == 1), "nobody took over");
    eprintln!("taken over in {:?}", gone.elapsed());
    assert!(eventually(30_000, || kv(b, "feed").as_array().is_some_and(|a| a.len() == 40)), "{}", kv(b, "feed"));
    assert!(eventually(20_000, || r.pending(&key) == 0));
    assert!(eventually(20_000, || heard(b, "chat", "missed") == 2), "{}", kv(b, "chat"));
    // Google's comes again once nobody holds it.
    g.publish(b"n01", json!({}), "");
    assert!(eventually(60_000, || g.done().len() == 22), "{}", kv(b, "sales"));
    assert!(heard(b, "sales", "n00") >= 1 && heard(b, "sales", "n01") == 1, "{}", kv(b, "sales"));
    r.ask(&["DEL", &key]);
}

/// A pool for the whole fleet, and a source that must run on one node while
/// the other has every connection: it gets one, keeps it, counts against
/// `max`, and doesn't get in the way of the pool's other work. Its node (and
/// the pool's manager) goes, and all of it goes on.
#[test]
fn it_holds_one_of_the_fleets_connections() {
    let (Some(base), Ok(pg_url)) = (s3::S3::from_env(), std::env::var("COMBD_PG_TEST")) else {
        eprintln!("skipping: set COMBD_S3 and COMBD_PG_TEST");
        return;
    };
    let dir = store::tempdir::Dir::new();
    let certs = dir.0.join("certs");
    wire::make_certs(&certs, 2).unwrap();
    let bucket = s3::S3 { bucket: ready_bucket(&base), ..base.clone() };
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let regions: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("r{n}"))).collect();
    let (token, line) = admin::new_token(&["acme/*:*"]);
    let admin_port = free_ports(1)[0];
    let stops: Vec<Arc<AtomicBool>> = (0..2).map(|_| Arc::default()).collect();
    let nodes: Vec<u16> = (0..2u32)
        .map(|n| {
            let fc = fleet::FleetCfg { node: n, lease_ms: LEASE_MS, replicas: 0, s3: bucket.clone(), peers: peers.clone(), wire_port: wports[n as usize], wire_certs: Some(certs.clone()), insecure: false, upload_ms: 0, upload_bytes: 1 << 20, read_lease: true, regions: regions.clone(), place_ms: 0, areas: HashMap::new() };
            let c = http::Config { fleet: Some(fc), stop: stops[n as usize].clone(), ..cfg(&dir.0.join(format!("d{n}")), 2) };
            let admin = (n == 1).then(|| admin::AdminCfg { port: admin_port, public: false, tls: None, tokens: admin::parse_tokens(&line).unwrap(), builders: vec![] });
            let port = free_ports(1)[0];
            std::thread::spawn(move || http::serve_fleet_apps(&interp::Interp { max_pages: 16384 }, port, c, admin).unwrap());
            port
        })
        .collect();
    assert!(eventually(20_000, || TcpStream::connect(("127.0.0.1", admin_port)).is_ok()));
    for &p in &nodes {
        assert!(eventually(20_000, || TcpStream::connect(("127.0.0.1", p)).is_ok()));
        stat(p, "fences");
    }
    let tag = name("source");
    let url = format!("{pg_url}{}application_name={tag}", if pg_url.contains('?') { "&" } else { "?" });
    let src = store::tempdir::Dir::new();
    guest(&src.0);
    let deploy = |source: &str| {
        let app = APP.replace("name = \"sdk\"", "name = \"sdk\"\ndomains = [\"localhost\"]\n[vars]\nPG = { type = \"url\" }");
        std::fs::write(src.0.join("combd.toml"), format!("{app}[pool.main]\nmodule = \"combd:postgres\"\nurl = \"$PG\"\ncallers = [\"worker\"]\nmax = 2\n{source}")).unwrap();
        let (code, v) = admin::request(&format!("http://127.0.0.1:{admin_port}"), None, &token, "PUT", "/v1/apps/acme/sdk", &deploy::bundle(&src.0).unwrap()).unwrap();
        assert_eq!(code, 200, "{v}");
    };
    assert_eq!(admin::request(&format!("http://127.0.0.1:{admin_port}"), None, &token, "PUT", "/v1/apps/acme/sdk/vars", json!({ "PG": url }).to_string().as_bytes()).unwrap().0, 200);
    deploy("");
    let q = |p: u16, sql: &str| post(p, "/pg", json!({ "q": sql }));
    // (Slow ones, so each has a connection.)
    let two = |p: u16| {
        let all: Vec<_> = (0..2).map(|_| std::thread::spawn(move || post(p, "/pg", json!({ "q": "SELECT pg_sleep(0.5)::text" })).0)).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
    };
    let pg = Mutex::new(postgres::Client::connect(&pg_url, postgres::NoTls).unwrap());
    let count = |more: &str| -> i64 { pg.lock().unwrap().query_one(&format!("SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 {more}"), &[&tag]).unwrap().get(0) };
    // Node 1 has both.
    assert!(eventually(20_000, || two(nodes[1]) == [200; 2] && count("") == 2), "{:?} {}", q(nodes[1], "SELECT 1"), count(""));
    let ch = name("held");
    deploy(&format!("[durable.feed]\nmodule = \"combd:source\"\npool = \"main\"\nchannels = [\"{ch}\"]\nconsumer = \"worker\"\nplacement = \"pin\"\npin = \"r0\"\n"));
    assert!(eventually(40_000, || heard(nodes[1], "feed", "missed") == 1), "{} {}", kv(nodes[1], "feed"), count(""));
    // For longer than a lease of the pool's would go on being counted from
    // the wrong side: queries on both nodes, and never a third connection.
    let t = Instant::now();
    let mut n = 0;
    while t.elapsed() < Duration::from_secs(12) {
        for &p in &nodes {
            let (r, took) = timed(|| q(p, "SELECT 1"));
            assert!(r.0 == 200, "{r:?} after {took:?}");
        }
        assert!(count("") <= 2, "{} connections", count(""));
        n += 1;
    }
    eprintln!("{n} rounds");
    let tell = |m: &str| assert_eq!(pg.lock().unwrap().execute("SELECT pg_notify($1, $2)", &[&ch, &m]).unwrap(), 1);
    tell("hi");
    assert!(eventually(10_000, || heard(nodes[1], "feed", &format!("{ch}:hi")) == 1), "{}", kv(nodes[1], "feed"));
    assert_eq!(heard(nodes[1], "feed", "missed"), 1, "the same connection all along");
    stops[0].store(true, SeqCst);
    assert!(eventually(LEASE_MS * 6, || heard(nodes[1], "feed", "missed") == 2), "{}", kv(nodes[1], "feed"));
    tell("on");
    assert!(eventually(10_000, || heard(nodes[1], "feed", &format!("{ch}:on")) == 1), "{}", kv(nodes[1], "feed"));
    // The dead node's connection isn't counted for good.
    assert!(eventually(20_000, || q(nodes[1], "SELECT 1").0 == 200), "{:?}", q(nodes[1], "SELECT 1"));
    stops[1].store(true, SeqCst);
}

#[test]
fn a_manifest_says_what_a_source_takes() {
    let d = store::tempdir::Dir::new();
    std::fs::create_dir(d.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&d.0, "m"), b"\0asm\x01\0\0\0").unwrap();
    let write = |s: &str, more: &str| {
        std::fs::write(d.0.join("combd.toml"), format!("[app]\nname = \"a\"\n[vars]\nV = \"string\"\n[secrets]\n\"K?\" = \"google-key\"\n\"U?\" = {{ secret = \"u\", type = \"url\" }}\n[http.work]\nmodule = \"m\"\n[durable.box]\nmodule = \"m\"\nroutes = [\"/:id\"]\n[pool.redis]\nmodule = \"combd:redis\"\nurl = \"redis://h\"\nmax = 1\n[pool.pg]\nmodule = \"combd:postgres\"\nurl = \"postgres://h/x\"\ncallers = [\"box\"]\n[durable.s]\nmodule = \"combd:source\"\n{s}\n{more}\n")).unwrap();
        manifest::load(&d.0)
    };
    // Neither the pool nor the consumer needs a word of its own.
    let m = write("pool = \"redis\"\nchannels = [\"a\"]\nconsumer = \"work\"", "").unwrap().unwrap();
    assert_eq!((&m.processes["work"].callers, &m.pools["redis"].owners), (&vec!["s".to_string()], &vec!["s".to_string()]));
    let r = m.resolve(&Default::default()).unwrap();
    let cfg = crate::source::cfg("s", &r.processes).unwrap();
    assert_eq!((cfg.name.as_str(), cfg.pool.as_deref()), ("s", Some("redis")));
    // Google's: no pool, and its key is a secret.
    let subbed = "subscription = \"projects/acme.com:p-1/subscriptions/orders.v2\"\nconsumer = \"work\"\n";
    let with = "[pool.redis2]\nmodule = \"combd:redis\"\nurl = \"redis://h\"\ncallers = [\"box\"]";
    let m = write(&format!("{subbed}key = \"$K\""), "").err();
    assert_eq!(m.as_deref().map(|e| (e.lines().count(), e.contains("pool.redis.callers: required"))), Some((2, true)), "{m:?}");
    let k = |k: &str| format!("{subbed}key = \"{k}\"");
    for (s, why) in [
        (subbed.to_string(), "durable.s.key: a subscription needs one"),
        ("pool = \"redis\"\nstream = \"a\"\nconsumer = \"work\"\nkey = \"$K\"".into(), "nothing else has one"),
        (k("host"), "must come from the app's [secrets]"),
        (k("{the key itself}"), "must come from the app's [secrets]"),
        (k("$V"), "must come from the app's [secrets]"),
        (k("$NOPE"), "isn't declared"),
        (k("$U"), "wants"),
        (format!("{}\npool = \"redis\"", k("$K")), "it has no pool"),
        (format!("{}\nstream = \"a\"", k("$K")), "say what to take"),
        (format!("{}\ngroup = \"a\"", k("$K")), "it goes with a stream"),
        (k("$K").replace("projects/", "/projects/"), "doesn't match"),
        (k("$K").replace("orders.v2", "../../x"), "doesn't match"),
        (k("$K").replace("orders.v2", "orders:pull?a=b"), "doesn't match"),
        (k("$K").replace("orders.v2", "orders\\r\\nx"), "doesn't match"),
        (k("$K").replace("projects/acme", "projects/evil.example/x?acme"), "doesn't match"),
    ] {
        let e = write(&s, with).err().unwrap_or_else(|| panic!("{s} was taken"));
        assert!(e.contains(why) && !e.contains("the key itself"), "want {why:?} for {s:?}: {e}");
    }
    // To an object, and an environment with a stream of its own.
    let m = write("pool = \"redis\"\nstream = \"a\"\ngroup = \"g\"\nconsumer = \"box\"\nid = \"one\"", "[env.b]\ndomains = [\"b.test\"]\n[env.b.pool.redis]\nurl = \"redis://b\"\n[env.b.pool.pg]\nurl = \"postgres://b/x\"\n[env.b.durable.s]\nstream = \"b\"\n[http.z]\nmodule = \"m\"\nroutes = [\"/z/x\"]");
    assert!(m.as_ref().is_err_and(|e| e.contains("http.work: nothing can reach it") && e.lines().count() == 2), "{m:?}");
    let many: String = (0..crate::source::MAX_PER_APP).map(|i| format!("[durable.s{i}]\nmodule = \"combd:source\"\npool = \"pg\"\nchannels = [\"a\"]\nconsumer = \"work\"\n")).collect();
    let long = "x".repeat(64);
    for (s, more, why) in [
        ("", "", "durable.s.pool: required"),
        ("pool = \"redis\"\nconsumer = \"work\"", "", "say what to take"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]\nstream = \"b\"", "", "say what to take"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]\ngroup = \"b\"", "", "it goes with a stream"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = []", "", "want 1 to 100 of them"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = \"a\"", "", "want a list of text"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [1]", "", "want a list of text"),
        ("pool = \"nope\"\nconsumer = \"work\"\nchannels = [\"a\"]", "", "want a pool of the app's"),
        ("pool = \"redis\"\nconsumer = \"nope\"\nchannels = [\"a\"]", "", "want an http or a durable process"),
        ("pool = \"redis\"\nconsumer = \"s\"\nchannels = [\"a\"]", "", "want an http or a durable process"),
        ("pool = \"redis\"\nconsumer = \"box\"\nchannels = [\"a\"]", "", "which object gets the messages"),
        ("pool = \"redis\"\nconsumer = \"box\"\nid = \"a/b\"\nchannels = [\"a\"]", "", "doesn't match"),
        ("pool = \"redis\"\nconsumer = \"work\"\nid = \"a\"\nchannels = [\"a\"]", "", "only a durable one"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]\ncallers = [\"box\"]", "", "nothing calls a source"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]\nmax_concurrency = 251", "", "251 is outside 1 to 250"),
        ("pool = \"pg\"\nconsumer = \"work\"\nstream = \"a\"", "", "channels only"),
        ("pool = \"pg\"\nconsumer = \"work\"\nchannels = [\"a\"]\npatterns = [\"a*\"]", "", "channels only"),
        (&format!("pool = \"pg\"\nconsumer = \"work\"\nchannels = [\"{long}\"]"), "", "at 63 bytes"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]", "[durable.t]\nmodule = \"combd:source\"\npool = \"redis\"\nconsumer = \"work\"\nstream = \"a\"", "want 2 at least"),
        ("pool = \"redis\"\nconsumer = \"work\"\nchannels = [\"a\"]", &many, "21 sources: at most 20"),
    ] {
        let e = write(s, more).err().unwrap_or_else(|| panic!("{s} was taken"));
        assert!(e.contains(why), "want {why:?} for {s:?}: {e}");
    }
    // A pool nobody names still needs its callers.
    assert!(write("pool = \"pg\"\nchannels = [\"a\"]\nconsumer = \"work\"", "").unwrap_err().contains("pool.redis.callers: required"));
}
