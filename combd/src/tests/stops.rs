//! `stop_on_timeout` through real nodes: a `call` to each kind of process
//! that gives up on it, with the option and without. (Each kind's cells, by
//! hand and at random: `cells/stops.rs`. CPU workers: `cpu.rs`.)

use super::sdk::{get, post};
use super::*;
use crate::sim::Rng;
use serde_json::{json, Value};

const APP: &str = r#"
[app]
name = "x"
[http.worker]
module = "sdk"
routes = ["/call"]
callers = ["worker", "plain", "one", "many"]
max_concurrent = 1000
[http.plain]
module = "plain"
callers = ["worker"]
[durable.one]
module = "sdk"
routes = ["/one/:id/*"]
callers = ["worker", "plain"]
[durable.many]
module = "many"
routes = ["/many/:id/*"]
callers = ["worker"]
max_concurrent = 8
"#;

/// A classic worker: it waits 1.5 s, and leaves its mark.
fn plain() -> Vec<u8> {
    let calls = [r#"{"to":"worker","method":"GET","path":"/sleep/1500"}"#, r#"{"to":"one","id":"marks","method":"POST","path":"/count?as=plain"}"#];
    let [(a, x), (b, y)] = calls.map(|c| (c.len(), c.replace('"', "\\22")));
    wat::parse_str(format!(
        r#"(module
        (import "combd" "call" (func $call (param i32 i32) (result i32)))
        (memory (export "memory") 2)
        (data (i32.const 0) "200 done") (data (i32.const 100) "{x}") (data (i32.const 500) "{y}")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "handle") (param i32 i32) (result i64)
          (drop (call $call (i32.const 100) (i32.const {a})))
          (drop (call $call (i32.const 500) (i32.const {b})))
          (i64.const 8)))"#
    ))
    .unwrap()
}

/// The app's folder in `dir`.
fn made(dir: &std::path::Path) -> std::path::PathBuf {
    let d = dir.join("app");
    std::fs::create_dir_all(d.join("modules")).unwrap();
    std::fs::write(d.join("combd.toml"), APP).unwrap();
    for (name, wasm) in [("sdk", cells::tests::built("guest-sdk")), ("many", cells::tests::built("guest-many")), ("plain", plain())] {
        std::fs::write(manifest::module_path(&d, name), wasm).unwrap();
    }
    d
}

fn load(d: &std::path::Path) -> app::App {
    http::load_app(&streams::interp(), d).unwrap_or_else(|e| panic!("{e}")).0
}

/// What came of a call: its status, or "timeout" and the like.
fn call(port: u16, to: &str, id: Option<&str>, path: &str, timeout_ms: u64, stop: Option<bool>) -> String {
    let mut v = json!({ "to": to, "method": "POST", "path": path, "timeout_ms": timeout_ms });
    if let Some(id) = id {
        v["id"] = id.into();
    }
    if let Some(stop) = stop {
        v["stop_on_timeout"] = stop.into();
    }
    let (_, r) = post(port, "/call", v);
    r["error"].as_str().map_or_else(|| r["status"].to_string(), String::from)
}

