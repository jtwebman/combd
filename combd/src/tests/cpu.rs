//! CPU workers, through a real node with one event loop and one CPU thread.

use super::*;
use std::io::{Read, Write};
use std::net::TcpStream;

/// By its path's second letter: `s` computes forever, `t` computes for a
/// while and answers, `c` calls the process `plain`, `d` calls `cpu` (which
/// needs the thread this one has), `x` crashes, and
/// anything else answers at once.
fn guest() -> Vec<u8> {
    let call = |to| format!(r#"{{"to":"{to}","method":"GET","path":"/hi"}}"#);
    let (plain, cpu) = (call("plain"), call("cpu"));
    let (plain_len, cpu_len) = (plain.len(), cpu.len());
    let (plain, cpu) = (plain.replace('"', "\\22"), cpu.replace('"', "\\22"));
    wat::parse_str(format!(
        r#"(module
        (import "combd" "call" (func $call (param i32 i32) (result i32)))
        (import "combd" "pg_read" (func $take (param i32 i32) (result i32)))
        (memory (export "memory") 2)
        (data (i32.const 0) "200 done")
        (data (i32.const 100) "{plain}")
        (data (i32.const 300) "{cpu}")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "handle") (param $p i32) (param $len i32) (result i64)
          (local $c i32) (local $n i32)
          (block $found (loop $l
            (br_if $found (i32.eq (i32.load8_u (local.get $p)) (i32.const 47)))
            (local.set $p (i32.add (local.get $p) (i32.const 1)))
            (br $l)))
          (local.set $c (i32.load8_u offset=1 (local.get $p)))
          (if (i32.eq (local.get $c) (i32.const 115)) (then (loop $l (br $l))))
          (if (i32.eq (local.get $c) (i32.const 116)) (then
            (loop $l
              (local.set $n (i32.add (local.get $n) (i32.const 1)))
              (br_if $l (i32.lt_u (local.get $n) (i32.const 3000000))))))
          (if (i32.eq (local.get $c) (i32.const 120)) (then (unreachable)))
          (if (i32.eq (local.get $c) (i32.const 100)) (then
            (drop (call $call (i32.const 300) (i32.const {cpu_len})))))
          (if (i32.eq (local.get $c) (i32.const 99)) (then
            (local.set $n (call $call (i32.const 100) (i32.const {plain_len})))
            (drop (call $take (i32.const 4) (local.get $n)))
            (return (i64.extend_i32_u (i32.add (local.get $n) (i32.const 4))))))
          (i64.const 8)))"#
    ))
    .unwrap()
}

const APP: &str = r#"
[app]
name = "c"
[http.cpu]
module = "c"
routes = ["/*"]
cpu = true
queue = 1
run_ms = 60000
callers = ["brief", "cpu"]
[http.brief]
module = "c"
routes = ["/spin/brief", "/deadlock/brief"]
cpu = true
run_ms = 200
[http.plain]
module = "c"
routes = ["/plain"]
callers = ["cpu"]
"#;

fn node_on<E: Engine + Sync + Send + 'static>(eng: E, toml: &str, threads: usize) -> (u16, impl Sized)
where
    E::Program: Sync + Send,
{
    let app = store::tempdir::Dir::new();
    std::fs::write(app.0.join("combd.toml"), toml).unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "c"), guest()).unwrap();
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let dir = store::tempdir::Dir::new();
    let (port, x, y) = server_app(eng, http::Config { pg, cpu_threads: threads, ..cfg(&dir.0.join("d"), 1) }, move |_| a);
    (port, (dir, app, x, y))
}

fn node() -> (u16, impl Sized) {
    node_on(streams::interp(), APP, 1)
}

/// A request on its way, on a connection to drop.
fn begin(port: u16, path: &str) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").unwrap();
    s
}

