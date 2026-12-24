//! Queues, cron, and topics, through real nodes: guest-sdk's worker is the consumer,
//! and counts what it gets in an object named for the queue.

use super::jobs::{becomes, kv};
use super::sdk::{app, post, GUEST_SDK};
use super::*;
use serde_json::{json, Value};

/// guest-sdk's app, with `mail` (small batches, two retries) and `lost`, its
/// dead letters'.
fn manifest() -> String {
    format!(
        "{}[durable.mail]\nmodule = \"combd:queue\"\nconsumer = \"worker\"\nmax_batch_size = 3\nmax_batch_timeout = 1\nmax_retries = 2\ndead_letter_queue = \"lost\"\ncallers = [\"worker\", \"object\"]\n[durable.lost]\nmodule = \"combd:queue\"\nconsumer = \"worker\"\nmax_batch_timeout = 0\n",
        GUEST_SDK
    )
}

fn call(port: u16, method: &str, body: Value) -> (u64, Value) {
    let r = post(port, "/call", json!({ "to": "mail", "method": method, "path": "/", "body": body.to_string() })).1;
    (r["status"].as_u64().unwrap_or(0), serde_json::from_str(r["body"].as_str().unwrap_or("")).unwrap_or(r))
}

fn messages(all: &[Value]) -> Value {
    json!({ "messages": all.iter().map(|b| json!({ "body": b })).collect::<Vec<_>>() })
}

#[test]
fn a_queue_through_a_node() {
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest()));
    // One batch that's full, and one that waits its second.
    let (st, v) = call(port, "POST", messages(&[json!({ "k": "a" }), json!({ "k": "b", "fail": 1 }), json!({ "k": "c" }), json!({ "k": "d" })]));
    assert_eq!((st, v), (200, json!({ "ids": [1, 2, 3, 4] })));
    becomes(port, "mail", json!([["a", 1], ["b", 2], ["c", 1], ["d", 1]]));
    // A batch that fails is all of it again. One that always fails is buried,
    // and the other queue's consumer gets it (and has its own tries).
    call(port, "POST", messages(&[json!({ "k": "e", "all": true }), json!({ "k": "f" }), json!({ "k": "g", "fail": 3 })]));
    becomes(port, "mail", json!([["a", 1], ["b", 2], ["c", 1], ["d", 1], ["e", 2], ["f", 2], ["g", 3]]));
    becomes(port, "lost", json!([["g", 4]]));
    assert!(eventually(5000, || call(port, "GET", json!(null)).1["messages"] == 0), "{:?}", call(port, "GET", json!(null)));
    // An object's durable send puts them too.
    post(port, "/o/x/post", json!([{ "to": "mail", "body": messages(&[json!({ "k": "z" })]).to_string() }]));
    assert!(eventually(10_000, || kv(port, "mail").to_string().contains("[\"z\",1]")), "{}", kv(port, "mail"));
    // What's wrong is said, and nothing kept.
    assert_eq!(call(port, "POST", json!({ "messages": [] })).0, 400);
    assert_eq!(call(port, "DELETE", json!(null)).0, 405);
}

/// The methods that say "a schedule", "a queue", and "a source" are the host's alone.
#[test]
fn nobody_else_can_send_a_batch_or_a_schedule() {
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest()));
    for m in ["QUEUE", "CRON", "SOURCE"] {
        let r = post(port, "/call", json!({ "to": "object", "id": "x", "method": m, "path": "/" })).1;
        assert!(r["error"].as_str().unwrap_or("").contains("method"), "{r}");
        assert_ne!(http(port, m, "/hits", "").0, 200);
    }
    // Nor as a message: it's refused, tried again, and given up on.
    post(port, "/o/a/post", json!([{ "to": "object", "id": "x", "method": "QUEUE", "path": "/", "max_retries": 0 }]));
    assert!(eventually(10_000, || kv(port, "a").to_string().contains("unsent")), "{}", kv(port, "a"));
}

