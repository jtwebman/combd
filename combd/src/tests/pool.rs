//! A pool's members beside slow statements: how many there are, and who is
//! served when. Against a Redis of the test's own, which answers a slow one
//! when it's told to, and (with `COMBD_PG_TEST`) a real Postgres.

use super::*;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

/// Longer than anything here takes, on any machine.
const LONG: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Server {
    /// Connections it took, ones it had no room for, and slow statements it
    /// has begun.
    open: AtomicUsize,
    refused: AtomicUsize,
    slow: AtomicUsize,
    /// The slow ones may go on.
    go: AtomicBool,
}

/// One pool of at most `max`, to a server with room for `room`.
fn pool(max: usize, room: usize) -> (Pools, Arc<Server>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("redis://{}", l.local_addr().unwrap());
    let sv = Arc::new(Server::default());
    let all = sv.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let (mut s, sv) = (s.unwrap(), all.clone());
            std::thread::spawn(move || {
                let mut b = [0; 4096];
                let mut hear = |s: &mut std::net::TcpStream| s.read(&mut b).ok().filter(|n| *n > 0).map(|n| String::from_utf8_lossy(&b[..n]).into_owned());
                hear(&mut s);
                if sv.open.load(SeqCst) >= room {
                    sv.refused.fetch_add(1, SeqCst);
                    let _ = s.write_all(b"-ERR max number of clients reached\r\n");
                    return;
                }
                sv.open.fetch_add(1, SeqCst);
                let _ = s.write_all(b"+OK\r\n");
                while let Some(said) = hear(&mut s) {
                    if said.contains("slow") {
                        sv.slow.fetch_add(1, SeqCst);
                        until(|| sv.go.load(SeqCst));
                    }
                    let _ = s.write_all(b"+OK\r\n");
                }
            });
        }
    });
    let ms = LONG.as_millis() as u64;
    let cfg = PoolCfg { max, wait_ms: ms, statement_timeout_ms: ms, ..PoolCfg::new("main", &url) };
    (Pools::start(&PgCfg { pools: vec![cfg] }, None, Arc::default()), sv)
}

fn until(f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < LONG, "it never came");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn ask(p: &Pools, key: &str) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    p.query("main", json!({ "cmds": [["GET", key]] }).to_string().into_bytes(), Box::new(move |b| drop(tx.send(b))));
    rx
}

fn done(r: &Receiver<Vec<u8>>) {
    assert_eq!(String::from_utf8(r.recv_timeout(LONG).expect("no answer")).unwrap(), r#"{"results":["OK"]}"#);
}

fn waits(r: &Receiver<Vec<u8>>) -> bool {
    matches!(r.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))
}

#[test]
fn a_quick_one_is_served_beside_slow_ones() {
    let (p, sv) = pool(4, 99);
    let mut slow = vec![];
    for n in 1..=3 {
        slow.push(ask(&p, "slow"));
        until(|| sv.slow.load(SeqCst) == n);
        // One connection more, however many quick ones there are.
        (0..20).for_each(|_| done(&ask(&p, "quick")));
        assert!(slow.iter().all(waits));
        assert_eq!(sv.open.load(SeqCst), n + 1);
    }
    sv.go.store(true, SeqCst);
    slow.iter().for_each(done);
}

#[test]
fn at_max_a_quick_one_waits_its_turn() {
    let (p, sv) = pool(2, 99);
    let slow: Vec<_> = (0..4).map(|_| ask(&p, "slow")).collect();
    until(|| sv.slow.load(SeqCst) == 2);
    let quick = ask(&p, "quick");
    // (Many times what it waits where there's room.)
    std::thread::sleep(LATE * 20);
    assert!(waits(&quick) && slow.iter().all(waits));
    assert_eq!((sv.open.load(SeqCst), sv.slow.load(SeqCst)), (2, 2));
    // A session is ahead of the line, whatever the line has asked for.
    let (tx, lease) = channel();
    p.lease("main", Box::new(move |l| drop(tx.send(l))));
    std::thread::sleep(LATE * 5);
    sv.go.store(true, SeqCst);
    lease.recv_timeout(LONG).unwrap().unwrap_or_else(|e| panic!("{e}")).release();
    slow.iter().chain([&quick]).for_each(done);
    assert_eq!(sv.open.load(SeqCst), 2);
}