/// An object's marks, by key.
fn marks(port: u16, kind: &str, id: &str) -> HashMap<String, u64> {
    let mut got = Value::Null;
    for _ in 0..100 {
        got = get(port, &format!("/{kind}/{id}/kv")).1;
        if let Some(rows) = got.as_array() {
            return rows.iter().map(|r| (r[0].as_str().unwrap().to_string(), r[1].as_u64().unwrap())).collect();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{kind} {id}: {got}");
}

/// On two loops, so an object's request may be on the other one. Without
/// the option (or with it `false`) each goes on, and leaves its mark.
#[test]
fn every_kind_stops_when_its_call_says_so() {
    let dir = store::tempdir::Dir::new();
    let a = load(&made(&dir.0));
    let (port, ..) = server_app(streams::interp(), cfg(&dir.0.join("d"), 2), move |_| a);
    for (stop, on) in [(Some(true), false), (Some(false), true), (None, true)] {
        let n = format!("{stop:?}");
        let t = Instant::now();
        assert_eq!(call(port, "plain", None, "/", 200, stop), "timeout");
        assert_eq!(call(port, "worker", None, &format!("/mark/1500/async-{n}"), 200, stop), "timeout");
        for id in ["a", "b", "c", "d"] {
            let at = std::thread::spawn({
                let (id, n) = (format!("{id}-{n}"), n.clone());
                move || call(port, "one", Some(&id), &format!("/two?ms=1500&as={n}"), 200, stop)
            });
            assert_eq!(call(port, "many", Some(&format!("{id}-{n}")), &format!("/two?ms=1500&as={n}"), 200, stop), "timeout");
            assert_eq!(at.join().unwrap(), "timeout");
        }
        if !on && t.elapsed() < Duration::from_millis(1400) {
            // Its object is free at once, not when its wait would be over.
            assert_eq!(call(port, "one", Some(&format!("d-{n}")), "/count?as=next", 5000, None), "200");
        }
        std::thread::sleep(Duration::from_millis(1800));
        let has = |kind: &str, id: &str, k: &str| marks(port, kind, id).contains_key(k);
        for id in ["a", "b", "c", "d"] {
            let id = format!("{id}-{n}");
            let is = [("one", "before"), ("one", "after"), ("many", "before"), ("many", "after")].map(|(kind, k)| has(kind, &id, &format!("{n} {k}")));
            assert_eq!(is, [on, on, true, on], "{id}");
        }
        assert_eq!((has("one", "marks", "plain"), has("one", "marks", &format!("async-{n}"))), (on, on), "{n}");
    }
}

/// Three nodes, objects all over them, and calls at random, from any node,
/// that give up sooner or later, some asking for a stop: an object's
/// request is done whole or not at all, one that was to stop is stopped
/// wherever it ran, and one that wasn't goes on.
#[test]
fn stops_reach_across_a_fleet() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    wire::make_certs(&dir.0.join("certs"), 3).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(3);
    let peers: HashMap<own::Node, String> = (0..3).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let d = made(&dir.0);
    let nodes: Vec<_> = (0..3)
        .map(|n: own::Node| {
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
            server_app(streams::interp(), http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 2) }, move |_| a)
        })
        .collect();
    let ports: Vec<u16> = nodes.iter().map(|n| n.0).collect();
    // Each object has a home: node `i % 3`.
    for i in 0..12 {
        for kind in ["one", "many"] {
            assert!(eventually(60_000, || post(ports[i % 3], &format!("/{kind}/o{i}/count?as=home"), json!("")).0 == 200));
        }
    }
    let seed = std::env::var("COMBD_STOPS_FROM").ok().and_then(|n| n.parse().ok()).unwrap_or_else(|| std::process::id() as u64);
    eprintln!("seed {seed}");
    let each = std::env::var("COMBD_STOPS").ok().and_then(|n| n.parse().ok()).unwrap_or(15);
    let mut all = vec![];
    for t in 0..12u64 {
        let ports = ports.clone();
        all.push(std::thread::spawn(move || {
            let mut r = Rng::new(seed * 100 + t);
            (0..each)
                .map(|i| {
                    let (kind, id, key) = (if r.chance(0.5) { "one" } else { "many" }, format!("o{}", r.below(12)), format!("{t}-{i}"));
                    let (ms, limit, stop) = ([0, 50, 1200][r.below(3) as usize], [100, 300, 20_000][r.below(3) as usize], r.chance(0.6));
                    let got = call(ports[r.below(3) as usize], kind, Some(&id), &format!("/two?ms={ms}&as={key}"), limit, Some(stop));
                    (kind, id, key, ms, limit, stop, got)
                })
                .collect::<Vec<_>>()
        }));
    }
    let all: Vec<_> = all.into_iter().flat_map(|t| t.join().unwrap()).collect();
    // Those that go on are done once a request behind them is.
    for i in 0..12 {
        assert!(eventually(60_000, || post(ports[0], &format!("/one/o{i}/count?as=end"), json!("")).0 == 200));
    }
    std::thread::sleep(Duration::from_millis(1500));
    let mut kept: HashMap<(&str, String), HashMap<String, u64>> = HashMap::new();
    let (mut stopped, mut went_on) = (0, 0);
    for c in &all {
        let (kind, id, key, ms, limit, stop, got) = c;
        let kv = kept.entry((kind, id.clone())).or_insert_with(|| marks(ports[1], kind, id));
        let has = ["before", "after"].map(|k| kv.get(&format!("{key} {k}")).copied().unwrap_or(0));
        assert!(has[0] <= 1 && has[1] <= has[0], "{c:?}: {has:?}");
        assert!(*kind == "many" || has[0] == has[1], "half done: {c:?}: {has:?}");
        match got.as_str() {
            "200" => assert_eq!(has, [1, 1], "{c:?}"),
            "timeout" if !stop => {
                assert_eq!(has, [1, 1], "it goes on: {c:?}");
                went_on += 1;
            }
            // Its time was up long before it could be done.
            "timeout" if ms > &(limit + 500) => {
                assert_eq!(has[1], 0, "it was to stop: {c:?}");
                stopped += 1;
            }
            "timeout" => {}
            _ => panic!("{c:?}"),
        }
    }
    assert!(stopped > 0 && went_on > 0, "{stopped} stopped, {went_on} went on");
    // Nobody holds an object any more.
    for i in 0..12 {
        for kind in ["one", "many"] {
            assert_eq!(call(ports[2], kind, Some(&format!("o{i}")), "/count?as=after", 20_000, None), "200");
        }
    }
}