#[test]
fn a_manifest_says_who_takes_from_a_queue() {
    let d = store::tempdir::Dir::new();
    std::fs::create_dir(d.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&d.0, "m"), b"\0asm\x01\0\0\0").unwrap();
    let load = |q: &str, more: &str| {
        std::fs::write(d.0.join("combd.toml"), format!("[app]\nname = \"a\"\n[http.web]\nmodule = \"m\"\nroutes = [\"/\"]\n[http.work]\nmodule = \"m\"\n{more}\n[durable.q]\nmodule = \"combd:queue\"\ncallers = [\"web\"]\n{q}\n")).unwrap();
        manifest::load(&d.0)
    };
    // The consumer needs no `callers` of its own.
    let m = load("consumer = \"work\"", "").unwrap().unwrap();
    assert_eq!(m.processes["work"].callers, ["q"]);
    for (q, why) in [
        ("", "durable.q.consumer: required"),
        ("consumer = \"nobody\"", "want an http process"),
        ("consumer = \"q\"", "want an http process"),
        ("consumer = \"work\"\ndead_letter_queue = \"web\"", "want another queue"),
        ("consumer = \"work\"\ndead_letter_queue = \"q\"", "want another queue"),
        ("consumer = \"work\"\nmax_batch_size = 101", "101 is outside 1 to 100"),
    ] {
        let e = load(q, "routes = [\"/w\"]").unwrap_err();
        assert!(e.contains(why), "{q:?}: {e}");
    }
    // Schedules: their object is there if any process has one, and can't be asked for.
    let m = load("consumer = \"work\"", "cron = [\"0 3 * * *\"]").unwrap().unwrap();
    assert_eq!(m.processes["~cron"].cron, ["work 0 3 * * *"]);
    assert!(m.processes["work"].callers.contains(&"~cron".into()) && load("consumer = \"work\"", "").unwrap().unwrap().processes.get("~cron").is_none());
    let e = load("consumer = \"work\"\n[durable.c]\nmodule = \"combd:cron\"\ncallers = [\"web\"]", "").unwrap_err();
    assert!(e.contains("schedules go on the process they run"), "{e}");
}

/// Two nodes with a queue and a schedule for every minute; the one that has
/// both goes, in the middle of a batch. The other finds them: the batch is
/// done, and each minute comes once.
#[test]
fn queues_and_schedules_outlive_their_node() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    std::fs::create_dir(dir.0.join("modules")).unwrap();
    let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
    std::fs::copy(built, manifest::module_path(&dir.0, "guest")).unwrap();
    // (No pools: this has no Postgres.)
    let toml = "[app]\nname = \"sdk\"\n[http.worker]\nmodule = \"guest\"\nroutes = [\"/call\"]\ncallers = [\"object\"]\ncron = [\"* * * * *\"]\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\ncallers = [\"worker\"]\n[durable.mail]\nmodule = \"combd:queue\"\nconsumer = \"worker\"\nmax_batch_size = 2\nmax_batch_timeout = 0\ncallers = [\"worker\"]\n";
    std::fs::write(dir.0.join("combd.toml"), toml).unwrap();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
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
        let (a, _) = http::load_app(&interp::Interp { max_pages: 16384 }, &dir.0).unwrap();
        server_app(interp::Interp { max_pages: 16384 }, http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 1) }, move |_| a)
    };
    // Alone at first, so it has the queue and the schedules.
    let (a, stop, t) = node(0);
    assert!(eventually(60_000, || call(a, "GET", json!(null)).0 == 200));
    let times = |port: u16| -> Vec<(i64, i64)> { kv(port, "cron").as_array().into_iter().flatten().map(|r| (r[0].as_str().unwrap().parse().unwrap(), r[1].as_i64().unwrap())).collect() };
    assert!(eventually(75_000, || !times(a).is_empty()), "no run in a minute");
    let (b, _, _) = node(1);
    assert!(eventually(60_000, || call(b, "GET", json!(null)).0 == 200));
    assert_eq!(call(a, "POST", messages(&[json!({ "k": "x" }), json!({ "k": "y", "slow": 20_000 })])).0, 200);
    becomes(a, "mail", json!([["x", 1]]));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = t.join();
    // At least once: the first was done before the batch was cut off.
    assert!(eventually(120_000, || kv(b, "mail").to_string().contains("\"y\"")), "{}", kv(b, "mail"));
    assert!(eventually(130_000, || times(b).len() >= 3), "{:?}", times(b));
    let all = times(b);
    assert!(all.windows(2).all(|w| w[1].0 > w[0].0 && w[0].0 % 60_000 == 0), "{all:?}");
    assert!(all.iter().all(|t| t.1 == 1), "each time once: {all:?}");
}

