//! A pool's Redis connection: against a server that lies, and (with
//! `COMBD_REDIS_TEST`) a real one.

use super::*;
use std::net::TcpListener;

fn val(s: &[u8]) -> std::io::Result<Val> {
    read_val(&mut BufReader::with_capacity(1, s), &mut MAX_ANSWER.clone(), 0)
}

fn words(s: &str) -> Vec<Vec<u8>> {
    s.split(' ').map(|w| w.as_bytes().to_vec()).collect()
}

const TIMES: Times = Times { connect: Duration::from_secs(10), request: Duration::from_secs(10) };

/// A server that takes connections in turn: for each, one thing to say per
/// time it hears something, then it hangs up. (The first is to the hello.)
fn liar(conns: Vec<Vec<Vec<u8>>>) -> Target {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for says in conns {
            let Ok((mut s, _)) = l.accept() else { return };
            for say in says {
                if !matches!(s.read(&mut [0u8; 65536]), Ok(n) if n > 0) {
                    break;
                }
                let _ = s.write_all(&say);
            }
        }
    });
    Target::parse(&format!("redis://127.0.0.1:{port}")).unwrap()
}

fn open(to: &Target) -> Conn {
    Conn::open(to, None, TIMES).unwrap_or_else(|e| panic!("{}", e.why))
}

fn ask(c: &mut Conn, req: Json, leased: bool) -> Json {
    serde_json::from_slice(&c.exec(req.to_string().as_bytes(), leased)).unwrap()
}

fn cmds(all: &[&[&str]]) -> Json {
    json!({ "cmds": all })
}

#[test]
fn answers_are_whole_or_errors() {
    for (s, want) in [
        ("+OK\r\n", Val::Bytes(b"OK".to_vec())),
        (":-7\r\n", Val::Int(-7)),
        ("$-1\r\n", Val::Nil),
        ("*-1\r\n", Val::Nil),
        ("$0\r\n\r\n", Val::Bytes(vec![])),
        ("$4\r\n\r\n:1\r\n", Val::Bytes(b"\r\n:1".to_vec())),
        ("-WRONGTYPE no\r\n", Val::Error("WRONGTYPE no".into())),
        ("*3\r\n:1\r\n*1\r\n$1\r\na\r\n$-1\r\n", Val::List(vec![Val::Int(1), Val::List(vec![Val::Bytes(b"a".to_vec())]), Val::Nil])),
    ] {
        assert_eq!(val(s.as_bytes()).unwrap(), want, "{s:?}");
        for end in 0..s.len() {
            assert!(val(&s.as_bytes()[..end]).is_err(), "{:?} passed for whole", &s[..end]);
        }
    }
    for bad in ["OK\r\n", ":x\r\n", ":\r\n", "$-2\r\n", "$1\r\nab\r\n", "$99999999999999\r\n", "*99999999999\r\n:1\r\n", "+no cr\n", "HTTP/1.1 400\r\n"] {
        assert!(val(bad.as_bytes()).is_err(), "{bad:?} was taken");
    }
    assert!(val(&b"*1\r\n".repeat(MAX_DEPTH + 2)).is_err(), "lists without end");
    assert!(val(&[b"+".to_vec(), vec![b'x'; 1 << 20]].concat()).is_err(), "a line without end");
    // Millions of nothings aren't free.
    let many = 2 << 20;
    assert!(val(&[format!("*{many}\r\n").into_bytes(), b":1\r\n".repeat(many)].concat()).is_err());
}

