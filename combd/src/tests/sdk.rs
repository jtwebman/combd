//! The SDK's async handlers (`task`) and WebSockets (`ws`), end to end:
//! modules built with it (guest-sdk, examples/quotes, chat, and files; check.sh
//! builds them), run in combd.

use super::*;
use serde_json::{json, Value};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

pub(super) const GUEST_SDK: &str = r#"
[app]
name = "sdk"
[secrets]
PG_URL = { secret = "pg-url", type = "url" }
REDIS_URL = { secret = "redis-url", type = "url" }
[http.worker]
module = "guest"
routes = ["/hits", "/bytes", "/held", "/sleep/*", "/meet/*", "/join/*", "/later/*", "/drop/*", "/panic/*", "/big", "/big-ask", "/call", "/send", "/pg", "/pg-bin", "/tx/*", "/fetch/*", "/quit/*", "/redis", "/claim/*"]
callers = ["object"]
max_concurrent = 1000
fetch = ["127.0.0.1"]
[durable.object]
module = "guest"
routes = ["/o/:id/*"]
callers = ["worker", "object"]
fetch = ["127.0.0.1"]
[pool.main]
module = "combd:postgres"
url = "$PG_URL"
max = 5
callers = ["worker"]
[pool.cache]
module = "combd:redis"
url = "$REDIS_URL"
max = 5
callers = ["worker", "object"]
"#;

/// A server for the crate in `dir` (built), with its manifest, or
/// `manifest` in place of it.
pub(super) fn app(dir: &str, module: &str, manifest: Option<&str>) -> (u16, store::tempdir::Dir) {
    let (from, app) = (std::path::Path::new(ROOT).join(dir), store::tempdir::Dir::new());
    // (An example's own, but for its domain: the tests ask for localhost.)
    let own = || std::fs::read_to_string(from.join("combd.toml")).unwrap().replace(&format!("domains = [\"{module}.localhost\"]"), "");
    let toml = manifest.map_or_else(own, String::from);
    std::fs::write(app.0.join("combd.toml"), toml).unwrap();
    let url = std::env::var("COMBD_PG_TEST").unwrap_or("postgres://nobody@127.0.0.1:1/x".into());
    if manifest.is_some() {
        std::fs::write(app.0.join("combd.dev.toml"), format!("[secrets]\npg-url = {url:?}\nredis-url = {:?}\n", std::env::var("COMBD_REDIS_TEST").unwrap_or("redis://127.0.0.1:1".into()))).unwrap();
    }
    if from.join("static").exists() {
        std::fs::create_dir(app.0.join("static")).unwrap();
        std::fs::copy(from.join("static/index.html"), app.0.join("static/index.html")).unwrap();
    }
    std::fs::create_dir(app.0.join("modules")).unwrap();
    let built = std::fs::read_dir(from.join("target/wasm32-unknown-unknown/release")).ok().into_iter().flatten().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm"));
    let wasm = built.unwrap_or_else(|| panic!("build {dir} first: cd {dir} && cargo build --release --target wasm32-unknown-unknown"));
    std::fs::copy(wasm, manifest::module_path(&app.0, module)).unwrap();
    let eng = interp::Interp { max_pages: 16384 };
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    // One loop, so one instance.
    let (port, _, _) = server_app(eng, http::Config { pg, ..cfg(&data.0, 1) }, move |_| a);
    (port, data)
}

pub(super) fn get(port: u16, path: &str) -> (u16, Value) {
    let (code, body) = http(port, "GET", path, "");
    (code, serde_json::from_str(&body).unwrap_or(json!(body)))
}

pub(super) fn post(port: u16, path: &str, body: Value) -> (u16, Value) {
    let (code, body) = http(port, "POST", path, &body.to_string());
    (code, serde_json::from_str(&body).unwrap_or(json!(body)))
}

/// Requests that wait do it together, on one instance. What
/// proves it is `/meet/50`, which answers once 50 are waiting there, not
/// the clock (a busy machine's); the times are printed.
#[test]
fn async_requests_wait_together() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    get(port, "/hits");
    let ms = 400;
    for n in [1, 10, 100] {
        let (got, took) = many(port, n, &format!("/sleep/{ms}"));
        println!("{n} requests, each waiting {ms} ms: {} ms in all", took.as_millis());
        assert!(got.iter().all(|r| *r == (200, format!("{{\"slept\":{ms}}}"))), "{got:?}");
    }
    let (met, _) = many(port, 50, "/meet/50");
    assert!(met.iter().all(|r| r.0 == 200), "{met:?}");
    // And many waits in one request.
    let t = Instant::now();
    assert_eq!(get(port, "/join/500/300"), (200, json!({ "sum": 499 * 500 / 2 })));
    println!("one request, waiting on 500 timers of 300 ms: {} ms", t.elapsed().as_millis());
    // (One after another, 150 s, it would have been a 504.)
    assert_eq!(stat(port, "ev_instances"), 1);
    // Nothing of them is left: only the request that asks.
    assert_eq!(get(port, "/held").1, json!({ "tasks": 1, "tickets": 0, "reqs": 1, "later": 0 }));
}