/// A topic with an object, the worker, and a queue subscribed, and one that
/// keeps nothing.
#[test]
fn a_topic_through_a_node() {
    let topics = "[durable.news]\nmodule = \"combd:topic\"\nsubscribers = [\"object\", \"worker\", \"mail\"]\ncallers = [\"worker\"]\n[durable.live]\nmodule = \"combd:topic\"\nsubscribers = [\"object\"]\nkeep = false\ncallers = [\"worker\"]\n";
    let (port, _keep) = app("guest-sdk", "guest", Some(&format!("{}{topics}", manifest())));
    let ask = |to: &str, id: &str, method: &str, path: &str, body: Value| {
        let r = post(port, "/call", json!({ "to": to, "id": id, "method": method, "path": path, "body": body.to_string() })).1;
        (r["status"].as_u64().unwrap_or(0), serde_json::from_str::<Value>(r["body"].as_str().unwrap_or("")).unwrap_or(r))
    };
    let join = |to: &str, id: &str, obj: &str| ask(to, id, "PUT", "/subscribers", json!({ "to": "object", "id": obj })).0;
    let say = |to: &str, id: &str, k: &str| ask(to, id, "POST", "/", messages(&[json!({ "k": k })]));
    assert_eq!((join("news", "a", "x"), join("news", "a", "y"), join("news", "b", "x")), (200, 200, 200));
    assert_eq!(say("news", "a", "one"), (200, json!({ "ids": [1] })));
    say("news", "b", "two");
    say("news", "a", "bye");
    say("news", "a", "late");
    // Each object has what it asked for; `a` until it said goodbye.
    becomes(port, "x", json!([["a:bye", 1], ["a:one", 1], ["b:two", 1]]));
    becomes(port, "y", json!([["a:bye", 1], ["a:one", 1]]));
    // The worker and the queue have them all.
    let all = json!([["bye", 1], ["late", 1], ["one", 1], ["two", 1]]);
    becomes(port, "web", all.clone());
    becomes(port, "mail", all);
    assert_eq!(ask("news", "a", "GET", "/", json!(null)).1["kept"], 0);
    // Not saved, and it leaves when it's told.
    assert_eq!(join("live", "r", "z"), 200);
    assert_eq!(say("live", "r", "now"), (200, json!({ "sent": 1, "subscribers": 1 })));
    becomes(port, "z", json!([["r:now", 1]]));
    assert_eq!(ask("live", "r", "DELETE", "/subscribers", json!({ "to": "object", "id": "z" })).0, 200);
    assert_eq!(say("live", "r", "gone").1, json!({ "sent": 0, "subscribers": 0 }));
    // What's wrong is said.
    assert_eq!(ask("news", "a", "PUT", "/subscribers", json!({ "to": "worker", "id": "x" })).0, 400);
    assert_eq!(ask("live", "r", "PUT", "/subscribers", json!({ "to": "object" })).0, 400);
    assert!(ask("news", "a b", "GET", "/", json!(null)).1["error"].as_str().unwrap().contains("no spaces"));
    assert!(post(port, "/call", json!({ "to": "news" })).1["error"].as_str().unwrap().contains("\"id\""));
}