#[test]
fn only_known_commands_and_only_where_theyre_safe() {
    for c in ["GET k", "get k", "SET k v EX 5", "EVAL x 0", "SCRIPT LOAD x", "script exists x", "XREAD COUNT 1 STREAMS s 0", "XREAD STREAMS block 0", "JSON.SET k $ 1", "PUBLISH c m", "KEYS *"] {
        assert!(check(&words(c), false, true).is_ok(), "{c}");
    }
    for c in ["SELECT 1", "select 1", "WATCH k", "MULTI", "EXEC", "DISCARD", "BLPOP k 0", "XREAD BLOCK 0 STREAMS s $", "XREADGROUP GROUP g c block 5 STREAMS s >", "WAIT 1 1"] {
        assert!(check(&words(c), false, false).unwrap_err().contains("of its own"), "{c}");
        assert!(check(&words(c), true, false).is_ok(), "{c}");
        assert!(check(&words(c), true, true).is_err(), "{c}, atomic");
    }
    for c in ["AUTH x", "HELLO 3", "RESET", "QUIT", "CLIENT REPLY OFF", "SUBSCRIBE c", "PSUBSCRIBE c", "SSUBSCRIBE c", "MONITOR", "SYNC", "PSYNC ? -1", "CONFIG GET *", "ACL LIST", "MIGRATE h 1 k 0 1", "REPLICAOF h 1", "SLAVEOF h 1", "MODULE LOAD x", "DEBUG SLEEP 9", "SHUTDOWN", "FLUSHALL", "FLUSHDB", "SWAPDB 0 1", "SCRIPT KILL", "SCRIPT", "FUNCTION FLUSH", "CLUSTER MEET h 1", "SAVE", "FAILOVER", "NEWTHING x", ".x", "x.", ""] {
        for leased in [false, true] {
            assert!(check(&words(c), leased, false).is_err(), "{c} was let through");
        }
    }
    // A name can't be more than a name.
    assert!(check(&[b"GET k\r\nMONITOR".to_vec()], true, false).is_err() && check(&[], true, false).is_err() && check(&[b" GET ".to_vec()], true, false).is_err());
    for bad in [json!({}), json!([]), json!({ "cmds": [] }), json!({ "cmds": ["GET"] }), json!({ "cmds": [["GET", null]] }), json!({ "cmds": [["GET", { "b64": "%" }]] }), json!({ "cmds": vec![["PING"]; MAX_CMDS + 1] })] {
        assert!(Ask::parse(bad.to_string().as_bytes(), true).is_err(), "{}", &bad.to_string()[..40.min(bad.to_string().len())]);
    }
}

#[test]
fn urls() {
    let t = |s: &str| Target::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    let u = t("rediss://ann:p%40%3a%2Fw@redis.example.com:6380/3");
    assert_eq!((u.tls, u.host.as_str(), u.port, u.user.as_deref(), u.password.as_deref(), u.db), (true, "redis.example.com", 6380, Some("ann"), Some("p@:/w"), 3));
    let u = t("redis://:pw@[::1]");
    assert_eq!((u.tls, u.host.as_str(), u.port, u.user, u.password.as_deref(), u.db), (false, "::1", 6379, None, Some("pw"), 0));
    for bad in ["http://h", "redis://", "redis://:sekret@", "redis://:sekret@h:x", "redis://:sekret@h/x", "redis://:sekret%zz@h", "redis://:sekret%f"] {
        let e = Target::parse(bad).err().unwrap_or_else(|| panic!("{bad} was taken"));
        assert!(!e.contains("sekret"), "{e}");
    }
}

/// A connection that's out of step is never used again: the next request's
/// answer would be this one's.
#[test]
fn a_connection_out_of_step_is_dropped() {
    let ok = b"+OK\r\n".to_vec();
    for (say, why) in [(b"$5\r\nhal".to_vec(), "cut short"), (b"wat\r\n".to_vec(), "protocol"), (vec![], "closed")] {
        let mut c = open(&liar(vec![vec![ok.clone(), say]]));
        let r = ask(&mut c, cmds(&[&["GET", "k"]]), true);
        assert!(r["error"].as_str().unwrap().contains(why) && r["sent"] == true && c.broken, "{r}");
        let r = ask(&mut c, cmds(&[&["GET", "k"]]), true);
        assert_eq!((r["error"].as_str(), r["sent"].as_bool()), (Some("the Redis connection was lost"), Some(false)));
        assert!(!c.reset());
    }
    // Something it wasn't asked for, too: with what came along, and later.
    let mut c = open(&liar(vec![vec![ok.clone(), b":1\r\n:2\r\n".to_vec()], vec![ok.clone(), b":3\r\n".to_vec()]]));
    assert_eq!(ask(&mut c, cmds(&[&["INCR", "k"]]), false)["results"], json!([1]));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ask(&mut c, cmds(&[&["INCR", "k"]]), false)["results"], json!([3]), "on a new connection, not the 2");
}

