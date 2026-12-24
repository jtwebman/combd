//! Objects that take other requests while one waits (`max_concurrent` on a
//! durable process), through real nodes: guest-many's.

use super::sdk::{app, get, post};
use super::*;
use serde_json::{json, Value};

const MANY: &str = r#"
[app]
name = "many"
[secrets]
PG_URL = { secret = "pg-url", type = "url" }
REDIS_URL = { secret = "redis-url", type = "url" }
[http.worker]
module = "guest"
routes = ["/wait/*"]
callers = ["object"]
max_concurrent = 1000
[durable.object]
module = "guest"
routes = ["/o/:id/*"]
callers = ["worker", "object"]
max_concurrent = 8
[pool.main]
module = "combd:postgres"
url = "$PG_URL"
callers = ["object"]
[pool.cache]
module = "combd:redis"
url = "$REDIS_URL"
callers = ["object"]
"#;

fn node() -> (u16, impl Sized) {
    app("guest-many", "guest", Some(MANY))
}

/// `object`'s kept counts, `{k: v}`.
fn kv(port: u16, id: &str) -> Value {
    let rows = get(port, &format!("/o/{id}/kv")).1;
    rows.as_array().map_or(rows.clone(), |rows| rows.iter().map(|r| (r[0].as_str().unwrap().to_string(), r[1].clone())).collect::<serde_json::Map<_, _>>().into())
}

fn becomes(port: u16, id: &str, want: Value) {
    assert!(eventually(20_000, || kv(port, id) == want), "{id}: {}, want {want}", kv(port, id));
}

fn go(port: u16, method: &'static str, path: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = path.to_string();
    std::thread::spawn(move || http(port, method, &path, ""))
}

fn to(id: &str, path: &str) -> Value {
    json!({ "to": "object", "id": id, "method": "POST", "path": path })
}

/// The app, for nodes of one's own.
fn guest(dir: &std::path::Path, max: usize) -> std::path::PathBuf {
    let d = dir.join(format!("app{max}"));
    std::fs::create_dir_all(d.join("modules")).unwrap();
    let toml = MANY.split("[pool.main]").next().unwrap().replace("max_concurrent = 8", &format!("max_concurrent = {max}"));
    let toml = toml.replace("[secrets]\nPG_URL = { secret = \"pg-url\", type = \"url\" }\nREDIS_URL = { secret = \"redis-url\", type = \"url\" }\n", "");
    std::fs::write(d.join("combd.toml"), toml).unwrap();
    let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-many/target/wasm32-unknown-unknown/release")).expect("build guest-many first").flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
    std::fs::copy(built, manifest::module_path(&d, "guest")).unwrap();
    d
}

fn load(d: &std::path::Path) -> app::App {
    http::load_app(&interp::Interp { max_pages: 16384 }, d).unwrap_or_else(|e| panic!("{e}")).0
}

/// Others run while one waits, up to `max_concurrent`; each write from
/// before a wait is there for them.
#[test]
fn others_run_while_one_waits() {
    let (port, _keep) = node();
    let slow = go(port, "POST", "/o/a/two?ms=2000&as=slow");
    assert!(eventually(1500, || kv(port, "a") == json!({ "slow before": 1 })), "{}", kv(port, "a"));
    assert_eq!(post(port, "/o/a/count?as=quick", json!("")).0, 200);
    assert_eq!(kv(port, "a"), json!({ "quick": 1, "slow before": 1 }), "it still waits");
    assert_eq!(slow.join().unwrap().0, 200);
    assert_eq!(kv(port, "a"), json!({ "quick": 1, "slow after": 1, "slow before": 1 }));
    // No more than the manifest says, and none is lost.
    let all: Vec<_> = (0..30).map(|i| go(port, "POST", &format!("/o/b/two?ms=100&as={i}"))).collect();
    assert!(all.into_iter().all(|t| t.join().unwrap().0 == 200));
    assert_eq!(kv(port, "b").as_object().unwrap().len(), 60);
    assert_eq!(get(port, "/o/b/seen").1["most"], 8);
    // Work after the answer.
    assert_eq!(http(port, "POST", "/o/c/later?ms=300&as=done", "").0, 200);
    becomes(port, "c", json!({ "done": 1 }));
}

