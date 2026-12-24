//! Bodies as streams (plan.md, "Bodies as streams"): what can go wrong,
//! each with its test, through a real node and its cells.

use super::*;
use std::io::{Read, Write};
use std::net::TcpStream;

/// What it does is its path's first letter: `e` echoes as it reads, `c`
/// counts what it reads, `n` answers and reads nothing, `x` crashes after
/// five bytes of answer, `p` pours until the client's gone, and `l` says
/// how many times a call told it the client was gone.
pub(super) fn guest() -> Vec<u8> {
    wat::parse_str(
        r#"(module
        (import "combd" "body_read" (func $read (param i32) (result i32)))
        (import "combd" "pg_read" (func $take (param i32 i32) (result i32)))
        (import "combd" "answer_start" (func $start (param i32 i32) (result i32)))
        (import "combd" "answer_write" (func $write (param i32 i32) (result i32)))
        (memory (export "memory") 4)
        (global $lost (mut i32) (i32.const 0))
        (data (i32.const 0) "200 hello200 no thanks200 0")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "combd_bytes"))
        (func $gone (global.set $lost (i32.add (global.get $lost) (i32.const 1))))
        (func $say (param $p i32) (param $n i32) (result i64)
          (i64.or (i64.shl (i64.extend_i32_u (local.get $p)) (i64.const 32)) (i64.extend_i32_u (local.get $n))))
        (func (export "handle") (param $p i32) (param $len i32) (result i64)
          (local $c i32) (local $n i32) (local $sum i64)
          (block $found (loop $l
            (br_if $found (i32.eq (i32.load8_u (local.get $p)) (i32.const 47)))
            (local.set $p (i32.add (local.get $p) (i32.const 1)))
            (br $l)))
          (local.set $c (i32.load8_u offset=1 (local.get $p)))
          (if (i32.eq (local.get $c) (i32.const 101)) (then ;; e
            (drop (call $start (i32.const 0) (i32.const 4)))
            (loop $l
              (local.set $n (call $read (i32.const 65536)))
              (if (i32.lt_s (local.get $n) (i32.const 0)) (then (call $gone)))
              (if (i32.gt_s (local.get $n) (i32.const 0)) (then
                (drop (call $take (i32.const 65536) (i32.const 65536)))
                (if (i32.lt_s (call $write (i32.const 65536) (local.get $n)) (i32.const 0))
                  (then (call $gone)) (else (br $l))))))))
          (if (i32.eq (local.get $c) (i32.const 99)) (then ;; c
            (block $over (loop $l
              (local.set $n (call $read (i32.const 65536)))
              (if (i32.lt_s (local.get $n) (i32.const 0)) (then (call $gone) (br $over)))
              (local.set $sum (i64.add (local.get $sum) (i64.extend_i32_u (local.get $n))))
              (br_if $l (local.get $n))))
            (drop (call $start (i32.const 0) (i32.const 4)))
            (i64.store (i32.const 512) (local.get $sum))
            (drop (call $write (i32.const 512) (i32.const 8)))))
          (if (i32.eq (local.get $c) (i32.const 110)) (then ;; n
            (return (call $say (i32.const 9) (i32.const 13)))))
          (if (i32.eq (local.get $c) (i32.const 120)) (then ;; x
            (drop (call $start (i32.const 0) (i32.const 4)))
            (drop (call $write (i32.const 4) (i32.const 5)))
            (unreachable)))
          (if (i32.eq (local.get $c) (i32.const 112)) (then ;; p
            (drop (call $start (i32.const 0) (i32.const 4)))
            (loop $l
              (br_if $l (i32.gt_s (call $write (i32.const 65536) (i32.const 65536)) (i32.const 0))))
            (call $gone)))
          (if (i32.eq (local.get $c) (i32.const 108)) (then ;; l
            (loop $l (br_if $l (i32.gt_s (call $read (i32.const 9)) (i32.const 0))))
            (i32.store8 (i32.const 26) (i32.add (i32.const 48) (global.get $lost)))
            (return (call $say (i32.const 22) (i32.const 5)))))
          (call $say (i32.const 0) (i32.const 4))))"#,
    )
    .unwrap()
}

/// A node with the guest on every path but `/whole`, which has no streams.
fn node<E: Engine + Sync + Send + 'static>(eng: E, mb: u32) -> (u16, impl Sized)
where
    E::Program: Sync + Send,
{
    node_with(eng, mb, "", |c, _| c)
}