/// Redis closed it while it was idle: a pooled request gets a new one, as
/// nothing was sent. One that was sent is never sent again.
#[test]
fn a_new_connection_only_before_anything_is_sent() {
    let ok = b"+OK\r\n".to_vec();
    let to = liar(vec![vec![ok.clone()], vec![ok.clone(), b":1\r\n".to_vec()], vec![ok.clone(), vec![]], vec![ok, b":9\r\n".to_vec()]]);
    let mut c = open(&to);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ask(&mut c, cmds(&[&["INCR", "k"]]), false)["results"], json!([1]), "on the second connection");
    std::thread::sleep(Duration::from_millis(100));
    let r = ask(&mut c, cmds(&[&["INCR", "k"]]), false);
    assert_eq!((r["error"].as_str(), r["sent"].as_bool()), (Some("Redis closed the connection"), Some(true)), "on the third, and not again on a fourth");
}

#[test]
fn a_slow_redis_is_given_up_on() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = Target::parse(&format!("redis://127.0.0.1:{}", l.local_addr().unwrap().port())).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.read(&mut [0u8; 999]);
        let _ = s.write_all(b"+OK\r\n");
        // Never a whole answer, but always a little more of one.
        let _ = s.write_all(b"");
        let _ = s.read(&mut [0u8; 999]);
        let _ = s.write_all(b"$1000000\r\n");
        while s.write_all(b"x").is_ok() {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let mut c = Conn::open(&to, None, Times { request: Duration::from_millis(300), ..TIMES }).unwrap_or_else(|e| panic!("{}", e.why));
    let r = ask(&mut c, cmds(&[&["GET", "k"]]), false);
    assert_eq!((r["error"].as_str(), r["sent"].as_bool(), c.broken), (Some("Redis took too long"), Some(true), true));
}

#[test]
fn a_full_redis_and_a_closed_network() {
    let e = Conn::open(&liar(vec![vec![b"-ERR max number of clients reached\r\n".to_vec()]]), None, TIMES).err().unwrap();
    assert!(e.full, "{}", e.why);
    let e = Conn::open(&liar(vec![]), Some(Egress::default()), TIMES).err().unwrap();
    assert!(!e.full && e.why.contains("isn't allowed"), "{}", e.why);
}

fn real() -> Option<Target> {
    let url = std::env::var("COMBD_REDIS_TEST").ok();
    if url.is_none() {
        eprintln!("skipping: set COMBD_REDIS_TEST to a Redis URL");
    }
    Some(Target::parse(&url?).unwrap())
}

#[test]
fn a_real_redis() {
    let Some(to) = real() else { return };
    let (mut a, mut b) = (open(&to), open(&to));
    let k = format!("combd-test-{}", std::process::id());
    let k = k.as_str();
    let all: Vec<u8> = (0..=255).collect();
    let b64 = json!({ "b64": crate::ws::base64(&all) });
    let r = ask(&mut a, json!({ "cmds": [["DEL", k], ["SET", k, b64, "EX", 60], ["GET", k], ["LPUSH", k, 1], ["GET", "no-such"], ["STRLEN", k]] }), false);
    let r = &r["results"];
    assert_eq!((&r[1], &r[2], &r[4], &r[5]), (&json!("OK"), &b64, &Json::Null, &json!(256)), "{r}");
    assert!(r[3]["error"].as_str().unwrap().starts_with("WRONGTYPE"), "one that's refused doesn't stop the rest: {r}");
    // Atomic: all, or none if one is refused as it's queued.
    let r = ask(&mut a, json!({ "atomic": true, "cmds": [["SET", k, 1], ["INCR", k], ["LRANGE", k, 0, 1], ["INCR", k]] }), false);
    assert!(r["results"][1] == 2 && r["results"][2]["error"].is_string() && r["results"][3] == 3, "{r}");
    let r = ask(&mut a, json!({ "atomic": true, "cmds": [["SET", k, 50], ["GET"]] }), false);
    assert!(r["error"].as_str().unwrap().contains("wrong number") && r["sent"] == false, "{r}");
    assert_eq!(ask(&mut a, cmds(&[&["GET", k]]), false)["results"], json!(["3"]));
    // A watched key that changed: nothing runs, and it says so.
    ask(&mut a, cmds(&[&["WATCH", k]]), true);
    ask(&mut b, cmds(&[&["SET", k, "b"]]), false);
    assert_eq!(ask(&mut a, json!({ "atomic": true, "cmds": [["SET", k, "a"]] }), true), json!({ "results": null }));
    // What a lease leaves is gone for the next: its MULTI, WATCH, and database.
    ask(&mut a, cmds(&[&["SELECT", "9"], &["WATCH", k], &["MULTI"], &["SET", k, "never"]]), true);
    assert!(a.reset());
    assert_eq!(ask(&mut a, cmds(&[&["GET", k]]), false)["results"], json!(["b"]));
    ask(&mut a, cmds(&[&["WATCH", k]]), true);
    assert!(a.reset());
    ask(&mut b, cmds(&[&["SET", k, "c"]]), false);
    assert_eq!(ask(&mut a, json!({ "atomic": true, "cmds": [["GET", k]] }), false)["results"], json!(["c"]), "still watching");
    ask(&mut a, cmds(&[&["DEL", k]]), false);
}

