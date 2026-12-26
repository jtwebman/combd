//! Durable sends, through real nodes: guest-sdk's objects post messages to
//! each other and to a worker.

use super::sdk::{app, get, post, GUEST_SDK};
use super::*;
use serde_json::{json, Value};

fn node() -> (u16, impl Sized) {
    app("guest-sdk", "guest", Some(GUEST_SDK))
}

fn to(id: &str, path: &str) -> Value {
    json!({ "to": "object", "id": id, "method": "POST", "path": path })
}

pub(super) fn kv(port: u16, id: &str) -> Value {
    get(port, &format!("/o/{id}/kv")).1
}

pub(super) fn becomes(port: u16, id: &str, want: Value) {
    assert!(eventually(20_000, || kv(port, id) == want), "{id}: {}, want {want}", kv(port, id));
}

#[test]
fn a_message_is_done_once() {
    let (port, _keep) = node();
    // More than go with one commit, each done once.
    let many: Vec<Value> = (0..250).map(|i| to("b", &format!("/take?as=m{i:03}"))).collect();
    let (st, ids) = post(port, "/o/a/post", json!(many));
    assert_eq!((st, ids[0].as_u64(), ids[249].as_u64()), (200, Some(1), Some(250)));
    becomes(port, "b", json!((0..250).map(|i| json!([format!("m{i:03}"), 1])).collect::<Vec<_>>()));
    // One that's refused comes again until it isn't.
    post(port, "/o/a/post", json!([to("c", "/take?as=x&fail=1")]));
    becomes(port, "c", json!([["x", 2]]));
    // Its sender didn't wait long enough: it comes again, and isn't done again.
    let mut slow = to("d", "/slow");
    slow["timeout_ms"] = 200.into();
    post(port, "/o/a/post", json!([slow]));
    becomes(port, "d", json!([["slow", 1]]));
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(kv(port, "d"), json!([["slow", 1]]));
    // To itself, too.
    post(port, "/o/e/post", json!([to("e", "/take?as=me")]));
    becomes(port, "e", json!([["me", 1]]));
}

#[test]
fn a_request_that_fails_sends_nothing() {
    let (port, _keep) = node();
    assert_eq!(post(port, "/o/a/post?crash=1", json!([to("b", "/take?as=x")])).0, 500);
    assert_eq!(post(port, "/o/a/post", json!([{ "id": "b" }])).0, 500, "no \"to\"");
    post(port, "/o/a/post", json!([to("b", "/take?as=y")]));
    becomes(port, "b", json!([["y", 1]]));
}

#[test]
fn a_message_given_up_on_is_told() {
    let (port, _keep) = node();
    let mut all = [to("b", "/take?as=x&fail=9"), json!({ "to": "nobody", "path": "/n" })];
    all[0]["max_retries"] = 1.into();
    all[1]["max_retries"] = 0.into();
    post(port, "/o/a/post", json!(all));
    becomes(port, "a", json!([["unsent /n 0 1", 1], ["unsent /take?as=x&fail=9 500 2", 1]]));
    assert_eq!(kv(port, "b"), json!([["x", 2]]));
}