/// The same, with `more` in its manifest, and its settings changed by `set`
/// (given a folder of its own).
pub(super) fn node_with<E: Engine + Sync + Send + 'static>(eng: E, mb: u32, more: &str, set: impl FnOnce(http::Config, &std::path::Path) -> http::Config) -> (u16, impl Sized)
where
    E::Program: Sync + Send,
{
    let app = store::tempdir::Dir::new();
    let toml = format!("[app]\nname = \"s\"\n[http.whole]\nmodule = \"echo\"\nroutes = [\"/whole\"]\n[http.main]\nmodule = \"s\"\nroutes = [\"/*\"]\nstream_mb = {mb}\n{more}");
    std::fs::write(app.0.join("combd.toml"), toml).unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "s"), guest()).unwrap();
    std::fs::write(manifest::module_path(&app.0, "echo"), echo(true)).unwrap();
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let dir = store::tempdir::Dir::new();
    let (port, x, y) = server_app(eng, set(http::Config { pg, ..cfg(&dir.0.join("d"), 1) }, &dir.0), move |_| a);
    (port, (dir, app, x, y))
}

pub(super) fn interp() -> interp::Interp {
    interp::Interp { max_pages: 16384 }
}

fn dial(port: u16) -> TcpStream {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

fn head(s: &mut impl Read) -> String {
    let (mut h, mut b) = (vec![], [0]);
    while !h.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap_or_else(|e| panic!("{e} after {:?}", String::from_utf8_lossy(&h)));
        h.push(b[0]);
    }
    String::from_utf8(h).unwrap()
}

/// A chunked answer's body, and whether its end came.
fn body(s: &mut impl Read) -> (Vec<u8>, bool) {
    let (mut d, mut out, mut buf) = (stream::Chunked::default(), vec![], [0; 16384]);
    while !d.done() {
        match s.read(&mut buf) {
            Ok(n) if n > 0 => assert_eq!(d.feed(&buf[..n], &mut out, usize::MAX).unwrap(), n, "bytes after the end"),
            _ => return (out, false),
        }
    }
    (out, true)
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ (i >> 13) as u8).collect()
}

fn chunked(b: &[u8], sizes: &[usize]) -> Vec<u8> {
    let (mut out, mut at, mut i) = (vec![], 0, 0);
    while at < b.len() {
        let n = sizes[i % sizes.len()].min(b.len() - at);
        out.extend_from_slice(format!("{n:x};x=y\r\n").as_bytes());
        out.extend_from_slice(&b[at..at + n]);
        out.extend_from_slice(b"\r\n");
        (at, i) = (at + n, i + 1);
    }
    out.extend_from_slice(b"0\r\nx-sum: 1\r\n\r\n");
    out
}

/// How often the node's cells heard that a client was gone. Each cell has
/// its own count, so this holds one request more open at once than the last
/// time (`held`): with at most one cell busy elsewhere in between, that's
/// every cell there is.
fn lost(port: u16, held: &mut usize) -> u32 {
    *held += 1;
    let mut all: Vec<TcpStream> = (0..*held).map(|_| dial(port)).collect();
    for s in &mut all {
        write!(s, "POST /lost HTTP/1.1\r\nhost: a\r\nexpect: 100-continue\r\ncontent-length: 1\r\n\r\n").unwrap();
        assert!(head(s).starts_with("HTTP/1.1 100"));
    }
    all.iter_mut().map(|s| {
        s.write_all(b"x").unwrap();
        head(s);
        let mut n = [0];
        s.read_exact(&mut n).unwrap();
        (n[0] - b'0') as u32
    }).sum()
}

