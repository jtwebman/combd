//! Fetches that stream (plan.md, "A fetch that streams"), through a real
//! node and its cells: a plain worker (guest-relay) and an async one
//! (guest-sdk/src/relay.rs), which do the same.

use super::streams::*;
use super::*;
use fetch::tests::{head_of, serve};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// What the servers saw.
#[derive(Default)]
struct Seen {
    /// Requests that are there now.
    open: AtomicUsize,
    /// Bodies that ended as they should, and ones that broke off.
    whole: AtomicUsize,
    cut: AtomicUsize,
}

/// Counts a request that's there, until it isn't.
struct Here<'a>(&'a Seen);
impl Drop for Here<'_> {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Relaxed);
    }
}

/// A server whose answer is its path's. It takes the whole body first.
fn server() -> (u16, Arc<Seen>) {
    let seen = Arc::<Seen>::default();
    let s2 = seen.clone();
    let to = serve(move |mut s| {
        s2.open.fetch_add(1, Relaxed);
        let _here = Here(&s2);
        let (head, first) = head_of(&mut s);
        let path = head.split(' ').nth(1).unwrap().to_string();
        let keep = path == "/back";
        let (mut kept, mut n) = (vec![], 0usize);
        let mut took = |b: &[u8]| {
            n += b.len();
            if keep {
                kept.extend_from_slice(b);
            }
        };
        if path != "/early" {
            let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map(|n| n.parse::<usize>().unwrap());
            let (mut c, mut buf, mut got, mut sum) = (stream::Chunked::default(), vec![0; 1 << 20], first, 0);
            let none = len.is_none() && !head.contains("transfer-encoding");
            let whole = none || loop {
                let mut out = vec![];
                if len.is_some() {
                    out = got;
                } else {
                    c.feed(&got, &mut out, usize::MAX).unwrap();
                }
                sum += out.len();
                took(&out);
                if len.map_or(c.done(), |n| n == sum) {
                    break true;
                }
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => got = buf[..n].to_vec(),
                    _ => break false,
                }
            };
            (if whole { &s2.whole } else { &s2.cut }).fetch_add(1, Relaxed);
            if !whole {
                return;
            }
        }
        let mut say = |b: &[u8]| s.write_all(b).is_ok();
        match path.as_str() {
            "/back" => {
                say(format!("HTTP/1.1 201 Made\r\ncontent-length: {}\r\n\r\n", kept.len()).as_bytes());
                say(&kept);
            }
            // As many bytes as came, and not the same ones.
            "/more" => {
                say(format!("HTTP/1.1 200 OK\r\ncontent-length: {n}\r\n\r\n").as_bytes());
                let b = vec![9; 1 << 20];
                while n > 0 && say(&b[..n.min(b.len())]) {
                    n -= n.min(b.len());
                }
            }
            "/cut" => {
                say(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n");
            }
            "/early" => {
                say(b"HTTP/1.1 403 No\r\nconnection: close\r\ncontent-length: 2\r\n\r\nno");
                let _ = s.read_to_end(&mut vec![]);
            }
            "/pour" => {
                say(b"HTTP/1.1 200 OK\r\n\r\n");
                while say(&[5; 65536]) {}
            }
            // It starts, and says no more.
            "/quiet" => {
                say(b"HTTP/1.1 200 OK\r\n\r\nhello");
                let _ = s.read(&mut [0]);
            }
            "/drip" => {
                say(b"HTTP/1.1 200 OK\r\n\r\n");
                for _ in 0..15 {
                    std::thread::sleep(Duration::from_millis(200));
                    say(b".");
                }
            }
            "/silent" => {
                let _ = s.read(&mut [0]);
            }
            p => panic!("{p}"),
        }
    });
    (to.trim_end_matches('/').rsplit(':').next().unwrap().parse().unwrap(), seen)
}

const FETCH: &str = "fetch = [\"127.0.0.1\"]\ntimeout_ms = 1500\n";

fn sync_guest() -> Vec<u8> {
    cells::tests::built("guest-relay")
}