#[test]
fn async_work_after_the_answer_and_a_crash() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    // Its work ends once another comes, so the answer can't have waited.
    assert_eq!(get(port, "/later/2").0, 200);
    let held = get(port, "/held").1;
    assert_eq!((held["later"].as_i64(), held["reqs"].as_i64()), (Some(0), Some(2)), "answered, with work to do: {held}");
    assert_eq!(get(port, "/meet/2").0, 200);
    assert!(eventually(10_000, || get(port, "/held").1 == json!({ "tasks": 1, "tickets": 0, "reqs": 1, "later": 1 })), "{}", get(port, "/held").1);
    // Dropped waits: their tickets come back to nobody, and the instance goes on.
    assert_eq!(get(port, "/drop/100").0, 200);
    assert!(eventually(20_000, || get(port, "/held").1["reqs"] == 1), "{}", get(port, "/held").1);
    // What the host would crash the instance for is an error in one request.
    assert_eq!(get(port, "/big"), (500, json!({ "error": "the answer is too large" })));
    assert!(get(port, "/big-ask").1["error"].as_str().unwrap().contains("too large"));
    assert_eq!((get(port, "/hits").1, get(port, "/hits").1), (json!({ "hits": 1 }), json!({ "hits": 2 })), "the same instance through it all");
    // A panic takes the instance, and every request on it that isn't answered.
    let waiting = std::thread::spawn(move || many(port, 5, "/meet/1000"));
    assert!(eventually(25_000, || get(port, "/held").1["reqs"] == 6));
    assert_eq!(get(port, "/panic/20").0, 500);
    assert!(waiting.join().unwrap().0.iter().all(|r| r.0 == 500));
    assert_eq!(get(port, "/hits").1, json!({ "hits": 1 }), "a fresh one");
    // `call` and `send`, to an object in the same module.
    let r = post(port, "/call", json!({ "to": "object", "id": "a", "method": "GET", "path": "/kv" })).1;
    assert_eq!((&r["status"], &r["body"]), (&json!(200), &json!("[]")), "{r}");
    assert!(post(port, "/call", json!({ "to": "nobody" })).1["error"].as_str().unwrap().contains("denied"));
    let mut a = Ws::open(port, "/o/a/ws").unwrap();
    a.recv_text();
    assert_eq!(post(port, "/send", json!({ "to": "object", "id": "a", "path": "/say", "body": "by send" })).0, 202);
    assert_eq!(a.recv_text(), "by send");
}

/// One POST, on a connection of its own: its status, and its body's bytes.
fn http_raw(port: u16, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    write!(s, "POST {path} HTTP/1.1\r\nhost: a\r\nconnection: close\r\ncontent-length: {}\r\n\r\n", body.len()).unwrap();
    s.write_all(body).unwrap();
    let mut all = vec![];
    s.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").expect("a head") + 4;
    (String::from_utf8_lossy(&all[9..12]).parse().unwrap(), all.split_off(end))
}

/// A server on this machine that answers each request once `at_once` of them
/// are there: bytes that aren't text, with the method, and the body it got.
fn outside(at_once: usize) -> u16 {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = vec![];
        for s in l.incoming() {
            let mut s = s.unwrap();
            let (mut got, mut b) = (vec![], [0; 4096]);
            while !got.ends_with(b"~") {
                match s.read(&mut b) {
                    Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                    _ => break,
                }
            }
            let text = String::from_utf8_lossy(&got).to_string();
            assert!(text.contains("\r\nx-key: k\r\n"), "{text}");
            held.push((s, [&b"\0\xff\n"[..], text.split(' ').next().unwrap().as_bytes(), text.split("\r\n\r\n").nth(1).unwrap().as_bytes()].concat()));
            if held.len() >= at_once {
                for (mut s, body) in held.drain(..) {
                    let _ = s.write_all(format!("HTTP/1.1 418 Tea\r\ncontent-length: {}\r\n\r\n", body.len()).as_bytes());
                    let _ = s.write_all(&body);
                }
            }
        }
    });
    port
}

/// `fetch`, from an async worker (many at once) and from an object (waiting),
/// and what's refused.
#[test]
fn fetch_reaches_what_the_manifest_lists() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let raw = |path: &str, body: Value| http_raw(port, path, body.to_string().as_bytes());
    let to = |n: usize| json!({ "method": "POST", "url": format!("http://127.0.0.1:{}/x", outside(n)), "body": "one~" });
    // Thirty from one request get past only if they're all out at once.
    let (code, body) = raw("/fetch/30", to(30));
    assert_eq!((code, &body[..]), (418, &b"\0\xff\nPOSTone~"[..]));
    let (code, body) = raw("/o/a/fetch", to(1));
    assert_eq!((code, &body[..]), (418, &b"\0\xff\nPOSTone~"[..]));
    assert_eq!(get(port, "/o/a/kv").1, json!([["asked", 1]]), "what it wrote before it waited");
    for (path, url, kind) in [("/fetch/1", "https://example.com/", "Denied"), ("/o/a/fetch", "http://169.254.169.254/", "Denied"), ("/fetch/1", "nonsense", "Bad"), ("/o/a/fetch", "http://127.0.0.1:1/", "Failed")] {
        let (code, r) = post(port, path, json!({ "method": "GET", "url": url }));
        assert_eq!((code, r["kind"].as_str(), r["sent"].as_bool()), (599, Some(kind), Some(false)), "{url}: {r}");
    }
    // One that never answers ends at its time.
    let mut slow = to(2);
    slow["timeout_ms"] = json!(300);
    let r = post(port, "/fetch/1", slow).1;
    assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("Timeout"), Some(true)), "{r}");
    assert!(eventually(3000, || get(port, "/held").1 == json!({ "tasks": 1, "tickets": 0, "reqs": 1, "later": 0 })));
}