/// Commands in Redis's protocol, and its answers as they came.
fn resp(c: &mut Conn, cmds: &str, atomic: bool, leased: bool) -> Result<String, Json> {
    let req = [&[1, 16 + atomic as u8, 0, 0, 0, 0][..], cmds.as_bytes()].concat();
    let a = c.exec(&req, leased);
    if a[0] == 1 { Ok(String::from_utf8(a[1..].to_vec()).unwrap()) } else { Err(serde_json::from_slice(&a).unwrap()) }
}

fn wire(all: &[&str]) -> String {
    let mut out = vec![];
    all.iter().for_each(|c| encode(&words(c), &mut out));
    String::from_utf8(out).unwrap()
}

#[test]
fn a_cell_may_speak_redis() {
    let ok = b"+OK\r\n".to_vec();
    let one = |says: &str| liar(vec![vec![ok.clone(), says.as_bytes().to_vec()]]);
    for says in ["+OK\r\n", "$2\r\nOK\r\n", "-ERR no\r\n", "*2\r\n$-1\r\n*1\r\n:1\r\n", "$0\r\n\r\n"] {
        assert_eq!(resp(&mut open(&one(says)), &wire(&["GET k"]), false, false), Ok(says.into()), "as it came");
    }
    // One that isn't whole is an error, and ends the connection.
    let mut c = open(&one("$5\r\nab"));
    assert!(resp(&mut c, &wire(&["GET k"]), false, false).unwrap_err()["sent"] == true && c.broken);
    // What isn't commands goes nowhere, and what isn't allowed doesn't either.
    let mut c = open(&one(""));
    let get = wire(&["GET k"]);
    for bad in ["", "GET k\r\n", "*1\r\n", "*-1\r\n", "*+1\r\n$4\r\nPING\r\n", "*1\r\n$4\r\nPINGxx", "*1\r\n$99999999999999999999\r\n", "*9999999999\r\n$1\r\na\r\n", "*1\r\n:1\r\n", "*0\r\n"].into_iter().map(String::from).chain((1..get.len()).map(|n| get[..n].into())) {
        let e = resp(&mut c, &bad, false, false).unwrap_err();
        assert_eq!(e["sent"], false, "{bad:?}: {e}");
    }
    for (cmds, atomic, leased) in [("FLUSHALL", false, true), ("SUBSCRIBE a", false, true), ("WATCH k", false, false), ("WATCH k", true, true), ("MULTI", false, false)] {
        assert_eq!(resp(&mut c, &wire(&["GET a", cmds]), atomic, leased).unwrap_err()["sent"], false, "{cmds}");
    }
    assert!(resp(&mut c, &wire(&["PING"]).repeat(MAX_CMDS + 1), false, false).unwrap_err()["error"].as_str().unwrap().contains("commands at once"));
    assert!(!c.broken, "nothing was sent");
    // Postgres's own bytes, here.
    assert!(combd_sdk::pg::host::is(&c.exec(&[1, 0, 0, 0, 0, 0], false)));
    let Some(to) = real() else { return };
    let mut c = open(&to);
    let k = format!("combd-test-resp-{}", std::process::id());
    let said = resp(&mut c, &wire(&[&format!("SET {k} OK EX 60"), &format!("GET {k}"), &format!("LPUSH {k} a")]), false, false).unwrap();
    assert!(said.starts_with("+OK\r\n$2\r\nOK\r\n-WRONGTYPE"), "{said}");
    let said = resp(&mut c, &wire(&[&format!("SET {k} 1"), "GET"]), true, false).unwrap();
    assert!(said.starts_with("+OK\r\n+QUEUED\r\n-ERR wrong number") && said.contains("\r\n-EXECABORT"), "{said}");
    assert_eq!(resp(&mut c, &wire(&[&format!("DEL {k}")]), true, false).unwrap(), "+OK\r\n+QUEUED\r\n*1\r\n:1\r\n");
}

