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

fn kv(port: u16, id: &str) -> Value {
    get(port, &format!("/o/{id}/kv")).1
}

fn becomes(port: u16, id: &str, want: Value) {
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