/// The output gate, with a slow disk: a call made at a wait leaves only
/// once what the object wrote is on disk, by this request or another it may
/// have read from.
#[test]
fn a_call_waits_for_the_fsync() {
    const GATE: Duration = Duration::from_secs(3);
    let dir = store::tempdir::Dir::new();
    let a = load(&guest(&dir.0, 8));
    let (port, _, _) = server_app(interp::Interp { max_pages: 16384 }, http::Config { sync_delay: GATE, ..cfg(&dir.0.join("data"), 1) }, move |_| a);
    let ms = GATE.as_millis() as i64;
    let at = |r: (u16, String)| r.1.parse::<i64>().unwrap_or_else(|_| panic!("{r:?}"));
    assert_eq!(http(port, "POST", "/o/a/count", "").0, 200);
    let t = host::now_ms();
    let asked = at(http(port, "POST", "/o/a/two", ""));
    assert!(asked - t >= ms, "its call left {} ms after it began", asked - t);
    // Nothing's pending: a call from a read goes right out.
    let t = host::now_ms();
    let asked = at(http(port, "GET", "/o/a/ask", ""));
    assert!(asked - t < ms * 5 / 6, "a call with nothing to wait for took {} ms", asked - t);
    // A read behind another's write: its call waits for that write.
    let t = host::now_ms();
    let w = Sent::new(port, "POST", "/o/a/count", "");
    has_read(port);
    let asked = at(http(port, "GET", "/o/a/ask", ""));
    assert!(asked - t >= ms, "a call left {} ms after a write it may have seen", asked - t);
    assert_eq!(w.answer().0, 200);
}

/// A crash fails every request that's part-way and undoes only the stretch
/// it was in. The next gets a fresh cell.
#[test]
fn a_crash_takes_those_part_way() {
    let (port, _keep) = node();
    let other = go(port, "POST", "/o/a/two?ms=3000&as=other");
    assert!(eventually(2000, || kv(port, "a") == json!({ "other before": 1 })));
    let r = http(port, "POST", "/o/a/panic?ms=100&as=p", "");
    assert_eq!(r, (500, "{\"error\":\"the cell crashed\"}".into()));
    assert_eq!(other.join().unwrap(), (500, "{\"error\":\"the cell crashed\"}".into()));
    assert_eq!(kv(port, "a"), json!({ "other before": 1, "p before": 1 }));
    // What the crashed one waited on comes back to nobody.
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(kv(port, "a"), json!({ "other before": 1, "p before": 1 }));
    // A wait that would hold the transaction open isn't for here.
    assert_eq!(http(port, "POST", "/o/a/block", "").0, 500);
    assert_eq!(http(port, "POST", "/o/a/two?as=z", "").0, 200);
}

/// A durable send that comes again while the first is part-way isn't done
/// twice; one cut off halfway is done again, from the top.
#[test]
fn a_message_is_finished_once() {
    let (port, _keep) = node();
    // Its sender waits 300 ms, and sends it again 1 s on: still at work.
    let mut slow = to("b", "/take?as=slow&ms=2000");
    slow["timeout_ms"] = 300.into();
    assert_eq!(post(port, "/o/a/post", json!([slow])).0, 200);
    becomes(port, "b", json!({ "slow first": 1, "slow last": 1 }));
    std::thread::sleep(Duration::from_millis(5000));
    assert_eq!(kv(port, "b"), json!({ "slow first": 1, "slow last": 1 }));
    post(port, "/o/a/post", json!([to("c", "/take?as=x&ms=200&die=1")]));
    becomes(port, "c", json!({ "x first": 2, "x last": 1 }));
    // One given up on is told of, once.
    post(port, "/o/d/post", json!([{ "to": "nobody", "path": "/", "max_retries": 0 }]));
    becomes(port, "d", json!({ "unsent first": 1, "unsent last": 1 }));
}