/// Each test is for both: `f` has the node's port.
fn each(f: fn(u16, bool)) {
    let (port, _keep) = node_of(interp(), &sync_guest(), 1100, FETCH, |c, _| c);
    f(port, false);
    let (port, _keep) = node_of(interp(), &guest_async(), 1100, &format!("{FETCH}max_concurrent = 1000\n"), |c, _| c);
    f(port, true);
    nothing_left(port);
}

fn ask(port: u16, what: &str) -> TcpStream {
    let mut s = dial(port);
    write!(s, "{what}").unwrap();
    s
}

fn answer(s: &mut TcpStream) -> (u16, String) {
    let (h, b) = read_answer(s);
    (h.split(' ').nth(1).unwrap().parse().unwrap(), b)
}

fn at(seen: &AtomicUsize, n: usize) -> bool {
    eventually(3000, || seen.load(Relaxed) == n)
}

fn carries(port: u16, _: bool) {
    carry(port, "relay", "");
}

fn pipes_carry(port: u16, _: bool) {
    carry(port, "pipe", "> ");
}

#[test]
fn a_pipe_carries_both_ways() {
    each(pipes_carry);
}

fn carry(port: u16, how: &str, first: &str) {
    let (to, seen) = server();
    let mut s = dial(port);
    let mut asked = 0;
    for n in [0, 1, 65_535, 65_536, stream::WINDOW, stream::WINDOW + 1, 3 << 20] {
        let want = bytes(n);
        for q in [String::new(), format!("&length={n}")] {
            let mut w = s.try_clone().unwrap();
            let b = chunked(&want, &[1000, 70_000]);
            let q = if n > 0 && how == "pipe" && asked % 4 == 3 { q + "&first=1" } else { q };
            let how = how.to_string();
            let sender = std::thread::spawn(move || {
                write!(w, "POST /{how}?port={to}&path=back{q} HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n").unwrap();
                w.write_all(&b).unwrap();
            });
            let h = head(&mut s);
            assert!(h.starts_with("HTTP/1.1 201"), "{h}");
            assert!(body(&mut s) == ([first.as_bytes(), &want].concat(), true), "{n} bytes");
            sender.join().unwrap();
            asked += 1;
        }
    }
    assert!(at(&seen.whole, asked) && at(&seen.open, 0));
}

#[test]
fn a_relay_carries_both_ways() {
    each(carries);
}

/// What breaks off is never whole, on either side.
fn breaks(port: u16, _: bool) {
    break_off(port, "relay", "");
}

fn pipes_break(port: u16, _: bool) {
    break_off(port, "pipe", "> ");
}

#[test]
fn a_pipe_that_breaks_off_is_never_whole() {
    each(pipes_break);
}