#[test]
fn a_worker_can_tell_a_repeat() {
    let (port, _keep) = node();
    // It fails the first: the second has the same id.
    post(port, "/o/a/post", json!([{ "to": "worker", "path": "/told" }]));
    becomes(port, "told", json!([["Some(1)", 2]]));
    // A client can't make one up.
    let r = ask(port, "POST /o/b/take?as=x HTTP/1.1\r\nhost: x\r\ncombd-message-id: 1\r\ncombd-message-from: a\r\ncombd-message-low: 1\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
    assert!(r.starts_with("HTTP/1.1 500"), "{r}");
}

/// A message that's refused (no `id`) was tried once each time, and told of
/// once: not again when the call it never made would have timed out.
#[test]
fn a_refused_message_is_answered_once() {
    let (port, _keep) = node();
    post(port, "/o/a/post", json!([{ "to": "object", "path": "/take?as=x", "timeout_ms": 1500, "max_retries": 1 }]));
    becomes(port, "a", json!([["unsent /take?as=x 0 2", 1]]));
}

/// Timers: messages to itself, for later, each once and in its own time. Its
/// process needn't be in its own `callers`.
#[test]
fn an_object_has_many_timers() {
    let m = GUEST_SDK.replace("callers = [\"worker\", \"object\"]\nfetch", "callers = [\"worker\"]\nfetch");
    assert_ne!(m, GUEST_SDK);
    let (port, _keep) = app("guest-sdk", "guest", Some(&m));
    let at = |ms: u64, k: &str| json!({ "self": true, "method": "POST", "path": format!("/take?as={k}"), "delay_ms": ms });
    let t = Instant::now();
    let (_, ids) = post(port, "/o/a/post", json!([at(1500, "third"), at(500, "first"), at(1000, "never"), at(900, "second")]));
    assert_eq!(post(port, &format!("/o/a/unsend?id={}", ids[2]), json!(null)).1, true);
    // (A busy machine may not look between two of them. What it does see is
    // in order, and none is early.)
    let all = [json!(["first", 1]), json!(["second", 1]), json!(["third", 1])];
    assert!(eventually(20_000, || {
        let got = kv(port, "a").as_array().unwrap().clone();
        assert!(all.starts_with(&got), "{got:?}");
        assert!(got.len() < 3 || t.elapsed() >= Duration::from_millis(1500), "early");
        got.len() == 3
    }), "{}", kv(port, "a"));
    assert_eq!(post(port, &format!("/o/a/unsend?id={}", ids[1]), json!(null)).1, false, "it's gone already");
    // Itself, and no other of its process.
    post(port, "/o/a/post", json!([{ "to": "object", "id": "b", "path": "/take?as=x", "max_retries": 0 }]));
    assert!(eventually(10_000, || kv(port, "a").to_string().contains("unsent /take?as=x 0 1")), "{}", kv(port, "a"));
    assert_eq!(kv(port, "b"), json!([]));
}

#[test]
fn an_object_knows_its_id() {
    let (port, _keep) = node();
    let long = "x".repeat(300);
    for id in ["a", "b.7", &long] {
        let (status, r) = post(port, "/call", json!({ "to": "object", "id": id, "method": "GET", "path": "/id" }));
        assert_eq!((status, r["body"].as_str()), (200, Some(&json!(id).to_string()[..])));
    }
}

fn ask(port: u16, req: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

/// The guest's app, for nodes of one's own.
fn guest() -> (app::App, store::tempdir::Dir) {
    let dir = store::tempdir::Dir::new();
    std::fs::write(dir.0.join("combd.toml"), "[app]\nname = \"sdk\"\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\ncallers = [\"object\"]\n").unwrap();
    std::fs::create_dir(dir.0.join("modules")).unwrap();
    let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
    std::fs::copy(built, manifest::module_path(&dir.0, "guest")).unwrap();
    let (a, _) = http::load_app(&interp::Interp { max_pages: 16384 }, &dir.0).unwrap();
    (a, dir)
}

#[test]
fn a_message_outlives_its_node() {
    let data = store::tempdir::Dir::new();
    let node = || {
        let (a, dir) = guest();
        (server_app(interp::Interp { max_pages: 16384 }, cfg(&data.0, 1), move |_| a), dir)
    };
    let ((port, stop, t), _d) = node();
    let mut late = to("b", "/take?as=x");
    late["delay_ms"] = 1500.into();
    assert_eq!(post(port, "/o/a/post", json!([late])).0, 200);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    let ((port, ..), _d) = node();
    becomes(port, "b", json!([["x", 1]]));
}

/// In a fleet: node 0 takes the message and goes; node 1 finds it by the
/// alarm index, and sends it.
#[test]
fn a_message_outlives_its_node_in_a_fleet() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let mut keep = vec![];
    let mut node = |n: own::Node| {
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
        let (a, d) = guest();
        keep.push(d);
        server_app(interp::Interp { max_pages: 16384 }, http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 1) }, move |_| a)
    };
    let (a, stop, t) = node(0);
    let (b, _, _) = node(1);
    let now = [to("b", "/take?as=now"), to("c", "/take?as=again&fail=1")];
    assert!(eventually(60_000, || post(a, "/o/a/post", json!([])).0 == 200));
    assert_eq!(post(a, "/o/a/post", json!(now)).0, 200);
    becomes(b, "b", json!([["now", 1]]));
    becomes(b, "c", json!([["again", 2]]));
    let mut late = to("b", "/take?as=late");
    late["delay_ms"] = 2000.into();
    assert_eq!(post(a, "/o/a/post", json!([late])).0, 200);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
    becomes(b, "b", json!([["late", 1], ["now", 1]]));
}