/// A fetch that's given up on is over: its connection closes, long before
/// its time.
#[test]
fn a_fetch_thats_dropped_closes() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let (to, open) = fetch::tests::holds(b"");
    let ask = json!({ "method": "GET", "url": format!("http://127.0.0.1:{to}/"), "give_up_ms": 1000 });
    let t = Instant::now();
    let r = std::thread::spawn(move || post(port, "/fetch/1", ask));
    assert!(eventually(900, || open.load(std::sync::atomic::Ordering::Relaxed) == 1));
    assert_eq!(r.join().unwrap(), (200, json!("gave up")));
    assert!(eventually(2000, || open.load(std::sync::atomic::Ordering::Relaxed) == 0) && t.elapsed() < Duration::from_secs(10));
}

/// An object's can't stream: it's told, and nothing goes out.
#[test]
fn an_object_opens_no_stream() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let (code, r) = http(port, "GET", "/o/a/open", "");
    assert!(code == 200 && r.contains("it's an object's"), "{code} {r}");
}

/// Redis through a pool: from an async worker, from an object, and on a
/// session of its own.
#[test]
fn redis_through_a_pool() {
    if std::env::var("COMBD_REDIS_TEST").is_err() {
        eprintln!("skipping: set COMBD_REDIS_TEST to a Redis URL");
        return;
    }
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let k = format!("combd-sdk-{}", std::process::id());
    let k = k.as_str();
    for path in ["/redis", "/o/a/redis"] {
        let run = |atomic: bool, cmds: Value| post(port, path, json!({ "cmds": cmds, "atomic": atomic }));
        let (code, r) = run(false, json!([["DEL", k], ["SET", k, "7"], ["INCR", k], ["LPUSH", k, "x"], ["GET", "no-such"]]));
        assert_eq!((code, &r[2], &r[4]), (200, &json!("Int(8)"), &json!("Nil")), "{path}: {r}");
        assert!(r[3].as_str().unwrap().starts_with("Refused(\"WRONGTYPE"), "{r}");
        assert_eq!(run(true, json!([["INCR", k], ["INCR", k]])).1, json!(["Int(9)", "Int(10)"]));
        for (cmd, why) in [("WATCH", "of its own"), ("SUBSCRIBE", "isn't allowed"), ("CONFIG", "isn't allowed")] {
            let (code, r) = run(false, json!([[cmd, k]]));
            assert!(code == 599 && r["sent"] == false && r["error"].as_str().unwrap().contains(why), "{cmd}: {r}");
        }
    }
    // More at once than there are connections.
    let all: Vec<_> = (0..40).map(|_| std::thread::spawn({ let k = k.to_string(); move || post(port, "/redis", json!({ "cmds": [["INCR", k]] })).0 })).collect();
    assert!(all.into_iter().all(|t| t.join().unwrap() == 200));
    assert_eq!(post(port, "/redis", json!({ "cmds": [["GET", k], ["DEL", k]] })).1[1], "Int(1)");
    // Four watch the same key, and set it if nobody has: one does.
    let won: Vec<Value> = (0..4).map(|_| std::thread::spawn({ let p = format!("/claim/{k}/4"); move || get(port, &p).1 })).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(won.iter().filter(|r| **r != json!(null)).collect::<Vec<_>>(), [&json!(["Bytes([79, 75])"])], "{won:?}");
    // Their connections went back as new.
    let r = post(port, "/redis", json!({ "atomic": true, "cmds": [["DEL", k]] })).1;
    assert_eq!(r, json!(["Int(1)"]));
    assert!(eventually(3000, || get(port, "/held").1 == json!({ "tasks": 1, "tickets": 0, "reqs": 1, "later": 0 })));
}

/// A module whose only wait is `fetch` (on the compiled engine, that alone
/// must give it a fiber): it answers with what the host said.
fn only_fetches<E: Engine + Sync + Send + 'static>(eng: E, wasm: Vec<u8>, more: &str)
where
    E::Program: Sync + Send,
{
    let app = store::tempdir::Dir::new();
    std::fs::write(app.0.join("combd.toml"), format!("[app]\nname = \"f\"\n[http.main]\nmodule = \"f\"\nroutes = [\"/*\"]\n{more}")).unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "f"), wasm).unwrap();
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    let (port, _, _) = server_app(eng, http::Config { pg, ..cfg(&data.0, 1) }, move |_| a);
    let r = get(port, "/").1;
    assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("denied"), Some(false)), "nothing is listed: {r}");
}

fn fetch_guest() -> Vec<u8> {
    wat::parse_str(
        r#"(module
        (import "combd" "fetch" (func $fetch (param i32 i32) (result i32)))
        (import "combd" "pg_read" (func $take (param i32 i32) (result i32)))
        (memory (export "memory") 2)
        (data (i32.const 0) "{\"url\":\"http://127.0.0.1/\"}200 ")
        (func (export "alloc") (param i32) (result i32) (i32.const 8192))
        (func (export "handle") (param i32 i32) (result i64)
          (local $n i32)
          (local.set $n (call $fetch (i32.const 0) (i32.const 27)))
          (i32.store (i32.const 1024) (i32.load (i32.const 27)))
          (drop (call $take (i32.const 1028) (local.get $n)))
          (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.extend_i32_u (i32.add (local.get $n) (i32.const 4))))))"#,
    )
    .unwrap()
}