/// An alarm is kept until its handler is done, and fires again if it
/// crashes halfway. One set meanwhile fires after it.
#[test]
fn an_alarm_is_kept_until_its_done() {
    let (port, _keep) = node();
    post(port, "/o/a/alarm?ms=300&as=die", json!(""));
    becomes(port, "a", json!({ "alarm first": 2, "alarm last": 1 }));
    post(port, "/o/b/alarm?ms=1000&as=again", json!(""));
    assert!(eventually(900, || kv(port, "b") == json!({ "alarm first": 1 })));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(kv(port, "b"), json!({ "alarm first": 1 }), "one handler at a time");
    becomes(port, "b", json!({ "alarm first": 2, "alarm last": 2 }));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(kv(port, "b"), json!({ "alarm first": 2, "alarm last": 2 }), "and no more");
    // A beat waits for the one before.
    post(port, "/o/c/tick?ms=50", json!(""));
    becomes(port, "c", json!({ "tick first": 1, "tick last": 1 }));
}

/// A socket's messages may overtake each other. What's sent before the
/// handshake is answered waits for it.
#[test]
fn sockets_while_others_wait() {
    let (port, _keep) = node();
    let refused = Ws::open(port, "/o/r/no").err().unwrap();
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    let mut a = Ws::open(port, "/o/r/ws").unwrap();
    assert_eq!((a.recv_text(), a.recv_text()), ("early".into(), "late".into()));
    a.text("1500");
    a.text("quick");
    assert_eq!((a.recv_text(), a.recv_text()), ("quick".into(), "1500".into()));
    a.send(8, &4321u16.to_be_bytes());
    becomes(port, "r", json!({ "closed 4321": 1 }));
}

/// One that takes too long gets a 504, as an event cell's does, and the
/// rest go on.
#[test]
fn a_request_that_takes_too_long() {
    let (port, _keep) = node();
    let slow = go(port, "POST", "/o/a/two?ms=29000&as=a");
    let over = go(port, "GET", "/wait/100000");
    let late = go(port, "POST", "/o/b/two?ms=200000&as=b");
    assert_eq!(slow.join().unwrap().0, 200);
    let (st, _) = late.join().unwrap();
    // (Its call gave up at 30 s too: either may come first.)
    assert!(st == 504 || st == 200, "{st}");
    assert_eq!(over.join().unwrap().0, 504);
    assert_eq!(http(port, "POST", "/o/b/count", "").0, 200);
}

/// A connection of its own, held over its waits, and closed at its end.
#[test]
fn a_transaction_elsewhere() {
    if std::env::var("COMBD_PG_TEST").is_err() {
        eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
        return;
    }
    let (port, _keep) = node();
    let all: Vec<_> = (0..20).map(|_| go(port, "POST", "/o/a/pg")).collect();
    for t in all {
        assert_eq!(t.join().unwrap(), (200, "[[7]]".into()));
    }
    assert_eq!(kv(port, "a"), json!({ "asked": 20, "told": 20 }));
}