/// Slow ones that come one by one each get a connection, up to `max`.
#[test]
fn slow_ones_run_side_by_side() {
    let (p, sv) = pool(5, 99);
    let slow: Vec<_> = (1..=5)
        .map(|n| {
            let r = ask(&p, "slow");
            until(|| sv.slow.load(SeqCst) == n);
            r
        })
        .collect();
    assert_eq!(sv.open.load(SeqCst), 5);
    sv.go.store(true, SeqCst);
    slow.iter().for_each(done);
}

#[test]
fn quick_ones_stay_on_few_connections() {
    let (p, sv) = pool(50, 99);
    (0..500).for_each(|_| done(&ask(&p, "quick")));
    // (One, but for a machine that stops a thread at the wrong moment.)
    assert!(sv.open.load(SeqCst) <= 2, "{} for one at a time", sv.open.load(SeqCst));
    std::thread::scope(|s| {
        (0..4).for_each(|_| drop(s.spawn(|| (0..500).for_each(|_| done(&ask(&p, "quick"))))));
    });
    assert!(sv.open.load(SeqCst) <= 6, "{} for four at a time", sv.open.load(SeqCst));
}

/// The database has no room for the one more: the quick one waits for the
/// slow one, and the database isn't asked again and again.
#[test]
fn a_full_database_is_let_be() {
    let (p, sv) = pool(4, 1);
    let slow = ask(&p, "slow");
    until(|| sv.slow.load(SeqCst) == 1);
    let t = Instant::now();
    let quick = ask(&p, "quick");
    until(|| sv.refused.load(SeqCst) > 0);
    std::thread::sleep(LATE * 20);
    assert!(waits(&quick));
    // Once a second, for one statement.
    assert!(sv.refused.load(SeqCst) as u64 <= 1 + t.elapsed().as_secs());
    sv.go.store(true, SeqCst);
    done(&slow);
    done(&quick);
    assert_eq!(sv.open.load(SeqCst), 1);
}

/// A real one: a statement that waits for a lock the test has.
#[test]
fn a_quick_one_beside_a_slow_one_on_postgres() {
    let Ok(url) = std::env::var("COMBD_PG_TEST") else {
        return eprintln!("skipping: set COMBD_PG_TEST to a Postgres URL");
    };
    let mut c = postgres::Client::connect(&url, NoTls).unwrap();
    let lock = std::process::id() as i64 | 1 << 40;
    c.execute("SELECT pg_advisory_lock($1)", &[&lock]).unwrap();
    let ms = LONG.as_millis() as u64;
    let cfg = PoolCfg { statement_timeout_ms: ms, wait_ms: ms, ..PoolCfg::new("main", &url) };
    let p = Pools::start(&PgCfg { pools: vec![cfg] }, None, Arc::default());
    let ask = |sql: String| {
        let (tx, rx) = channel();
        p.query("main", json!({ "q": sql }).to_string().into_bytes(), Box::new(move |b| drop(tx.send(String::from_utf8(b).unwrap()))));
        rx
    };
    let slow = ask(format!("SELECT 1 FROM pg_advisory_xact_lock({lock})"));
    let c = Mutex::new(c);
    until(|| c.lock().unwrap().query_one("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND (classid::int8 << 32 | objid::int8) = $1", &[&lock]).unwrap().get::<_, i64>(0) == 1);
    let quick = ask("SELECT 2".into()).recv_timeout(LONG).unwrap();
    assert!(quick.contains("[[2]]"), "{quick}");
    assert!(slow.try_recv().is_err(), "it still waits");
    c.lock().unwrap().execute("SELECT pg_advisory_unlock($1)", &[&lock]).unwrap();
    let slow = slow.recv_timeout(LONG).unwrap();
    assert!(slow.contains("[[1]]"), "{slow}");
}