#[test]
fn a_module_that_only_fetches() {
    only_fetches(interp::Interp { max_pages: 16384 }, fetch_guest(), "");
}

/// Slow (it compiles), so: `--features aot-lite -- --ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn a_module_that_only_fetches_compiled() {
    let (wasm, dir) = (fetch_guest(), store::tempdir::Dir::new());
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    build::build(&wasm, &here.join("aot"), &here.join("target/aot-builds"), &dir.0.join(format!("{}.so", builds::module_id(&wasm))), None, None).unwrap();
    only_fetches(both::Both { builds: Some(dir.0.clone()), ..both() }, wasm, "[modules.f]\nengine = \"compiled\"\n");
}

/// A wait nobody wants gives its place back at once: with room for one
/// request, the next gets the same instance.
#[test]
fn a_dropped_wait_is_cancelled() {
    let one = GUEST_SDK.replace("max_concurrent = 1000", "max_concurrent = 1");
    let (port, _data) = app("guest-sdk", "guest", Some(&one));
    assert_eq!(get(port, "/hits").1, json!({ "hits": 1 }));
    assert_eq!(get(port, "/quit/30000").0, 200);
    assert_eq!(get(port, "/hits").1, json!({ "hits": 2 }), "the timer still held the first instance");
}

#[test]
fn async_postgres() {
    if std::env::var("COMBD_PG_TEST").is_err() {
        eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
        return;
    }
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let t = format!("sdk_{}", std::process::id());
    let q = |sql: &str, p: Value| post(port, "/pg", json!({ "q": sql, "p": p }));
    assert_eq!(q(&format!("CREATE TABLE {t} (k int PRIMARY KEY)"), json!([])).0, 200);
    assert_eq!(q(&format!("INSERT INTO {t} VALUES ($1)"), json!([1])).0, 200);
    assert!(q(&format!("INSERT INTO {t} VALUES ($1)"), json!([1])).1["error"].as_str().unwrap().starts_with("23505 "));
    // Five transactions that each wait, halfway, until all five are there.
    let all: Vec<_> = (10..15).map(|k| {
        let body = json!([format!("INSERT INTO {t} VALUES ({k})"), format!("INSERT INTO {t} VALUES ({k} + 100)")]);
        std::thread::spawn(move || post(port, "/tx/5", body))
    }).collect();
    for r in all {
        assert_eq!(r.join().unwrap().0, 200);
    }
    // One that fails rolls back, and its session goes back: with 5 in the
    // pool, 12 of these would run out. So would 12 dropped `open`s.
    for _ in 0..12 {
        let (code, r) = post(port, "/tx/0", json!([format!("INSERT INTO {t} VALUES (50)"), format!("INSERT INTO {t} VALUES (1)")]));
        assert!(code == 400 && r["error"].as_str().unwrap().starts_with("23505 "), "{code} {r}");
        assert_eq!(get(port, "/drop/1").0, 200);
    }
    assert_eq!(q(&format!("SELECT count(*)::int FROM {t}"), json!([])).1, json!({ "rows": [[11]] }));
    assert_eq!(post(port, "/tx/0", json!(["SELECT 7"])).1, json!({ "rows": [[7]] }));
    // In Postgres's own bytes, pooled and on a session.
    for on in [false, true] {
        let b = |sql: &str, p: Value| post(port, "/pg-bin", json!({ "q": sql, "p": p, "session": on }));
        let r = b("SELECT $1 + 1 AS n, NULL::int8 AS none, 2::int4 AS four", json!([1i64 << 60])).1;
        assert_eq!(r, json!({ "changes": 1, "columns": [["n", "int8"], ["none", "int8"], ["four", "int4"]], "rows": [[(1i64 << 60) + 1, null, 2]] }));
        assert_eq!(b(&format!("UPDATE {t} SET k = k"), json!([])).1["changes"], 11);
        let r = b(&format!("INSERT INTO {t} VALUES ($1)"), json!([1])).1;
        assert_eq!(r, json!(["23505", format!("duplicate key value violates unique constraint \"{t}_pkey\""), "Key (k)=(1) already exists.", format!("{t}_pkey"), t]));
    }
    assert_eq!(q(&format!("DROP TABLE {t}"), json!([])).0, 200);
    assert!(eventually(3000, || get(port, "/held").1 == json!({ "tasks": 1, "tickets": 0, "reqs": 1, "later": 0 })));
}

/// examples/ledger: `pg::exec` in a handler that isn't async.
#[test]
fn ledger_stays_exact() {
    if std::env::var("COMBD_PG_TEST").is_err() {
        eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
        return;
    }
    let own = std::fs::read_to_string(format!("{ROOT}/examples/ledger/combd.toml")).unwrap().replace("domains = [\"ledger.localhost\"]", "");
    let (port, _data) = app("examples/ledger", "ledger", Some(&own));
    assert_eq!(post(port, "/api/setup", json!({})).0, 200);
    let email = format!("{}@example.com", std::process::id());
    let (code, r) = post(port, "/api/accounts", json!({ "email": email }));
    assert_eq!(code, 201, "{r}");
    let at = format!("/api/accounts/{}", r["id"]);
    assert_eq!(post(port, "/api/accounts", json!({ "email": email })).0, 409);
    assert_eq!(post(port, "/api/accounts/-1", json!({ "amount": "1" })).0, 404);
    for a in ["0.10", "0.20", "10000000000000000000000"] {
        assert_eq!(post(port, &at, json!({ "amount": a })).0, 200);
    }
    let r = get(port, &at).1;
    assert_eq!(r["balance"], "10000000000000000000000.30");
    assert!(r["last_ms"].as_i64() > Some(1_700_000_000_000), "{r}");
}