/// The cell hears that its client is gone, soon.
fn hears(port: u16, held: &mut usize, was: u32) {
    let t = std::time::Instant::now();
    while lost(port, held) <= was {
        assert!(t.elapsed() < Duration::from_secs(10), "the cell never heard its client was gone");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn carries(port: u16) {
    let mut s = dial(port);
    // One connection for all of it: each answer ends where it says.
    for n in [0, 1, 5, 65_535, stream::WINDOW - 1, stream::WINDOW, stream::WINDOW + 1, 6 << 20] {
        let want = bytes(n);
        for chunks in [&[][..], &[1000, 1, 70_000], &[n.max(1)]] {
            let (h, b) = match chunks {
                [] => (format!("content-length: {n}"), want.clone()),
                sizes => ("transfer-encoding: chunked".into(), chunked(&want, sizes)),
            };
            let mut w = s.try_clone().unwrap();
            let sender = std::thread::spawn(move || {
                write!(w, "POST /echo HTTP/1.1\r\nhost: a\r\n{h}\r\n\r\n").unwrap();
                w.write_all(&b).unwrap();
            });
            let h = head(&mut s);
            assert!(h.starts_with("HTTP/1.1 200") && h.contains("transfer-encoding: chunked") && !h.contains("content-length"), "{h}");
            let (got, whole) = body(&mut s);
            assert!(whole && got == want, "{n} bytes in chunks of {chunks:?}: {} came back, whole: {whole}", got.len());
            sender.join().unwrap();
        }
    }
    assert_eq!(lost(port, &mut 1), 0);
}

#[test]
fn streams_carry_bodies_of_any_size() {
    let (port, _keep) = node(interp(), 16);
    carries(port);
}

/// Slow (it compiles), so: `--features aot-lite -- --ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn streams_carry_bodies_compiled() {
    let wasm = guest();
    let dir = store::tempdir::Dir::new();
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    build::build(&wasm, &here.join("aot"), &here.join("target/aot-builds"), &dir.0.join(format!("{}.so", builds::module_id(&wasm))), None, None).unwrap();
    let eng = both::Both { builds: Some(dir.0.clone()), ..both() };
    let (port, _keep) = node_with(eng, 16, "[modules.s]\nengine = \"compiled\"\n", |c, _| c);
    carries(port);
    // (A loop shows its processes' times every 250 ms.)
    let engine = || serde_json::from_str::<serde_json::Value>(&http(port, "GET", "/_combd/stats", "").1).unwrap()["procs"]["local/s/main"]["engine"].clone();
    let t = Instant::now();
    while engine().is_null() && t.elapsed() < PATIENCE {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(engine(), "compiled");
}

#[test]
fn a_client_that_leaves_is_heard_of() {
    let (port, _keep) = node(interp(), 16);
    let mut held = 1;
    // In the middle of its body.
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: 1000000\r\n\r\n").unwrap();
    s.write_all(&bytes(300_000)).unwrap();
    drop(s);
    hears(port, &mut held, 0);
    // It stops sending, and still listens: told so, and the cell too.
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: 1000000\r\n\r\nshort").unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 400"));
    hears(port, &mut held, 1);
    // Chunked, with no last chunk.
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n").unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 400"));
    hears(port, &mut held, 2);
    // In the middle of an answer that never ends, which it read slowly.
    let mut s = dial(port);
    write!(s, "GET /pour HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
    head(&mut s);
    let mut some = vec![0; 3 << 20];
    s.read_exact(&mut some).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    s.read_exact(&mut some).unwrap_or_else(|e| panic!("waiting on a slow client isn't losing it: {e}"));
    drop(s);
    hears(port, &mut held, 3);
}

#[test]
fn an_answer_before_the_body_ends_closes_and_the_rest_is_no_request() {
    let (port, _keep) = node(interp(), 16);
    let mut s = dial(port);
    write!(s, "POST /no HTTP/1.1\r\nhost: a\r\ncontent-length: 100000\r\n\r\n").unwrap();
    let _ = s.write_all(&b"GET /lost HTTP/1.1\r\nhost: a\r\n\r\n".repeat(1000));
    let mut all = vec![];
    let _ = s.read_to_end(&mut all);
    let all = String::from_utf8_lossy(&all);
    assert!(all.starts_with("HTTP/1.1 200") && all.ends_with("no thanks"), "{all}");
    assert_eq!(all.matches("HTTP/1.1").count(), 1, "{all}");
}

#[test]
fn a_crash_in_an_answer_cuts_it_off() {
    let (port, _keep) = node(interp(), 16);
    let mut s = dial(port);
    write!(s, "GET /x HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    assert_eq!(body(&mut s), (b"hello".to_vec(), false));
    assert_eq!(http(port, "GET", "/lost", "").0, 200, "the node goes on");
}

#[test]
fn a_body_past_stream_mb_is_refused() {
    let (port, _keep) = node(interp(), 1);
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: 1048577\r\n\r\n").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 413"));
    for (n, status) in [(1 << 20, "200"), ((1 << 20) + 1, "413")] {
        let mut s = dial(port);
        write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n").unwrap();
        let _ = s.write_all(&chunked(&bytes(n), &[9000]));
        let h = head(&mut s);
        assert!(h.starts_with(&format!("HTTP/1.1 {status}")), "{n}: {h}");
        if status == "200" {
            assert_eq!(body(&mut s), ((n as u64).to_le_bytes().to_vec(), true));
        }
    }
}