/// For a source, one too big to keep is read past, and what comes after it
/// is still what it is. (And memory is spent on none of it.)
#[test]
fn a_giant_is_read_past() {
    let long = "x".repeat(100);
    let s = format!("*3\r\n$1\r\na\r\n${}\r\n{long}\r\n:7\r\n*2\r\n:1\r\n:2\r\n", long.len());
    let mut r = BufReader::with_capacity(7, s.as_bytes());
    let got = read_most(&mut r, &mut (3 * EACH + 20), 0, true).unwrap();
    assert!(matches!(&got, Val::List(l) if l[0] == Val::Bytes(b"a".to_vec()) && l[1] == Val::Big), "{got:?}");
    assert_eq!(read_most(&mut r, &mut MAX_ANSWER.clone(), 0, true).unwrap(), Val::List(vec![Val::Int(1), Val::Int(2)]));
    // However many there are, one mark stands for them.
    let s = format!("*50000\r\n{}:9\r\n", "$1\r\na\r\n".repeat(50_000));
    let mut r = BufReader::new(s.as_bytes());
    assert_eq!(read_most(&mut r, &mut (EACH + 10), 0, true).unwrap(), Val::List(vec![Val::Big]));
    assert_eq!(read_most(&mut r, &mut MAX_ANSWER.clone(), 0, true).unwrap(), Val::Int(9));
    // Cut short in the middle of it, or a list with no end: an error, not a wait.
    for s in ["$100\r\nxx", "*9000000000\r\n:1\r\n", "$9223372036854775807\r\nx"] {
        assert!(read_most(&mut s.as_bytes(), &mut 0, 0, true).is_err(), "{s:?}");
    }
}

/// A server that isn't Redis, and answers to use up the node's memory: a list
/// of nothings that never ends is read, and not kept.
#[test]
fn a_hostile_answer_takes_no_room() {
    let kept = |v: &Val| if let Val::List(l) = v { l.len() } else { 0 };
    for each in ["$-1\r\n", "*-1\r\n", "*0\r\n", "$0\r\n\r\n", ":1\r\n", "*1\r\n$-1\r\n"] {
        let (n, room) = (10_000, 1000);
        let all = format!("*{n}\r\n{}:7\r\n", each.repeat(n));
        let mut r = all.as_bytes();
        let mut left = room;
        let v = read_most(&mut r, &mut left, 0, true).unwrap();
        assert!(kept(&v) <= room / EACH + 1, "{each:?}: {} kept", kept(&v));
        assert_eq!(read_val(&mut r, &mut 100, 0).unwrap(), Val::Int(7), "still in step");
    }
    for odd in ["\r\n", "\n", "*2\r\n\r\n"] {
        assert!(read_most(&mut odd.as_bytes(), &mut 1000, 0, true).is_err(), "{odd:?}");
    }
}

/// A pool's `ca` alone vouches for its server, and the password waits for it.
#[test]
fn a_private_ca() {
    use crate::tls::test_ca::Ca;
    let (ours, other) = (Ca::new(), Ca::new());
    let server = |name: &str, ended| {
        ours.serve(name, ended, |s| {
            let mut b = [0u8; 256];
            while let Ok(n @ 1..) = s.read(&mut b) {
                let n = String::from_utf8_lossy(&b[..n]).matches('*').count();
                let _ = s.write_all("+OK\r\n".repeat(n).as_bytes());
            }
        })
    };
    let open = |scheme: &str, port: u16, ca: Option<&Ca>| {
        let to = Target::parse(&format!("{scheme}://:sekret@localhost:{port}")).unwrap();
        let to = if let Some(ca) = ca { to.trusting(&ca.pem()).unwrap() } else { to };
        Conn::open(&to, None, TIMES).map(|_| ()).map_err(|e| e.why)
    };
    let good = server("localhost", false);
    assert_eq!(open("rediss", good, Some(&ours)), Ok(()));
    assert_eq!(open("redis", good, Some(&ours)), Ok(()), "TLS, whatever the URL says");
    for (port, ca, why) in [(good, None, "UnknownIssuer"), (good, Some(&other), "certificate"), (server("db.example.com", false), Some(&ours), "not valid for name"), (server("localhost", true), Some(&ours), "expired")] {
        let e = open("rediss", port, ca).unwrap_err();
        assert!(e.contains(why) && !e.contains("sekret"), "want {why}: {e}");
    }
    assert!(Target::parse("rediss://h").unwrap().trusting("ca.pem").is_err());
}