#[test]
fn sdk_websockets() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let refused = Ws::open(port, "/o/r/no").err().unwrap();
    assert!(refused.starts_with("HTTP/1.1 403") && refused.ends_with("not here"), "{refused}");
    let mut a = Ws::open(port, "/o/r/ws?as=ann").unwrap();
    let hello = a.recv_text();
    assert!(hello.starts_with("welcome ") && hello.ends_with(" at /ws?as=ann, 1 here"), "{hello}");
    let id = hello.split(' ').nth(1).unwrap().to_string();
    let mut b = Ws::open(port, "/o/r/ws").unwrap();
    assert!(b.recv_text().ends_with(" at /ws, 2 here"));
    // Everyone but the sender, who hears how many.
    a.text("hi  there");
    assert_eq!((b.recv_text(), a.recv_text()), (format!("{id}: hi  there"), "sent to 1".into()));
    // Bytes, every value, in and out.
    let bytes: Vec<u8> = (0..=255).collect();
    b.send(2, &bytes);
    let back: Vec<u8> = bytes.iter().rev().copied().collect();
    assert_eq!((a.recv(), b.recv()), ((2, back.clone()), (2, back)));
    // A crash, or a flood that ran out of room, sends nothing.
    a.text("crash");
    a.text("flood");
    a.text("still here");
    assert_eq!((b.recv_text(), a.recv_text()), (format!("{id}: still here"), "sent to 1".into()));
    // A beat, until it's stopped.
    a.text("tick");
    for n in 1..=3 {
        assert_eq!(a.recv_text(), format!("tick {n}"));
        assert_eq!(b.recv_text(), format!("tick {n}"));
    }
    assert_eq!(b.recv_within(200), None, "it stopped at 3");
    // Closed from here, and from there.
    a.text("leave");
    assert_eq!(a.recv(), (8, 4001u16.to_be_bytes().to_vec()));
    b.send(8, &4321u16.to_be_bytes());
    assert!(eventually(3000, || get(port, "/o/r/kv").1 == json!([["closed 4321", 1]])), "{}", get(port, "/o/r/kv").1);
    assert_eq!(post(port, "/o/r/say", json!("anyone?")).1, json!({ "sent": 0 }));
}

/// examples/quotes: three suppliers asked at once, and each quote noted
/// after its answer.
#[test]
fn the_quotes_example() {
    let (port, _data) = app("examples/quotes", "quotes", None);
    let (code, r) = get(port, "/api/quotes/kettle");
    assert_eq!((code, r["quotes"].as_array().map(Vec::len)), (200, Some(3)), "{r}");
    let prices: Vec<i64> = r["quotes"].as_array().unwrap().iter().map(|q| q["price"].as_i64().unwrap()).collect();
    assert!(prices.is_sorted(), "cheapest first: {prices:?}");
    assert!(eventually(3000, || get(port, "/api/asked/kettle").1 == json!({ "asked": 1 })));
    assert_eq!(get(port, "/api/nope").0, 404);
}

/// examples/live: answers that go on, two of them on one instance, and a
/// text that comes back as it's sent.
#[test]
fn the_live_example() {
    use std::io::{BufRead, BufReader, Write};
    let (port, _data) = app("examples/live", "live", None);
    let ask = |what: &str| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(s, "{what}").unwrap();
        s
    };
    assert!(http(port, "GET", "/", "").1.contains("EventSource"));
    let watch = || {
        let mut lines = BufReader::new(ask("GET /events HTTP/1.1\r\nhost: a\r\n\r\n")).lines().map(|l| l.unwrap());
        assert!(lines.by_ref().take_while(|l| !l.is_empty()).any(|l| l == "content-type: text/event-stream"));
        lines
    };
    // Until its news says `n` watch.
    let until = |lines: &mut dyn Iterator<Item = String>, n: u32| lines.take(100).any(|l| l.starts_with("data: ") && l.contains(&format!("\"watching\":{n}")));
    let mut one = watch();
    assert!(until(&mut one, 1));
    let mut two = watch();
    assert!(until(&mut two, 2) && until(&mut one, 2));
    drop(two);
    assert!(until(&mut one, 1), "it hears that the other left");
    let mut s = ask("POST /shout HTTP/1.0\r\nhost: a\r\ncontent-length: 11\r\n\r\nhello");
    s.write_all(b" there").unwrap();
    let mut all = String::new();
    std::io::Read::read_to_string(&mut s, &mut all).unwrap();
    assert!(all.ends_with("\r\n\r\nHELLO THERE"), "{all}");
}