/// A deploy: those part-way finish on the code they began on, and the next
/// gets the new.
#[test]
fn a_deploy_lets_them_finish() {
    let dir = store::tempdir::Dir::new();
    let eng = interp::Interp { max_pages: 16384 };
    let (old, new) = (guest(&dir.0, 8), guest(&dir.0, 4));
    let live = std::sync::Arc::new(http::Live::new(load(&old)));
    let port = free_ports(1)[0];
    let (l2, c) = (live.clone(), cfg(&dir.0.join("data"), 1));
    std::thread::spawn(move || http::serve_live(&interp::Interp { max_pages: 16384 }, &l2, port, c));
    assert!(eventually(2000, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
    let slow = go(port, "POST", "/o/a/two?ms=1500&as=slow");
    assert!(eventually(1200, || kv(port, "a") == json!({ "slow before": 1 })));
    http::deploy_dir(&eng, &live, "local", &new).unwrap();
    let next = go(port, "GET", "/o/a/seen");
    assert_eq!(slow.join().unwrap().0, 200);
    let seen: Value = serde_json::from_str(&next.join().unwrap().1).unwrap();
    assert_eq!(seen, json!({ "most": 1, "hits": 1 }), "a cell of the new version");
    // A module that can't wait is refused before it goes live.
    let toml = std::fs::read_to_string(new.join("combd.toml")).unwrap();
    std::fs::write(new.join("combd.toml"), toml.replacen("[durable.object]\nmodule = \"guest\"", "[durable.object]\nmodule = \"classic\"", 1)).unwrap();
    std::fs::copy(GUEST, manifest::module_path(&new, "classic")).unwrap();
    let e = http::deploy_dir(&eng, &live, "local", &new).unwrap_err().to_string();
    assert!(e.contains("max_concurrent"), "{e}");
}

/// The node stops with an alarm's handler and a message part-way: both are
/// done after it starts again.
#[test]
fn work_part_way_outlives_its_node() {
    let dir = store::tempdir::Dir::new();
    let d = guest(&dir.0, 8);
    let node = || {
        let a = load(&d);
        server_app(interp::Interp { max_pages: 16384 }, cfg(&dir.0.join("data"), 1), move |_| a)
    };
    let (port, stop, t) = node();
    part_way(port);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    let (port, ..) = node();
    finished(port);
}

fn part_way(port: u16) {
    assert_eq!(post(port, "/o/a/alarm?ms=2500", json!("")).0, 200);
    assert_eq!(post(port, "/o/a/post", json!([to("b", "/take?as=m&ms=2500")])).0, 200);
    let _two = go(port, "POST", "/o/c/two?ms=2500&as=c");
    assert!(eventually(2000, || kv(port, "a") == json!({ "alarm first": 1 }) && kv(port, "b") == json!({ "m first": 1 }) && kv(port, "c") == json!({ "c before": 1 })), "{} {}", kv(port, "a"), kv(port, "b"));
}

fn finished(port: u16) {
    becomes(port, "a", json!({ "alarm first": 2, "alarm last": 1 }));
    becomes(port, "b", json!({ "m first": 2, "m last": 1 }));
    // Its client heard nothing, and nobody asked again: what it wrote before
    // its call left is there.
    becomes(port, "c", json!({ "c before": 1 }));
}

/// The same in a fleet: node 1 takes them over.
#[test]
fn work_part_way_is_taken_over() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let d = guest(&dir.0, 8);
    let node = |n: own::Node| {
        let fc = fleet::FleetCfg {
            node: n,
            lease_ms: LEASE_MS,
            replicas: 0,
            s3: s3::S3 { bucket: bucket.clone(), ..base.clone() },
            peers: peers.clone(),
            wire_port: wports[n as usize],
            wire_certs: Some(dir.0.join("certs")),
            insecure: false,
            upload_ms: 0,
            upload_bytes: 1 << 20,
            read_lease: true,
            regions: HashMap::new(),
            place_ms: 0,
            areas: HashMap::new(),
        };
        let a = load(&d);
        server_app(interp::Interp { max_pages: 16384 }, http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 1) }, move |_| a)
    };
    let (a, stop, t) = node(0);
    let (b, _, _) = node(1);
    assert!(eventually(60_000, || post(a, "/o/w/count", json!("")).0 == 200));
    // Many at once, crashes, repeats, sockets, and alarms, as alone.
    let all: Vec<_> = (0..20).map(|i| go(a, "POST", &format!("/o/n/two?ms=100&as={i}"))).collect();
    assert!(all.into_iter().all(|t| t.join().unwrap().0 == 200));
    assert_eq!(kv(b, "n").as_object().unwrap().len(), 40);
    assert_eq!(http(a, "POST", "/o/p/panic?ms=100&as=p", ""), (500, "{\"error\":\"the cell crashed\"}".into()));
    assert_eq!(kv(a, "p"), json!({ "p before": 1 }));
    post(a, "/o/q/alarm?ms=300&as=die", json!(""));
    becomes(a, "q", json!({ "alarm first": 2, "alarm last": 1 }));
    let mut slow = to("s", "/take?as=slow&ms=2000");
    slow["timeout_ms"] = 300.into();
    post(a, "/o/w/post", json!([slow]));
    becomes(a, "s", json!({ "slow first": 1, "slow last": 1 }));
    let mut ws = Ws::open(a, "/o/r/ws").unwrap();
    assert_eq!((ws.recv_text(), ws.recv_text()), ("early".into(), "late".into()));
    ws.text("1500");
    ws.text("quick");
    assert_eq!((ws.recv_text(), ws.recv_text()), ("quick".into(), "1500".into()));
    // Slow enough that node 0 goes with them part-way.
    part_way(a);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    finished(b);
}