fn rest(mut s: TcpStream) -> String {
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

fn until(port: u16, waiting: i64, running: i64) {
    let is = || (stat(port, "cpu_waiting"), stat(port, "cpu_running"));
    let t = Instant::now();
    while is() != (waiting, running) {
        assert!(t.elapsed() < PATIENCE, "waiting, running: {:?}, want {:?}", is(), (waiting, running));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn holds(port: u16) {
    // One computes forever, and one waits behind it: the next is turned
    // away, and the loop answers everyone else.
    let spins = begin(port, "/spin");
    until(port, 0, 1);
    let waits = begin(port, "/quick");
    until(port, 1, 1);
    let r = rest(begin(port, "/quick"));
    assert!(r.starts_with("HTTP/1.1 503") && r.contains("overloaded"), "{r}");
    for _ in 0..20 {
        assert_eq!(http(port, "GET", "/plain", ""), (200, "done".into()));
    }
    // Its client leaves: it stops, and the one behind has the thread.
    drop(spins);
    let r = rest(waits);
    assert!(r.ends_with("done"), "{r:?}");
    until(port, 0, 0);
    // One in line whose client leaves is out of it.
    let spins = begin(port, "/spin");
    until(port, 0, 1);
    let leaves = begin(port, "/quick");
    until(port, 1, 1);
    drop(leaves);
    until(port, 0, 1);
    let waits = begin(port, "/quick");
    until(port, 1, 1);
    drop(spins);
    let r = rest(waits);
    assert!(r.ends_with("done"), "{r:?}");
    // Past `run_ms`, it's stopped.
    let r = rest(begin(port, "/spin/brief"));
    assert!(r.starts_with("HTTP/1.1 500") && r.contains("run_ms"), "{r}");
    // In a wait too: this one waits for its own thread.
    let t = Instant::now();
    let r = rest(begin(port, "/deadlock/brief"));
    assert!(r.starts_with("HTTP/1.1 500") && r.contains("run_ms"), "{r}");
    assert!(t.elapsed() < Duration::from_secs(20), "it ended with the call's own time, not its own");
    until(port, 0, 0);
    // And its client leaves in one.
    let waits = begin(port, "/deadlock");
    until(port, 1, 1);
    drop(waits);
    until(port, 0, 0);
    assert!(t.elapsed() < Duration::from_secs(25), "it ended with the call's own time");
    // A crash is that job's alone, and a long one gets there.
    assert_eq!(http(port, "GET", "/x", "").0, 500);
    assert_eq!(http(port, "GET", "/t", ""), (200, "done".into()));
    // It waits for another process.
    let (st, body) = http(port, "GET", "/call", "");
    assert!(st == 200 && body.contains("done"), "{st} {body}");
    until(port, 0, 0);
}

#[test]
fn a_cpu_worker_holds_up_nobody_and_can_be_stopped() {
    let (port, _keep) = node();
    holds(port);
}

/// Slow (it compiles), so: `--features aot-lite -- --ignored`. Compiled code
/// can't pause: what stops it is its look at the time between slices.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn a_cpu_worker_compiled() {
    let wasm = guest();
    let dir = store::tempdir::Dir::new();
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    build::build(&wasm, &here.join("aot"), &here.join("target/aot-builds"), &dir.0.join(format!("{}.so", builds::module_id(&wasm))), None, None).unwrap();
    let eng = both::Both { builds: Some(dir.0.clone()), ..both() };
    let (port, _keep) = node_on(eng, &format!("{APP}\n[modules.c]\nengine = \"compiled\"\n"), 1);
    holds(port);
}

/// An instance that takes many requests at once has no place there: refused
/// at the deploy, not at its first request.
#[test]
fn an_event_module_is_no_cpu_worker() {
    let app = store::tempdir::Dir::new();
    std::fs::write(app.0.join("combd.toml"), "[app]\nname = \"c\"\n[http.cpu]\nmodule = \"c\"\nroutes = [\"/*\"]\ncpu = true\n").unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    let wasm = wat::parse_str(r#"(module (memory (export "memory") 1) (func (export "alloc") (param i32) (result i32) (i32.const 0)) (func (export "on_request") (param i64 i32 i32)))"#).unwrap();
    std::fs::write(manifest::module_path(&app.0, "c"), wasm).unwrap();
    let why = http::load_app(&streams::interp(), &app.0).err().unwrap();
    assert!(why.contains("local/c/cpu") && why.contains("on_request"), "{why}");
}

/// Bodies as streams, both ways, for a job: the same as on a loop.
#[test]
fn a_cpu_worker_streams() {
    let (port, _keep) = streams::node_with(streams::interp(), 16, "cpu = true\n", |c, _| c);
    streams::carries(port);
}

#[test]
fn a_node_without_cpu_threads_says_so() {
    let (port, _keep) = node_on(streams::interp(), APP, 0);
    let (st, body) = http(port, "GET", "/quick", "");
    assert!(st == 503 && body.contains("COMBD_CPU_THREADS"), "{st} {body}");
    assert_eq!(http(port, "GET", "/plain", "").0, 200);
}