/// examples/front: what goes in comes out at the other end, both ways, and
/// what's cut off there is cut off here.
#[test]
fn the_front_example() {
    use std::io::Write;
    let back = fetch::tests::serve(|mut s| {
        let (head, mut body) = fetch::tests::head_of(&mut s);
        let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse::<usize>().unwrap());
        while body.len() < len {
            let mut b = [0; 4096];
            let n = std::io::Read::read(&mut s, &mut b).unwrap();
            assert!(n > 0);
            body.extend_from_slice(&b[..n]);
        }
        let path = head.split(' ').nth(1).unwrap();
        let (len, say) = if path == "/cut" { (99, "half".into()) } else { (0, format!("{path} {} bytes, {}", body.len(), if head.contains("authorization") { "and a key" } else { "no key" })) };
        let _ = write!(s, "HTTP/1.1 201 Made\r\netag: \"x\"\r\nx-inside: y\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{say}", len.max(say.len()));
    });
    let toml = std::fs::read_to_string(std::path::Path::new(ROOT).join("examples/front/combd.toml")).unwrap();
    let toml = toml.replace("domains = [\"front.localhost\"]", "").replace("http://files.localhost:8081", back.trim_end_matches('/'));
    let (port, _data) = app("examples/front", "front", Some(&toml));
    let ask = |what: &str| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(what.as_bytes()).unwrap();
        s
    };
    let mut s = ask(&format!("PUT /files/a?b=c HTTP/1.1\r\nhost: a\r\nauthorization: k\r\ncontent-length: 700000\r\n\r\n{}", "x".repeat(700_000)));
    let head = super::tests::streams::head(&mut s);
    assert!(head.starts_with("HTTP/1.1 201") && head.contains("etag: \"x\"") && !head.contains("x-inside"), "{head}");
    assert_eq!(super::tests::streams::body(&mut s), (b"/files/a?b=c 700000 bytes, no key".to_vec(), true));
    let (code, b) = http(port, "GET", "/loud/some", "");
    assert!(code == 201 && b.contains("/SOME 0 BYTES, NO KEY"), "{code} {b}");
    for (path, half) in [("/cut", "half"), ("/loud/cut", "HALF")] {
        let mut s = ask(&format!("GET {path} HTTP/1.1\r\nhost: a\r\n\r\n"));
        super::tests::streams::head(&mut s);
        assert_eq!(super::tests::streams::body(&mut s), (half.as_bytes().to_vec(), false), "{path}");
    }
}

/// examples/jobs: one that's done, one that fails twice first, and one that
/// never works out. A job handed in again is the same job.
#[test]
fn the_jobs_example() {
    let (port, _data) = app("examples/jobs", "jobs", None);
    let put = |id: &str, j: Value| http(port, "PUT", &format!("/api/jobs/{id}"), &j.to_string()).0;
    let ends = |id: &str, state: &str, attempts: u64, result: Value| {
        let want = json!({ "id": id, "state": state, "attempts": attempts, "result": result });
        let now = || get(port, &format!("/api/jobs/{id}")).1;
        assert!(eventually(20_000, || now() == want), "{} is not {want}", now());
    };
    assert_eq!(get(port, "/api/jobs/a").0, 404);
    assert_eq!((put("a", json!({ "text": "one two three" })), put("b", json!({ "text": "x", "fail": 2 })), put("c", json!({ "text": "x", "fail": 9 }))), (200, 200, 200));
    ends("a", "done", 1, json!({ "words": 3 }));
    ends("b", "done", 3, json!({ "words": 1 }));
    ends("c", "failed", 4, json!(null));
    assert_eq!(put("a", json!({ "text": "another" })), 200);
    ends("a", "done", 1, json!({ "words": 3 }));
    assert_eq!((put("a", json!({})), put("A", json!({ "text": "x" })), http(port, "QUEUE", "/api/jobs/a", "").0), (400, 404, 400));
}

/// examples/aws, with an SQS that's ours: what's handled is deleted, what
/// isn't comes again. And SNS's address takes nothing from strangers.
#[test]
fn the_aws_example() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    // Each message, how often it went out, and whether it's deleted.
    let queue = Arc::new(std::sync::Mutex::new([("one", 0, false), ("fail", 0, false), ("two", 0, false)]));
    let q = queue.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let (mut s, mut got, mut b) = (s.unwrap(), vec![], [0u8; 4096]);
            let (head, ask) = loop {
                let n = s.read(&mut b).unwrap();
                got.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                if let Ok(v) = serde_json::from_str::<Value>(body) {
                    break (head.to_ascii_lowercase(), v);
                }
            };
            assert!(head.starts_with("post / ") && head.contains("credential=postgres"), "{head}");
            assert!(ask["QueueUrl"].as_str().unwrap().ends_with("/123/orders"));
            let mut q = q.lock().unwrap();
            let say = if head.contains("amazonsqs.receivemessage") {
                let out: Vec<Value> = q.iter_mut().filter(|m| !m.2).map(|m| {
                    m.1 += 1;
                    json!({ "MessageId": m.0, "ReceiptHandle": m.0, "Body": m.0 })
                }).collect();
                json!({ "Messages": out })
            } else {
                assert!(head.contains("amazonsqs.deletemessagebatch"));
                ask["Entries"].as_array().unwrap().iter().for_each(|e| q.iter_mut().filter(|m| e["ReceiptHandle"] == m.0).for_each(|m| m.2 = true));
                json!({ "Successful": [] })
            }.to_string();
            drop(q);
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{say}", say.len());
        }
    });
    let toml = std::fs::read_to_string(std::path::Path::new(ROOT).join("examples/aws/combd.toml")).unwrap();
    let toml = toml.replace("domains = [\"aws.localhost\"]", "").replace("SQS_URL = { type = \"url\" }", &format!("SQS_URL = \"{url}/123/orders\"")).replace("*.amazonaws.com", "127.0.0.1");
    // (The test's secrets have other names.)
    let toml = toml.replace("\"aws-key-id\"", "\"pg-url\"").replace("\"aws-secret-key\"", "\"redis-url\"");
    let (port, _data) = app("examples/aws", "aws", Some(&toml));
    let bodies = || get(port, "/api/messages").1.as_array().map(|a| a.iter().map(|m| format!("{} {}", m["from"].as_str().unwrap(), m["body"].as_str().unwrap())).collect::<Vec<_>>()).unwrap_or_default();
    assert!(eventually(90_000, || queue.lock().unwrap()[1].1 >= 3), "{:?}", queue.lock().unwrap());
    let mut all = bodies();
    all.sort();
    assert_eq!(all, ["sqs one", "sqs two"]);
    assert_eq!(*queue.lock().unwrap().map(|m| m.2).as_slice(), [true, false, true]);
    // Theirs is signed well, but it's for a topic that isn't listed.
    let note = std::fs::read_to_string(std::path::Path::new(ROOT).join("examples/aws/testdata/note.json")).unwrap();
    for body in ["", "{}", &note] {
        assert_eq!(http(port, "POST", "/sns", body).0, 403);
    }
    assert_eq!((http(port, "POST", "/message", "{}").0, bodies().len()), (404, 2));
}