#[test]
fn a_stream_refuses_what_could_smuggle_a_request() {
    let (port, _keep) = node(interp(), 1);
    for (path, heads, b) in [
        ("/count", "transfer-encoding: chunked\r\ncontent-length: 5", "0\r\n\r\n"),
        ("/count", "content-length: 5\r\ntransfer-encoding: chunked", "0\r\n\r\n"),
        ("/count", "transfer-encoding: chunked\r\ntransfer-encoding: chunked", "0\r\n\r\n"),
        ("/count", "transfer-encoding: gzip, chunked", "0\r\n\r\n"),
        ("/count", "transfer-encoding: identity", ""),
        ("/count", "transfer-encoding: chunked", "5\nhello"),
        ("/count", "transfer-encoding: chunked", "5\r\nhello!\r\n0\r\n\r\n"),
        ("/count", "content-length: 5\r\ncontent-length: 6", "hello!"),
        ("/whole", "transfer-encoding: chunked", "0\r\n\r\n"),
    ] {
        let mut s = dial(port);
        write!(s, "POST {path} HTTP/1.1\r\nhost: a\r\n{heads}\r\n\r\n{b}GET /lost HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
        let mut all = vec![];
        let _ = s.read_to_end(&mut all);
        let all = String::from_utf8_lossy(&all);
        assert!(all.starts_with("HTTP/1.1 400") && all.matches("HTTP/1.1").count() == 1, "{heads:?} {b:?}: {all}");
    }
}

#[test]
fn old_clients_heads_and_expect() {
    let (port, _keep) = node(interp(), 1);
    // HTTP/1.0 knows no chunks: the bytes, then the end of the connection.
    let mut s = dial(port);
    write!(s, "POST /echo HTTP/1.0\r\nhost: a\r\ncontent-length: 5\r\n\r\nhello").unwrap();
    let h = head(&mut s);
    assert!(h.contains("connection: close") && !h.contains("chunked"), "{h}");
    let mut b = vec![];
    s.read_to_end(&mut b).unwrap();
    assert_eq!(b, b"hello");
    // HEAD: no body, and the connection goes on.
    let mut s = dial(port);
    write!(s, "HEAD /count HTTP/1.1\r\nhost: a\r\n\r\nPOST /echo HTTP/1.1\r\nhost: a\r\nexpect: 100-continue\r\ncontent-length: 2\r\n\r\n").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    assert!(head(&mut s).starts_with("HTTP/1.1 100"));
    s.write_all(b"hi").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    assert_eq!(body(&mut s), (b"hi".to_vec(), true));
}

/// Over TLS: an upload that comes faster than it's read (its head used to be
/// lost behind it), one that comes back, and an answer the client leaves.
#[test]
fn streams_over_tls() {
    let certs = store::tempdir::Dir::new();
    wire::make_certs(&certs.0, 1).unwrap();
    // What's read at once, so small that an upload is always past it.
    let lim = http::Limits { max_body: 1000, max_header_bytes: 1000, ..http::Limits::default() };
    let pair = (certs.0.join("node0.pem"), certs.0.join("node0.key"));
    let (port, _keep) = node_with(interp(), 16, "", |c, _| http::Config { tls: Some(pair), limits: lim, ..c });
    let dial = || {
        let s = tls_to(port, &certs.0.join("ca.pem"));
        s.sock.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s
    };
    let mut s = dial();
    for n in [0, 1, 300_000, 6 << 20] {
        let mut all = format!("POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: {n}\r\n\r\n").into_bytes();
        all.extend(bytes(n));
        s.write_all(&all).unwrap();
        s.flush().unwrap();
        assert!(head(&mut s).starts_with("HTTP/1.1 200"));
        assert_eq!(body(&mut s), ((n as u64).to_le_bytes().to_vec(), true), "{n} bytes");
    }
    let want = bytes(200_000);
    write!(s, "POST /echo HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n").unwrap();
    s.write_all(&chunked(&want, &[7000, 3])).unwrap();
    s.flush().unwrap();
    head(&mut s);
    assert!(body(&mut s) == (want, true), "it came back as it went");
    let mut s = dial();
    write!(s, "GET /pour HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
    head(&mut s);
    s.read_exact(&mut vec![0; 3 << 20]).unwrap();
    drop(s);
    // The one worker that poured is free again only once it's heard.
    let t = std::time::Instant::now();
    loop {
        let mut s = dial();
        write!(s, "GET /lost HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
        if read_answer(&mut s).1 == "1" {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "the cell never heard its client was gone");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A client that stops, sending or taking, is given up on; one that's only
/// slow isn't.
#[test]
fn a_client_that_stops_is_given_up_on() {
    let lim = http::Limits { read_timeout: Duration::from_millis(1500), ..http::Limits::default() };
    let (port, _keep) = node_with(interp(), 16, "", |c, _| http::Config { limits: lim, ..c });
    let mut held = 1;
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: 10\r\n\r\nhalf").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 408"));
    hears(port, &mut held, 0);
    // It takes none of the answer. (Its end stays open here.)
    let mut s = dial(port);
    write!(s, "GET /pour HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
    hears(port, &mut held, 1);
    drop(s);
    // Slow: twice the limit in all, never that long between bytes.
    let mut s = dial(port);
    write!(s, "POST /count HTTP/1.1\r\nhost: a\r\ncontent-length: 30\r\n\r\n").unwrap();
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        s.write_all(b"x").unwrap();
    }
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    assert_eq!(body(&mut s), (30u64.to_le_bytes().to_vec(), true));
}

/// The cells' process dies in the middle: the answer breaks off, an upload
/// is told to try again, and the next requests are served.
#[test]
fn a_stream_ends_with_the_cells_process() {
    let kill: Arc<AtomicBool> = Arc::default();
    let k = kill.clone();
    let (port, _keep) = node_with(interp(), 16, "", move |c, _| http::Config { cells_kill: k, ..c });
    let mut pour = dial(port);
    write!(pour, "GET /pour HTTP/1.1\r\nhost: a\r\n\r\n").unwrap();
    head(&mut pour);
    let mut up = dial(port);
    write!(up, "POST /count HTTP/1.1\r\nhost: a\r\nexpect: 100-continue\r\ncontent-length: 10\r\n\r\n").unwrap();
    assert!(head(&mut up).starts_with("HTTP/1.1 100"));
    kill.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(!body(&mut pour).1, "an answer cut off never looks whole");
    assert!(head(&mut up).starts_with("HTTP/1.1 503"));
    let t = std::time::Instant::now();
    while http(port, "GET", "/lost", "").0 != 200 {
        assert!(t.elapsed() < Duration::from_secs(20), "the cells never came back");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `call` has whole bodies only: a stream's calls say -1 there, at once,
/// and what the module returns is the answer. (They waited for a body that
/// never came; and an answer begun took down the loop's cells, everyone's.)
#[test]
fn a_call_is_no_stream() {
    let more = "callers = [\"asks\"]\n[http.asks]\nmodule = \"asks\"\nroutes = [\"/call\", \"/hits\"]\n";
    let app = store::tempdir::Dir::new();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(app.0.join("combd.toml"), format!("[app]\nname = \"s\"\n[http.main]\nmodule = \"s\"\nroutes = [\"/s/*\"]\nstream_mb = 1\n{more}")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "s"), guest()).unwrap();
    std::fs::write(manifest::module_path(&app.0, "asks"), cells::tests::built("guest-sdk")).unwrap();
    let a = http::load_app(&interp(), &app.0).unwrap_or_else(|e| panic!("{e}")).0;
    let dir = store::tempdir::Dir::new();
    let (port, ..) = server_app(interp(), cfg(&dir.0.join("d"), 1), move |_| a);
    for (path, want) in [("/n", "no thanks"), ("/p", "hello"), ("/e", "hello"), ("/c", "hello")] {
        let ask = serde_json::json!({ "to": "main", "path": path, "body": "hi", "timeout_ms": 3000 });
        let (st, r) = http(port, "POST", "/call", &ask.to_string());
        assert!(st == 200 && r.contains("\"status\":200") && (r.contains(want) || path != "/n"), "{path}: {st} {r}");
    }
    assert_eq!(http(port, "GET", "/hits", "").1, "{\"hits\":1}", "its cell is still there");
}