/// An app taken down leaves its objects' storage behind, alarms and all.
/// Nobody else's code runs on it, and when the app is back, so are they.
#[test]
fn an_app_taken_down_leaves_its_objects_alone() {
    let root = store::tempdir::Dir::new();
    // The first app, whose first process is the node's first.
    let make = |name: &str| {
        let d = root.0.join(name);
        std::fs::create_dir_all(d.join("modules")).unwrap();
        std::fs::copy(GUEST, manifest::module_path(&d, "m")).unwrap();
        std::fs::write(d.join("combd.toml"), format!("[app]\nname = \"{name}\"\ndomains = [\"{name}.test\"]\n[durable.room]\nmodule = \"m\"\nroutes = [\"/room/:id/*\"]\n")).unwrap();
        d
    };
    let (a, b) = (make("aa"), make("bb"));
    let eng = interp::Interp { max_pages: 16384 };
    let (first, _) = http::load_app(&eng, &a).unwrap();
    let live = std::sync::Arc::new(http::Live::new(first));
    http::deploy_dir(&eng, &live, "local", &b).unwrap();
    let data = store::tempdir::Dir::new();
    let port = free_ports(1)[0];
    let (l2, c) = (live.clone(), cfg(&data.0, 1));
    std::thread::spawn(move || http::serve_live(&interp::Interp { max_pages: 16384 }, &l2, port, c));
    assert!(eventually(2000, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
    let to_b = |method: &str, path: &str, body: &str| ask(port, &format!("{method} {path} HTTP/1.1\r\nhost: bb.test\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len()));
    let r = to_b("POST", "/room/x/alarm", "1500");
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let next = live.now().with_apps(&[], &[("local".into(), "bb".into())]).unwrap();
    live.swap(next);
    std::thread::sleep(Duration::from_millis(3500));
    let path = store::path_for(&data.0.join("objects"), "local/bb/room/x");
    let fired = || {
        let db = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.query_row("SELECT v FROM kv WHERE k = 'alarms'", [], |r| r.get::<_, i64>(0)).unwrap_or(0)
    };
    assert_eq!(fired(), 0, "another app's code ran on it");
    assert!(to_b("GET", "/room/x/alarms", "").starts_with("HTTP/1.1 404"));
    // Back: its alarm is still there, and it's late.
    http::deploy_dir(&eng, &live, "local", &b).unwrap();
    assert!(eventually(15_000, || to_b("GET", "/room/x/alarms", "").contains("\"fired\":1")), "{}", to_b("GET", "/room/x/alarms", ""));
}

/// A cell that won't start is a 500 at once in a fleet too, and its object
/// takes the next request: the core must hear that the first one ended.
#[test]
fn a_cell_that_wont_start_says_so_in_a_fleet() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    // The clock starts once the bucket is there: a store that has just
    // started can take seconds to make one.
    let bucket = ready_bucket(&base);
    let late = host::now_ms() + 8000;
    let wasm = wat::parse_str(format!(
        r#"(module (import "combd" "now_ms" (func $now (result i64))) (memory (export "memory") 2)
        (func (export "_initialize") (if (i64.gt_s (call $now) (i64.const {late})) (then unreachable)))
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "release") (param i32 i32))
        (func (export "handle") (param i32 i32) (result i64) (i64.const 6))
        (data (i32.const 0) "200 ok"))"#
    ))
    .unwrap();
    let dir = store::tempdir::Dir::new();
    std::fs::create_dir(dir.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&dir.0, "m"), wasm).unwrap();
    std::fs::write(dir.0.join("combd.toml"), "[app]\nname = \"late\"\n[durable.o]\nmodule = \"m\"\nroutes = [\"/o/:id/*\"]\n").unwrap();
    let (a, _) = http::load_app(&interp::Interp { max_pages: 16384 }, &dir.0).unwrap();
    wire::make_certs(&dir.0.join("certs"), 1).unwrap();
    let wire_port = free_ports(1)[0];
    let fc = fleet::FleetCfg {
        node: 0,
        lease_ms: LEASE_MS,
        replicas: 0,
        s3: s3::S3 { bucket, ..base },
        peers: HashMap::from([(0, format!("127.0.0.1:{wire_port}"))]),
        wire_port,
        wire_certs: Some(dir.0.join("certs")),
        insecure: false,
        upload_ms: 0,
        upload_bytes: 1 << 20,
        read_lease: true,
        regions: HashMap::new(),
        place_ms: 0,
        areas: HashMap::new(),
    };
    let (port, ..) = server_app(interp::Interp { max_pages: 16384 }, http::Config { fleet: Some(fc), ..cfg(&dir.0.join("d"), 1) }, move |_| a);
    assert!(eventually(7000, || http(port, "GET", "/o/a/x", "").0 == 200), "before then, it starts");
    std::thread::sleep(Duration::from_millis((late - host::now_ms()).max(0) as u64 + 100));
    for _ in 0..3 {
        let t = Instant::now();
        assert_eq!((http(port, "GET", "/o/b/x", "").0, t.elapsed() < Duration::from_secs(5)), (500, true), "after {:?}", t.elapsed());
    }
}