/// examples/chat: a room's people, its past, and who's there.
#[test]
fn the_chat_example() {
    let (port, _data) = app("examples/chat", "chat", None);
    assert!(http(port, "GET", "/", "").1.contains("new WebSocket"));
    let recv = |s: &mut Ws| serde_json::from_str::<Value>(&s.recv_text()).unwrap();
    let mut a = Ws::open(port, "/room/tea/ws?name=ann").unwrap();
    assert_eq!((recv(&mut a), recv(&mut a)), (json!({ "type": "past", "messages": [] }), json!({ "type": "here", "n": 1 })));
    a.text("  hello <b>all</b> ");
    let said = recv(&mut a);
    assert_eq!((&said["type"], &said["name"], &said["text"]), (&json!("said"), &json!("ann"), &json!("hello <b>all</b>")));
    // Who comes later sees it.
    let mut b = Ws::open(port, "/room/tea/ws?name=bob%20b").unwrap();
    let past = recv(&mut b);
    assert_eq!((&past["messages"][0]["text"], &past["messages"][0]["name"]), (&said["text"], &said["name"]), "{past}");
    assert_eq!((recv(&mut b), recv(&mut a)), (json!({ "type": "here", "n": 2 }), json!({ "type": "here", "n": 2 })));
    b.text("hi");
    assert_eq!((&recv(&mut a)["name"], &recv(&mut b)["text"]), (&json!("bob b"), &json!("hi")));
    // Another room is another object.
    let mut c = Ws::open(port, "/room/coffee/ws?name=cat").unwrap();
    assert_eq!(recv(&mut c)["messages"], json!([]));
    assert_eq!(recv(&mut c)["n"], 1);
    // Too long, and nobody sees it; no name, and no way in.
    a.text(&"x".repeat(2000));
    assert_eq!(a.recv(), (8, 4000u16.to_be_bytes().to_vec()));
    assert_eq!(recv(&mut b), json!({ "type": "here", "n": 1 }));
    assert!(Ws::open(port, "/room/tea/ws").err().unwrap().starts_with("HTTP/1.1 400"));
}

/// The same in a fleet: the past, sent before the socket was accepted, comes
/// to whoever connects at the room's node, and through the other.
#[test]
fn the_chat_example_in_a_fleet() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    let chat = std::path::Path::new(ROOT).join("examples/chat");
    std::fs::create_dir(dir.0.join("modules")).unwrap();
    std::fs::copy(chat.join("target/wasm32-unknown-unknown/release/chat.wasm"), manifest::module_path(&dir.0, "chat")).unwrap();
    std::fs::write(dir.0.join("combd.toml"), std::fs::read_to_string(chat.join("combd.toml")).unwrap().replace("domains = [\"chat.localhost\"]", "")).unwrap();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let nodes: Vec<_> = (0..2)
        .map(|n| {
            let fc = fleet::FleetCfg { node: n, lease_ms: LEASE_MS, replicas: 0, s3: s3::S3 { bucket: bucket.clone(), ..base.clone() }, peers: peers.clone(), wire_port: wports[n as usize], wire_certs: Some(dir.0.join("certs")), insecure: false, upload_ms: 0, upload_bytes: 1 << 20, read_lease: true, regions: HashMap::new(), place_ms: 0, areas: HashMap::new() };
            let eng = interp::Interp { max_pages: 16384 };
            let (a, _) = http::load_app(&eng, &dir.0).unwrap();
            server_app(eng, http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 1) }, move |_| a).0
        })
        .collect();
    let recv = |s: &mut Ws| serde_json::from_str::<Value>(&s.recv_text()).unwrap();
    let open = |n: usize, who: &str| {
        let s = std::cell::RefCell::new(None);
        assert!(eventually(60_000, || {
            s.replace(Ws::open(nodes[n], &format!("/room/tea/ws?name={who}")).ok());
            s.borrow().is_some()
        }));
        s.into_inner().unwrap()
    };
    let mut a = open(0, "ann");
    assert_eq!((&recv(&mut a)["type"], &recv(&mut a)["n"]), (&json!("past"), &json!(1)));
    a.text("hello");
    assert_eq!(recv(&mut a)["text"], "hello");
    let mut b = open(1, "bob");
    assert_eq!((&recv(&mut b)["messages"][0]["text"], &recv(&mut b)["n"]), (&json!("hello"), &json!(2)));
    assert_eq!(recv(&mut a)["n"], 2);
    b.text("hi");
    assert_eq!((&recv(&mut a)["text"], &recv(&mut b)["text"]), (&json!("hi"), &json!("hi")));
}

