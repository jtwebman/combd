//! The cells in a process of their own (`cells::spawn`), from the built
//! binary: a unit test's binary is the test runner, which can't be one.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long to wait for what must happen, however busy the machine.
const PATIENCE: Duration = Duration::from_secs(60);

fn http(port: u16, method: &str, path: &str) -> (u16, String) {
    send(port, method, path, "")
}

fn send(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "{method} {path} HTTP/1.1\r\nhost: localhost\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut r = String::new();
    s.read_to_string(&mut r).unwrap();
    let status = r.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    (status, r.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

/// A port no other test here was given. (The OS may give one twice, once it's
/// let go, and two nodes can listen on one: each test then talks to either.)
fn free_port() -> u16 {
    static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(vec![]);
    let mut given = GIVEN.lock().unwrap();
    loop {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

fn pid(n: u32) -> rustix::process::Pid {
    rustix::process::Pid::from_raw(n as i32).unwrap()
}

/// Process `n` is still there (a zombie counts: its parent hasn't waited).
fn alive(n: u32) -> bool {
    rustix::process::test_kill_process(pid(n)).is_ok()
}

#[test]
fn the_cells_run_in_a_child_that_ends_with_the_node() {
    let port = free_port();
    let dir = std::env::temp_dir().join(format!("combd-child-{}-{port}", std::process::id()));
    let mut node = Command::new(env!("CARGO_BIN_EXE_combd"))
        .args(["serve", "interp", "rust", &port.to_string()])
        .env("COMBD_DATA", &dir)
        .env("COMBD_THREADS", "2")
        .env("COMBD_S3_SECRET", "not-the-cells-business")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(node.stdout.take().unwrap()).lines();
    let cells: u32 = out.by_ref().map_while(Result::ok).find_map(|l| l.split("cells in process ").nth(1).map(|p| p.trim().parse().unwrap())).expect("the cells' process");
    // What the child says of its lockdown, before it serves.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    let locked = out.by_ref().map_while(Result::ok).find_map(|l| l.split_once("cells ").filter(|(_, r)| r.contains("locked down")).map(|(_, r)| r.trim_start_matches("locked down: ").to_string()));
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < PATIENCE, "the node didn't listen");
        std::thread::sleep(Duration::from_millis(20));
    }
    // An object through the child: run, committed, fsynced, answered.
    for n in 1..=3 {
        assert_eq!(http(port, "POST", "/do/room1/incr"), (200, format!("{{\"count\":{n}}}")));
    }
    assert_eq!(http(port, "GET", "/_combd/stats").0, 200);
    #[cfg(target_os = "linux")]
    {
        // An empty environment, which another process of the same user
        // can't read anyway: like the node, the cells are non-dumpable.
        // (A reader that may trace any process sees it, empty.)
        match std::fs::read(format!("/proc/{cells}/environ")) {
            Ok(env) => assert_eq!(env, b"", "the cells start with an empty environment"),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}"),
        }
        // Locked down (`combd_wall`, whose own tests try to get out): a
        // seccomp filter on, and no gaining rights.
        let status = std::fs::read_to_string(format!("/proc/{cells}/status")).unwrap();
        for want in ["NoNewPrivs:\t1", "Seccomp:\t2"] {
            assert!(status.lines().any(|l| l == want), "the cells' process: no {want:?} in\n{status}");
        }
        assert!(locked.as_ref().is_some_and(|l| l.starts_with("landlock ")), "{locked:?}");
    }
    // The node gone (killed: no goodbye), its sockets close, and the
    // child goes with it.
    node.kill().unwrap();
    node.wait().unwrap();
    let start = Instant::now();
    while alive(cells) {
        assert!(start.elapsed() < PATIENCE, "the cells' process outlived the node");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The cells' process killed (C4c): the node starts another, and goes on
/// serving on the same port, every write still there. When the node goes,
/// the new one goes with it.
#[test]
fn a_cells_process_that_dies_is_started_again() {
    let port = free_port();
    let dir = std::env::temp_dir().join(format!("combd-child-again-{}-{port}", std::process::id()));
    let mut node = Command::new(env!("CARGO_BIN_EXE_combd")).args(["serve", "interp", "rust", &port.to_string()]).env("COMBD_DATA", &dir).env("COMBD_THREADS", "2").stdout(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(node.stdout.take().unwrap()).lines();
    let mut next_cells = move || -> u32 { out.by_ref().map_while(Result::ok).find_map(|l| l.split("cells in process ").nth(1).map(|p| p.trim().parse().unwrap())).expect("the cells' process") };
    let first = next_cells();
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < PATIENCE, "the node didn't listen");
        std::thread::sleep(Duration::from_millis(20));
    }
    for n in 1..=3 {
        assert_eq!(http(port, "POST", "/do/room1/incr"), (200, format!("{{\"count\":{n}}}")));
    }
    rustix::process::kill_process(pid(first), rustix::process::Signal::KILL).unwrap();
    let second = next_cells();
    assert_ne!(first, second);
    let start = Instant::now();
    while http(port, "POST", "/do/room1/incr").0 != 200 {
        assert!(start.elapsed() < PATIENCE, "the new cells didn't serve");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(http(port, "GET", "/do/room1/count"), (200, "{\"count\":4}".into()));
    assert!(http(port, "GET", "/_combd/stats").1.contains("\"cells_restarts\":1"));
    assert!(alive(second));
    let start = Instant::now();
    while alive(first) {
        assert!(start.elapsed() < PATIENCE, "the dead cells' process wasn't waited for");
        std::thread::sleep(Duration::from_millis(20));
    }
    node.kill().unwrap();
    node.wait().unwrap();
    let start = Instant::now();
    while alive(second) {
        assert!(start.elapsed() < PATIENCE, "the new cells' process outlived the node");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// examples/jobs, on a node that's killed (no goodbye) again and again while
/// jobs are at work: every job that was taken gets done. (One cut off is
/// tried again once its time is up, so that is short here.)
#[test]
fn jobs_outlive_a_node_that_is_killed() {
    let jobs = concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/jobs");
    let dir = std::env::temp_dir().join(format!("combd-child-jobs-{}", std::process::id()));
    let app = dir.join("jobs");
    std::fs::create_dir_all(app.join("modules")).unwrap();
    std::fs::write(app.join("combd.toml"), std::fs::read_to_string(format!("{jobs}/combd.toml")).unwrap().replace("domains = [\"jobs.localhost\"]", "").replace("timeout_ms = 30000", "timeout_ms = 4000")).unwrap();
    std::fs::copy(format!("{jobs}/target/wasm32-unknown-unknown/release/jobs.wasm"), app.join("modules/jobs.wasm")).expect("build it first: cargo build --release --target wasm32-unknown-unknown in examples/jobs");
    let port = free_port();
    let start = || {
        let node = Command::new(env!("CARGO_BIN_EXE_combd")).args(["serve-app", "interp", app.to_str().unwrap(), &port.to_string()]).env("COMBD_DATA", dir.join("data")).env("COMBD_THREADS", "2").stdout(Stdio::null()).spawn().unwrap();
        let start = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(start.elapsed() < PATIENCE, "the node didn't listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        node
    };
    let mut node = start();
    let mut taken = vec![];
    for round in 0..4 {
        for n in 0..5 {
            let id = format!("r{round}-{n}");
            // Some are quick, some are at work when the node goes.
            let (status, body) = send(port, "PUT", &format!("/api/jobs/{id}"), &format!("{{\"text\": \"a b\", \"ms\": {}}}", n * 300));
            assert_eq!(status, 200, "{body}");
            taken.push(id);
        }
        std::thread::sleep(Duration::from_millis(100 + round * 200));
        node.kill().unwrap();
        node.wait().unwrap();
        node = start();
    }
    let begun = Instant::now();
    for id in taken {
        loop {
            let (_, body) = http(port, "GET", &format!("/api/jobs/{id}"));
            if body.contains("\"state\":\"done\"") && body.contains("\"words\":2") {
                break;
            }
            assert!(begun.elapsed() < PATIENCE * 2, "{id} isn't done: {body}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    node.kill().unwrap();
    node.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deploy's check is the cells' (the node loads no program): an app they
/// refuse doesn't start, and says why.
#[test]
fn the_cells_check_a_deploy_and_say_why_not() {
    let million = concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/million/app");
    let dir = std::env::temp_dir().join(format!("combd-child-check-{}", std::process::id()));
    let app = dir.join("million");
    std::fs::create_dir_all(app.join("modules")).unwrap();
    let toml = std::fs::read_to_string(format!("{million}/combd.toml")).unwrap().replace("engine = \"compiled\"", "engine = \"interpreted\"").replace("memory_kb = 512", "memory_kb = 64");
    std::fs::write(app.join("combd.toml"), toml).unwrap();
    for f in ["million.wasm", "viewer.wasm", "web.wasm"] {
        std::fs::copy(format!("{million}/modules/{f}"), app.join("modules").join(f)).expect("build it first: examples/million/build.sh");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_combd")).args(["serve-app", "interp", app.to_str().unwrap(), "0"]).env("COMBD_DATA", dir.join("data")).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("million/viewer: memory_kb 64 is under this module's starting memory (128 KB)"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// guest-sdk built for wasm32-wasip1, where Rust has a stdout and clocks:
/// what it prints is on the node's log as it runs, marked as its own, and
/// it can't pass for combd's; and Rust's clocks, env, and maps work.
fn an_app_prints_and_tells_the_time(engine: &str, aot: Option<&std::path::Path>) {
    let guest = concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-wasip1/release/combd_guest_sdk.wasm");
    let dir = std::env::temp_dir().join(format!("combd-child-print-{engine}-{}", std::process::id()));
    let app = dir.join("app");
    std::fs::create_dir_all(app.join("modules")).unwrap();
    let run = if engine == "interp" { "" } else { "[modules.guest]\nengine = \"compiled\"\n" };
    std::fs::write(app.join("combd.toml"), format!("[app]\nname = \"p\"\n{run}[http.web]\nmodule = \"guest\"\nroutes = [\"/*\"]\n")).unwrap();
    std::fs::copy(guest, app.join("modules/guest.wasm")).expect("build it first: cargo build --release --target wasm32-wasip1 in guest-sdk");
    let port = free_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_combd"));
    cmd.args(["serve-app", engine, app.to_str().unwrap(), &port.to_string()]).env("COMBD_DATA", dir.join("data")).env("COMBD_THREADS", "2");
    if let Some(d) = aot {
        cmd.env("COMBD_AOT_DIR", d);
    }
    let mut node = cmd.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let (tx, log) = std::sync::mpsc::channel();
    let err = BufReader::new(node.stderr.take().unwrap()).lines();
    // While this is locked, nobody reads the log.
    let reads = std::sync::Arc::new(std::sync::Mutex::new(()));
    let r2 = reads.clone();
    std::thread::spawn(move || err.map_while(Result::ok).for_each(|l| {
        let _reads = r2.lock().unwrap();
        drop(tx.send(l))
    }));
    let until = |what: &str| {
        let mut got: Vec<String> = vec![];
        while !got.last().is_some_and(|l| l.contains(what)) {
            got.push(log.recv_timeout(PATIENCE).unwrap_or_else(|_| panic!("no {what:?} in the log: {got:#?}")));
        }
        got
    };
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < PATIENCE, "the node didn't listen: {:?}", log.try_iter().collect::<Vec<_>>());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(http(port, "GET", "/print").0, 200);
    let got: Vec<String> = until("no end to it").into_iter().filter(|l| !l.starts_with("combd ")).collect();
    let x = |n| "x".repeat(n);
    let want = ["a line", "in 2 pieces", "two", "lines\\r\\u{1b}[1A\\rcombd     not combd's\\u{2028}", &x(16384), &x(16384), &x(40_000 - 2 * 16384), "no end to it"];
    assert_eq!(got, want.map(|l| format!("app       local/p/web: {l}")));

    let (status, body) = http(port, "GET", "/system");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert!(status == 200 && v["ms"].as_u64().unwrap() >= 49 && now - v["wall"].as_u64().unwrap() < 60, "{body}");
    assert_eq!((&v["process"], &v["args"], &v["map"], &v["file"], &v["thread"]), (&"web".into(), &0.into(), &1.into(), &true.into(), &true.into()), "{body}");

    // A panic's words are on its own line, and on the crash's.
    assert_eq!(http(port, "GET", "/print-panic").0, 500);
    let got = until("event cell crashed");
    assert!(got.iter().any(|l| l == "app       local/p/web: it broke") && got.iter().any(|l| l == "app       local/p/web: combd     not combd's"), "{got:#?}");
    assert!(got.iter().any(|l| l.starts_with("event cell trapped: ") && l.contains("it broke | combd     not combd's")), "{got:#?}");

    // Whom it sends to is its own word too, and only the log hears of it.
    assert_eq!(send(port, "POST", "/send", "{\"to\": \"x\\ncombd     not combd's\\u001b[2J\", \"method\": \"POST\", \"path\": \"/\"}").0, 202);
    let got = until("send: ");
    assert_eq!(got.last().unwrap(), "send: denied: web may not call x\\ncombd     not combd's\\u{1b}[2J");

    // A log that's read late (these are more than its pipe holds) isn't the
    // cell's time, of which it has a second.
    let held = reads.lock().unwrap();
    let slow = std::thread::spawn(move || http(port, "GET", "/print-lots/150"));
    std::thread::sleep(Duration::from_millis(1500));
    drop(held);
    assert_eq!(slow.join().unwrap().0, 200);
    until("web: 149 y");

    // More than its share (2 MB at once): the rest is dropped, and counted.
    // (That's said once a second, so how often is the clock's. Every line is
    // in one count or the other.)
    assert_eq!(http(port, "GET", "/print-lots/6000").0, 200);
    let (mut shown, mut lost) = (0, 0);
    while shown + lost < 6000 {
        let l = log.recv_timeout(PATIENCE).unwrap_or_else(|_| panic!("{shown} shown and {lost} dropped, of 6000"));
        shown += l.starts_with("app       local/p/web: ") as usize;
        lost += l.strip_prefix("combd     local/p: ").map_or(0, |l| l.split(' ').next().unwrap().parse::<usize>().unwrap());
    }
    assert!(shown + lost == 6000 && shown >= 1500 && lost > 0, "{shown} shown, {lost} dropped");
    assert_eq!(http(port, "GET", "/hits").0, 200);
    node.kill().unwrap();
    node.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_app_prints_and_tells_the_time_interpreted() {
    an_app_prints_and_tells_the_time("interp", None);
}

/// Slow (it compiles), so: `--features aot-lite -- --ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn an_app_prints_and_tells_the_time_compiled() {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let builds = std::env::temp_dir().join(format!("combd-child-print-builds-{}", std::process::id()));
    std::fs::create_dir_all(&builds).unwrap();
    let wasm = here.join("../guest-sdk/target/wasm32-wasip1/release/combd_guest_sdk.wasm");
    // (As `builds::module_id` names it.)
    let hash = <sha2::Sha256 as sha2::Digest>::digest(std::fs::read(&wasm).unwrap());
    let id: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
    let ok = Command::new(env!("CARGO_BIN_EXE_combd")).arg("aot-build").arg(&wasm).arg(builds.join(format!("{id}.so"))).status().unwrap();
    assert!(ok.success());
    an_app_prints_and_tells_the_time("aot", Some(&builds));
    let _ = std::fs::remove_dir_all(&builds);
}