fn break_off(port: u16, how: &str, first: &str) {
    let (to, seen) = server();
    let mut s = ask(port, &format!("POST /{how}?port={to}&path=cut HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    assert_eq!(body(&mut s), (format!("{first}hello").into_bytes(), false));
    // The client leaves in the middle of its body, or stops sending it.
    for (i, (q, leaves)) in [("", true), ("&length=1000000", true), ("", false), ("&length=1000000", false)].into_iter().enumerate() {
        let mut s = ask(port, &format!("POST /{how}?port={to}&path=back{q} HTTP/1.1\r\nhost: a\r\ncontent-length: 1000000\r\n\r\n"));
        s.write_all(&bytes(400_000)).unwrap();
        assert!(at(&seen.open, 1), "it's on its way");
        if leaves {
            drop(s);
        } else {
            s.shutdown(std::net::Shutdown::Write).unwrap();
            assert!(head(&mut s).starts_with("HTTP/1.1 400"));
        }
        assert!(at(&seen.cut, i + 1), "{i}: {} cut, {} whole", seen.cut.load(Relaxed), seen.whole.load(Relaxed));
    }
    assert_eq!(seen.whole.load(Relaxed), 1);
    // A body that's not as long as was said.
    for n in [5, 7] {
        let mut s = ask(port, &format!("POST /{how}?port={to}&path=back&length=6 HTTP/1.1\r\nhost: a\r\ncontent-length: {n}\r\n\r\n{}", "x".repeat(n)));
        let (h, b) = answer(&mut s);
        assert!(h == 599 && b.contains("of a body than"), "{h} {b}");
    }
    assert!(at(&seen.cut, 6) && at(&seen.open, 0));
}

#[test]
fn a_relay_that_breaks_off_is_never_whole() {
    each(breaks);
}

/// A server that has heard enough says so, and the cell gets that and not
/// an error.
fn early(port: u16, _: bool) {
    let (to, seen) = server();
    let mut s = ask(port, &format!("POST /relay?port={to}&path=early HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n"));
    // (The cell learns of it when it writes more.)
    let t = Instant::now();
    s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    while s.peek(&mut [0]).is_err() {
        assert!(t.elapsed() < PATIENCE);
        let _ = s.write_all(b"5\r\nhello\r\n");
    }
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 403"));
    assert_eq!(body(&mut s), (b"no".to_vec(), true));
    assert!(at(&seen.open, 0));
}

#[test]
fn a_relay_hears_an_early_answer() {
    each(early);
}

/// What's piped to a client goes on when its cell is done, for as long as it
/// takes (`timeout_ms` is 1.5 s here), and ends when either side does.
fn pipes_go_on(port: u16, many: bool) {
    let (to, seen) = server();
    let pipe = |path: &str| ask(port, &format!("POST /pipe?port={to}&path={path} HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    let mut s = pipe("drip");
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    if many {
        // (The one that asks is all there is.)
        assert!(eventually(1000, || get(port, "/held").contains("\"reqs\":1,")));
    }
    assert_eq!(body(&mut s), (b"> ...............".to_vec(), true));
    // The connection is good for more.
    write!(s, "POST /pipe?port={to}&path=early HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n").unwrap();
    assert!(head(&mut s).starts_with("HTTP/1.1 403"));
    assert_eq!(body(&mut s), (b"> no".to_vec(), true));
    // One that never ends, to a client that reads some and leaves.
    let mut s = pipe("pour");
    let h = head(&mut s);
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
    s.read_exact(&mut vec![0; 3 << 20]).unwrap();
    assert!(at(&seen.open, 1));
    drop(s);
    assert!(at(&seen.open, 0), "its client left");
    let mut s = pipe("quiet");
    head(&mut s);
    assert!(at(&seen.open, 1));
    drop(s);
    assert!(at(&seen.open, 0), "its client left, and nothing came");
    // Its cell crashes with the answer piped, but not returned.
    let mut s = ask(port, &format!("POST /pipe?port={to}&path=quiet&crash=1 HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    head(&mut s);
    assert!(!body(&mut s).1 && at(&seen.open, 0));
    // The server takes only some of the body before it answers.
    let mut s = ask(port, &format!("POST /pipe?port={to}&path=early HTTP/1.1\r\nhost: a\r\ncontent-length: 100000000\r\n\r\n"));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    for _ in 0..100 {
        if s.write_all(&[1; 100_000]).is_err() {
            break;
        }
    }
    assert!(head(&mut s).starts_with("HTTP/1.1 403"));
    assert_eq!(body(&mut s), (b"> no".to_vec(), true));
    drop(s);
    assert!(at(&seen.open, 0));
}

#[test]
fn a_pipe_goes_on_without_its_cell() {
    each(pipes_go_on);
}

/// Called wrongly it says so, and what can't get the rest breaks off.
#[test]
fn a_pipe_that_cant_be_breaks_off() {
    let (port, _keep) = node_of(interp(), &sync_guest(), 16, FETCH, |c, _| c);
    let (to, seen) = server();
    let mut s = ask(port, &format!("POST /mispipe?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    let h = head(&mut s);
    assert!(h.contains("\r\nx: [-1, -1, 0, -1, -1]\r\n"), "{h}");
    assert!(!body(&mut s).1);
    assert!(at(&seen.open, 0));
    // Where there are no streams, there's nothing to pipe.
    let (port, _keep) = node_of(interp(), &sync_guest(), 16, &format!("{FETCH}[http.plain]\nmodule = \"s\"\nroutes = [\"/pipe\"]\n{FETCH}"), |c, _| c);
    let to = format!("/pipe?port={to}&path=back");
    assert_eq!(http(port, "POST", &to, "x"), (400, "gone".into()));
    let (code, b) = http(port, "GET", &to, "");
    assert!(code == 500 && b.contains("stream_mb"), "{code} {b}");
    assert!(at(&seen.open, 0));
}

/// However a request ends, its fetches do too, and their places are free.
fn ends(port: u16, _: bool) {
    let (to, seen) = server();
    let mut s = ask(port, &format!("GET /leave?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\n\r\n"));
    assert_eq!(answer(&mut s).1, "200");
    assert!(at(&seen.open, 0), "it returned");
    let mut s = ask(port, &format!("GET /crash?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\n\r\n"));
    assert_eq!(answer(&mut s).0, 500);
    assert!(at(&seen.open, 0), "it crashed");
    // Its client leaves while it takes an answer with no end, or waits for one.
    for path in ["pour", "quiet", "silent"] {
        let s = ask(port, &format!("GET /take?port={to}&path={path} HTTP/1.1\r\nhost: a\r\n\r\n"));
        assert!(at(&seen.open, 1));
        std::thread::sleep(Duration::from_millis(100));
        drop(s);
        assert!(at(&seen.open, 0), "{path}: its client left");
    }
    // The 101st is refused, and doesn't harm the others.
    let mut s = ask(port, &format!("GET /lots?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\n\r\n"));
    assert_eq!(answer(&mut s), (200, "1".into()));
    assert!(at(&seen.open, 0));
}

#[test]
fn a_fetch_ends_with_its_request() {
    each(ends);
}

/// `timeout_ms` (1.5 s here) isn't for what a cell waits on a server that
/// goes on sending.
fn slow(port: u16, _: bool) {
    let (to, seen) = server();
    let mut s = ask(port, &format!("GET /take?port={to}&path=drip HTTP/1.1\r\nhost: a\r\n\r\n"));
    assert_eq!(answer(&mut s), (200, "15 Ok(None)".into()));
    assert!(at(&seen.open, 0));
}

#[test]
fn a_slow_server_takes_the_time_it_takes() {
    each(slow);
}

/// A fetch is its own request's, by its handle and any guess at it.
#[test]
fn a_fetch_is_its_requests_alone() {
    let (port, _keep) = node_of(interp(), &sync_guest(), 16, FETCH, |c, _| c);
    let (to, seen) = server();
    let mut s = ask(port, &format!("POST /mine?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n"));
    assert!(head(&mut s).starts_with("HTTP/1.1 200"));
    let mut line = String::new();
    while !line.ends_with("\r\n") || line.len() < 5 {
        let mut b = [0];
        s.read_exact(&mut b).unwrap();
        line.push(b[0] as char);
    }
    let h: u64 = line.trim().rsplit("\r\n").next().unwrap().parse().unwrap_or_else(|_| {
        // (The size came first.)
        let mut b = String::new();
        while !b.ends_with("\r\n") {
            let mut one = [0];
            s.read_exact(&mut one).unwrap();
            b.push(one[0] as char);
        }
        b.trim().parse().unwrap()
    });
    for h in [h, h + 1, 0, u64::MAX, h | 1 << 63] {
        let mut t = ask(port, &format!("GET /steal?h={h} HTTP/1.1\r\nhost: a\r\n\r\n"));
        let (code, r) = answer(&mut t);
        let r: Vec<i64> = serde_json::from_str(&r).unwrap();
        assert!(code == 200 && r[0] > 0 && r[1..] == [-1; 4], "{h}: {r:?}");
    }
    assert_eq!(seen.open.load(Relaxed), 1);
    s.write_all(b"0\r\n\r\n").unwrap();
    let mut all = String::new();
    while !all.ends_with("0\r\n\r\n") {
        let mut b = [0; 100];
        let n = s.read(&mut b).unwrap();
        assert!(n > 0);
        all += std::str::from_utf8(&b[..n]).unwrap();
    }
    assert!(all.contains(" mine"), "{all}");
    assert!(at(&seen.open, 0));
}

/// The cells' process dies: its fetches stop, and their places are free.
#[test]
fn a_fetch_ends_with_the_cells_process() {
    let kill: Arc<AtomicBool> = Arc::default();
    let k = kill.clone();
    let (port, _keep) = node_of(interp(), &sync_guest(), 16, FETCH, move |c, _| http::Config { cells_kill: k, ..c });
    let (to, seen) = server();
    let mut s = ask(port, &format!("POST /relay?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    assert!(head(&mut s).starts_with("HTTP/1.1 200") && at(&seen.open, 1));
    let mut p = ask(port, &format!("POST /pipe?port={to}&path=quiet HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"));
    assert!(head(&mut p).starts_with("HTTP/1.1 200") && at(&seen.open, 2));
    kill.store(true, Relaxed);
    assert!(!body(&mut s).1 && !body(&mut p).1);
    assert!(at(&seen.open, 0));
}

/// Servers that say nothing, and clients that take nothing, on one instance:
/// the others go on as if they weren't there.
fn others(port: u16) {
    let (to, seen) = server();
    let quiet: Vec<_> = (0..20).map(|_| ask(port, &format!("GET /take?port={to}&path=silent HTTP/1.1\r\nhost: a\r\n\r\n"))).collect();
    let full: Vec<_> = (0..20).map(|_| ask(port, &format!("POST /relay?port={to}&path=pour HTTP/1.1\r\nhost: a\r\ncontent-length: 0\r\n\r\n"))).collect();
    assert!(at(&seen.open, 40));
    let t = Instant::now();
    let want = bytes(1 << 20);
    let mut s = ask(port, &format!("POST /relay?port={to}&path=back HTTP/1.1\r\nhost: a\r\ncontent-length: 1048576\r\n\r\n"));
    s.write_all(&want).unwrap();
    head(&mut s);
    assert!(body(&mut s) == (want, true));
    assert!(t.elapsed() < Duration::from_secs(5), "it was held up: {:?}", t.elapsed());
    assert!(get(port, "/held").contains("\"reqs\":41"));
    drop((quiet, full));
    assert!(at(&seen.open, 0));
    // Reads and writes that are given up, and gone on with.
    let want = bytes(700_000);
    let mut s = ask(port, &format!("POST /giveup?port={to}&path=back HTTP/1.1\r\nhost: a\r\ncontent-length: 700000\r\n\r\n"));
    s.write_all(&want).unwrap();
    head(&mut s);
    assert!(body(&mut s) == (want, true), "given up and gone on");
    nothing_left(port);
}

#[test]
fn slow_fetches_hold_up_nobody() {
    let (port, _keep) = node_of(interp(), &guest_async(), 16, &format!("{FETCH}max_concurrent = 1000\n"), |c, _| c);
    others(port);
}

/// A CPU worker's too, on its thread.
#[test]
fn a_cpu_worker_relays() {
    let (port, _keep) = node_of(interp(), &sync_guest(), 1100, &format!("{FETCH}cpu = true\n"), |c, _| c);
    for f in [carries, pipes_carry, breaks, pipes_break, ends, slow] {
        f(port, false);
    }
}

/// The same, compiled (slow: it compiles). `--features aot-lite -- --ignored`.
#[cfg(feature = "aot-lite")]
#[test]
#[ignore]
fn relay_compiled() {
    for (wasm, more) in [(sync_guest(), ""), (guest_async(), "max_concurrent = 1000\n")] {
        let (eng, _dir) = compiled(&wasm);
        let (port, _keep) = node_of(eng, &wasm, 1100, &format!("{FETCH}{more}[modules.s]\nengine = \"compiled\"\n"), |c, _| c);
        for f in [carries, pipes_carry, breaks, pipes_break, pipes_go_on, early, ends, slow] {
            f(port, !more.is_empty());
        }
        if !more.is_empty() {
            others(port);
        }
        runs_compiled(port);
    }
}

/// 1 GB to a server and 1 GB back: the process (the node, its cells, the
/// server and the client, all in one here) grows by a few windows. It's a
/// process of its own, this test alone, as other tests' memory would count.
/// (Slow: `--ignored`.)
#[test]
#[ignore]
fn a_gigabyte_each_way() {
    if std::env::var_os("COMBD_TEST_ALONE").is_none() {
        let me = std::process::Command::new(std::env::current_exe().unwrap()).args(["--ignored", "--exact", "--nocapture", "tests::relay::a_gigabyte_each_way"]).env("COMBD_TEST_ALONE", "1").output().unwrap();
        let said = String::from_utf8_lossy(&me.stdout);
        print!("{said}");
        assert!(me.status.success() && said.contains("1 passed"), "{}", String::from_utf8_lossy(&me.stderr));
        return;
    }
    each(|port, _| for how in ["relay", "pipe"] {
        let (to, _) = server();
        let n = 1usize << 30;
        let (was, t) = (rss_kb(), Instant::now());
        let mut s = ask(port, &format!("POST /{how}?port={to}&path=more&length={n} HTTP/1.1\r\nhost: a\r\ncontent-length: {n}\r\n\r\n"));
        let mut w = s.try_clone().unwrap();
        let sender = std::thread::spawn(move || (0..n >> 20).for_each(|_| w.write_all(&[7; 1 << 20]).unwrap()));
        head(&mut s);
        let (mut d, mut buf, mut got, mut most) = (stream::Chunked::default(), vec![0; 1 << 20], 0, rss_kb());
        let mut i = 0;
        while !d.done() {
            let k = s.read(&mut buf).unwrap();
            assert!(k > 0, "cut off after {got}");
            let mut out = vec![];
            d.feed(&buf[..k], &mut out, usize::MAX).unwrap();
            got += out.len();
            i += 1;
            if i % 500 == 0 {
                most = most.max(rss_kb());
            }
        }
        sender.join().unwrap();
        println!("{how}: 1 GB each way in {:?}: {} MB before, {} MB at most", t.elapsed(), was >> 10, most >> 10);
        assert_eq!(got, n + if how == "pipe" { 2 } else { 0 });
        // (It may shrink, too.)
        let grew = most.saturating_sub(was);
        assert!(grew < 64 << 10, "it grew by {grew} KB");
    });
}

/// A connection waits for the process's next request, and for no other's;
/// then the node closes it, with nobody asking.
#[test]
fn a_connection_is_kept_for_a_while() {
    let (port, _keep) = node_of(interp(), &sync_guest(), 16, &format!("{FETCH}[http.other]\nmodule = \"s\"\nroutes = [\"/leave\"]\nstream_mb = 1\n{FETCH}"), |c, _| c);
    let (to, n) = fetch::tests::keeps(|_, _, _, s| s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi").is_ok());
    let to = to.trim_end_matches('/').rsplit(':').next().unwrap();
    for _ in 0..5 {
        let mut s = ask(port, &format!("GET /take?port={to}&path=x HTTP/1.1\r\nhost: a\r\n\r\n"));
        assert_eq!(answer(&mut s), (200, "2 Ok(None)".into()));
    }
    assert_eq!(n[0].load(Relaxed), 1);
    let t = Instant::now();
    let mut s = ask(port, &format!("GET /leave?port={to}&path=x HTTP/1.1\r\nhost: a\r\n\r\n"));
    assert_eq!(answer(&mut s), (200, "200".into()));
    assert!(n[0].load(Relaxed) > 1, "another process's");
    assert!(eventually(6000, || n[1].load(Relaxed) == 0));
    assert!(t.elapsed() > Duration::from_secs(2));
}