/// examples/channels: what's said in one hall is heard in all of them, in one
/// order. A hall that empties goes, and is back with its next person.
#[test]
fn the_channels_example() {
    let (port, _data) = app("examples/channels", "channels", None);
    let recv = |s: &mut Ws| serde_json::from_str::<Value>(&s.recv_text()).unwrap();
    let open = |hall: &str| Ws::open(port, &format!("/hall/{hall}/ws"));
    let mut all: Vec<Ws> = ["news.1", "news.1", "news.2", "news.99"].iter().map(|h| open(h).unwrap()).collect();
    let mut other = open("sport.1").unwrap();
    for i in 0..4 {
        all[i].text(&format!("from {i}"));
        for s in &mut all {
            let m = recv(s);
            assert_eq!((&m["id"], &m["text"]), (&json!(i + 1), &json!(format!("from {i}"))), "{m}");
        }
    }
    // Again and again: the last one out, a message on its way, someone in.
    for i in 0..5 {
        let mut last = all.remove(2);
        last.text("bye");
        drop(last);
        all.insert(2, open("news.2").unwrap());
        all[2].text(&format!("back {i}"));
        for s in &mut all {
            while recv(s)["text"] != format!("back {i}") {}
        }
    }
    other.text("goal");
    assert_eq!(recv(&mut other)["text"], "goal", "and nothing of the other channel's");
    for bad in ["news", "news.100", "news.01", "news.x", ".1", "NEWS.1"] {
        assert!(open(bad).err().unwrap().starts_with("HTTP/1.1 404"), "{bad}");
    }
}

/// Bodies that aren't text, both ways, in a worker and in an object.
#[test]
fn bodies_can_be_any_bytes() {
    use std::io::{Read, Write};
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let all: Vec<u8> = (0..=255).cycle().take(70_000).collect();
    for path in ["/bytes", "/o/a/bytes"] {
        for sent in [&all[..], b"caf\xc3\xa9 \0 x", b"plain text", b"\xff", b""] {
            write!(s, "POST {path} HTTP/1.1\r\nhost: a\r\ncontent-length: {}\r\n\r\n", sent.len()).unwrap();
            s.write_all(sent).unwrap();
            let mut head = vec![];
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0];
                s.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with("HTTP/1.1 200") && head.contains(&format!("content-length: {}\r\n", sent.len())), "{path}: {head}");
            let kind = if std::str::from_utf8(sent).is_ok() { "text/plain" } else { "image/png" };
            assert!(head.contains(kind), "{path}: {head}");
            let mut got = vec![0; sent.len()];
            s.read_exact(&mut got).unwrap();
            assert!(got.iter().rev().eq(sent), "{path}: {} bytes", sent.len());
        }
    }
}

/// examples/files: an upload bigger than any whole body may be, checked and
/// listed; one cut off, which isn't; and a download made as it goes.
#[test]
fn files_stream_through_the_sdk() {
    use std::io::{Read, Write};
    let (port, _data) = app("examples/files", "files", None);
    let dial = || {
        let s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s
    };
    let put = |name: &str, body: &[u8], says: usize| {
        let mut s = dial();
        write!(s, "PUT /files/{name} HTTP/1.1\r\nhost: a\r\nconnection: close\r\ncontent-length: {says}\r\n\r\n").unwrap();
        s.write_all(body).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut all = String::new();
        let _ = s.read_to_string(&mut all);
        all
    };
    // CRC-32's own check value.
    assert!(put("nine", b"123456789", 9).contains("\"crc32\":\"cbf43926\""));
    let big = vec![0u8; 3 << 20];
    let got = put("big", &big, big.len());
    assert!(got.starts_with("HTTP/1.1 201") && got.contains(&format!("\"size\":{}", big.len())), "{got}");
    assert!(!put("half", b"1234", 9).contains(" 201 "));
    let names: Vec<String> = get(port, "/files").1.as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().into()).collect();
    assert_eq!(names, ["big", "nine"]);
    let mut s = dial();
    write!(s, "GET /rows.csv?n=200000 HTTP/1.0\r\nhost: a\r\n\r\n").unwrap();
    let mut all = String::new();
    s.read_to_string(&mut all).unwrap();
    let csv = all.split_once("\r\n\r\n").unwrap().1;
    assert!(csv.starts_with("n,square\n1,1\n2,4\n") && csv.ends_with("\n200000,40000000000\n"), "{} bytes", csv.len());
    assert_eq!(csv.lines().count(), 200_001);
}
