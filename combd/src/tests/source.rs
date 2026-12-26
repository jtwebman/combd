//! A source's parts: its feed, what it makes of what a broker says, and its
//! readers against a server that lies.

use super::*;
use crate::redis::{Target, Times};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;

const LONG: Duration = Duration::from_secs(600);

fn cfg(take: Take, at_once: usize) -> Arc<Cfg> {
    Arc::new(Cfg { name: "s".into(), pool: Some("p".into()), consumer: "work".into(), id: None, take, at_once, timeout: Duration::from_millis(100) })
}

fn channels() -> Take {
    Take::Channels { exact: vec!["a".into()], patterns: vec![] }
}

fn orders() -> Take {
    Take::Stream { key: "orders".into(), group: "g".into() }
}

fn feed(take: Take, at_once: usize) -> (Arc<Feed>, Arc<AtomicUsize>) {
    let told = Arc::<AtomicUsize>::default();
    let t = told.clone();
    (Arc::new(Feed::new(cfg(take, at_once), Instant::now() + LONG, Box::new(move || {
        t.fetch_add(1, Relaxed);
    }))), told)
}

// (Each lets go of the lock before the next takes it.)
fn bytes(f: &Feed) -> usize {
    f.st().bytes
}
fn out(f: &Feed) -> usize {
    f.st().out.len()
}
fn waiting(f: &Feed) -> usize {
    f.st().waiting.len()
}
fn missed(f: &Feed) -> bool {
    f.st().missed
}
fn fails(f: &Feed) -> u32 {
    f.st().fails
}
fn paused(f: &Feed) -> Instant {
    f.st().paused
}
fn acks(f: &Feed) -> Vec<String> {
    f.st().acks.clone()
}
fn up(f: &Feed) -> bool {
    f.st().up.is_some()
}
fn over(f: &Feed) -> bool {
    f.st().over
}
fn stopped(f: &Feed) -> bool {
    f.st().stop
}

/// The next call's token, and the request in it.
fn next(f: &Feed, now: Instant) -> Option<(u64, Json)> {
    let (token, call) = f.next(now)?;
    let v: Json = serde_json::from_slice(&call).unwrap();
    assert_eq!((v["to"].as_str(), v["method"].as_str()), (Some("work"), Some("SOURCE")));
    Some((token, serde_json::from_str(v["body"].as_str().unwrap()).unwrap()))
}

#[test]
fn as_many_calls_as_may_be_and_in_order() {
    let (f, told) = feed(channels(), 2);
    let now = Instant::now();
    (0..3).for_each(|i| f.push(json!({ "message": i })));
    assert_eq!(told.load(Relaxed), 1, "the loop is woken once");
    let (a, b) = (next(&f, now).unwrap(), next(&f, now).unwrap());
    assert_eq!((&a.1, &b.1["message"]), (&json!({ "source": "s", "message": 0 }), &json!(1)));
    assert_eq!(next(&f, now), None, "two at work");
    f.answered(a.0, true, now);
    assert_eq!(told.load(Relaxed), 2, "woken for what waits");
    // A second word on the same call makes no room.
    f.answered(a.0, true, now);
    let c = next(&f, now).unwrap();
    assert_eq!((&c.1["message"], next(&f, now)), (&json!(2), None));
    f.answered(b.0, true, now);
    f.answered(c.0, true, now);
    assert_eq!((bytes(&f), out(&f), next(&f, now)), (0, 0, None));
}

/// Whatever is lost, the consumer hears of it, after it was lost, and until
/// it says so.
#[test]
fn a_gap_is_told() {
    let (f, _) = feed(channels(), 1);
    let mut now = Instant::now();
    f.missed();
    f.push(json!({ "message": 1 }));
    let m = next(&f, now).unwrap();
    assert_eq!(m.1, json!({ "source": "s", "missed": true }));
    // Nobody took it: again, once the consumer has had a moment.
    f.answered(m.0, false, now);
    assert_eq!(next(&f, now), None, "paused");
    now += Duration::from_secs(2);
    let m = next(&f, now).unwrap();
    assert_eq!(m.1["missed"], true);
    f.answered(m.0, true, now);
    // A message that failed isn't sent again: that it's missed is.
    let m = next(&f, now).unwrap();
    assert_eq!(m.1["message"], 1);
    f.answered(m.0, false, now);
    now += Duration::from_secs(2);
    let m = next(&f, now).unwrap();
    assert_eq!(m.1["missed"], true);
    // One lost while they're being told so: told again.
    f.missed();
    f.answered(m.0, true, now);
    // Too many, or too much, or one too big.
    now += Duration::from_secs(2);
    let m = next(&f, now).unwrap();
    f.answered(m.0, true, now);
    assert_eq!((&m.1["missed"], missed(&f)), (&json!(true), false));
    (0..MAX_WAITING).for_each(|i| f.push(json!({ "message": i })));
    assert!(!missed(&f));
    f.push(json!({ "message": "one more" }));
    assert!(missed(&f) && waiting(&f) == MAX_WAITING);
    let (f, _) = feed(channels(), 1);
    f.push(json!({ "message": "x".repeat(MAX_BODY) }));
    assert!(missed(&f) && waiting(&f) == 0, "too big");
    let (f, _) = feed(channels(), 1);
    (0..20).for_each(|_| f.push(json!({ "message": "x".repeat(MAX_BODY - 100) })));
    assert!(missed(&f) && bytes(&f) <= MAX_BYTES && waiting(&f) >= 7);
    // However fast they're lost, what waits still gets its turn.
    let now = Instant::now();
    let m = next(&f, now).unwrap();
    f.missed();
    f.answered(m.0, true, now);
    assert_eq!((&m.1["missed"], &next(&f, now).unwrap().1["missed"]), (&json!(true), &Json::Null));
}

/// A consumer that fails is left alone, longer each time, and a stream isn't
/// read meanwhile: or a long one would all be handed out, and fail.
#[test]
fn a_consumer_that_fails_gets_a_pause() {
    let (f, _) = feed(orders(), 2);
    let go = AtomicBool::new(false);
    let entry = |i: usize| f.push_entry(Entry { id: format!("{i}-0"), fields: Some(json!({ "k": i })) }, 1);
    let mut now = Instant::now();
    assert_eq!(f.turn(&go).room, 2);
    (0..2).for_each(entry);
    assert!(f.has("1-0") && !f.has("2-0"));
    let (a, b) = (next(&f, now).unwrap(), next(&f, now).unwrap());
    assert_eq!(a.1, json!({ "source": "s", "id": "0-0", "attempts": 1, "fields": { "k": 0 } }));
    assert_eq!(f.turn(&go).room, 0, "both at work");
    f.st().until = now + LONG * 2;
    f.answered(a.0, false, now + LONG);
    f.answered(b.0, false, now + LONG);
    assert_eq!(fails(&f), 1, "two that fail together");
    let t = f.turn(&go);
    assert_eq!((t.room, t.acks.len(), missed(&f)), (0, 0, false), "a stream misses nothing");
    for want in [200, 400, 800, 1600, 3200, 6400, 10_000, 10_000] {
        f.st().waiting.clear();
        entry(3);
        now = paused(&f);
        let t = next(&f, now).unwrap().0;
        f.answered(t, false, now);
        assert_eq!(paused(&f) - now, Duration::from_millis(want));
    }
    entry(4);
    now = paused(&f);
    assert_eq!(next(&f, now - Duration::from_millis(1)), None);
    let t = next(&f, now).unwrap().0;
    f.answered(t, true, now);
    assert_eq!((fails(&f), acks(&f)), (0, vec!["4-0".to_string()]));
}

/// What bounds two readers: no call and no read past the time the object
/// last gave, whatever else goes on.
#[test]
fn past_its_time_it_does_nothing() {
    let (f, _) = feed(channels(), 5);
    let go = AtomicBool::new(false);
    f.push(json!({ "message": 1 }));
    let until = f.st().until;
    assert!(f.goes_on(&go) && next(&f, until).is_none());
    f.st().until = Instant::now();
    assert!(!f.goes_on(&go) && next(&f, Instant::now()).is_none());
    // Told again in time, it goes on.
    f.st().until = Instant::now() + LONG;
    assert!(f.goes_on(&go) && next(&f, Instant::now()).is_some());
    // Told to go by its pool, it's over for good, and what waited is dropped.
    f.push(json!({ "message": 2 }));
    go.store(true, Relaxed);
    assert!(!f.goes_on(&go) && !f.goes_on(&AtomicBool::new(false)));
    assert_eq!((next(&f, Instant::now()), waiting(&f), out(&f)), (None, 0, 1));
}

#[test]
fn a_source_connects_when_it_may_and_backs_off() {
    let mut s = Source::new(cfg(channels(), 1));
    let tell = || -> Box<dyn Fn() + Send + Sync> { Box::new(|| {}) };
    let t0 = Instant::now();
    assert!(s.start("s", t0, tell).is_none(), "nobody said it's here");
    s.held(t0 + LONG);
    let mut now = t0;
    for want in [1, 2, 4, 8, 16, 30, 30] {
        let hold = s.start("s", now, tell).unwrap();
        assert!(s.start("s", now, tell).is_none(), "one reader at a time");
        hold(Err("no".into()), &AtomicBool::new(true));
        assert!(s.start("s", now, tell).is_none());
        assert_eq!(s.at - now, Duration::from_secs(want));
        now = s.at;
    }
    // One that's never run, or panics, ends too.
    drop(s.start("s", now, tell).unwrap());
    assert!(s.start("s", now, tell).is_none() && over(&s.feed().unwrap()));
    now = s.at;
    // For as long as it can't read, it counts as down.
    assert!(s.down.is_some());
    // One that tries again by itself says why, and is well once it's been
    // connected for a while.
    let _hold = s.start("s", now, tell).unwrap();
    let f = s.feed().unwrap();
    f.trouble("403".into());
    (s.fails, s.down) = (0, None);
    assert!(s.start("s", now, tell).is_none() && s.down.is_some());
    assert_eq!((s.said.as_str(), s.fails), ("403", 1));
    f.up();
    let up = Instant::now();
    assert!(s.start("s", up, tell).is_none() && s.down.is_some());
    assert!(s.start("s", up + WELL, tell).is_none() && s.down.is_none() && s.fails == 0);
    // Told to stop, its feed is, and there's no other.
    f.trouble("403".into());
    assert!(s.start("s", now, tell).is_none() && s.down.is_some());
    s.stop();
    assert!(stopped(&f) && now >= s.until && s.down.is_none());
}

fn b(s: &str) -> Val {
    Val::Bytes(s.as_bytes().to_vec())
}

#[test]
fn entries_of_every_shape() {
    let l = Val::List;
    let e = |id: &str, fields: Vec<Val>| l(vec![b(id), l(fields)]);
    let got = entries(l(vec![
        e("1-0", vec![b("k"), b("v"), b("n"), Val::Bytes(vec![0xff])]),
        e("2-0", vec![]),
        // Too big: some of it, all its fields, or its very id.
        e("3-0", vec![b("k"), Val::Big]),
        l(vec![b("4-0"), Val::Big]),
        l(vec![Val::Big]),
        // Gone from its stream.
        l(vec![b("5-0"), Val::Nil]),
        Val::Nil,
        // Nothing Redis says.
        l(vec![]),
        Val::Int(3),
        e("6-0", vec![b("odd")]),
        l(vec![b("7-0")]),
        Val::Big,
    ]));
    let want = [("1-0", Some(json!({ "k": "v", "n": { "b64": "/w==" } }))), ("2-0", Some(json!({}))), ("3-0", None), ("4-0", None), ("6-0", Some(json!({}))), ("7-0", None)];
    assert_eq!(got, want.map(|(id, fields)| Entry { id: id.into(), fields }));
    assert_eq!(entries(Val::Nil), []);
    assert_eq!(left_of(l(vec![l(vec![b("1-0"), b("combd"), Val::Int(9), Val::Int(2)]), l(vec![b("x")]), Val::Nil, l(vec![Val::Nil, Val::Nil, Val::Nil, Val::Int(1)])])), [("1-0".to_string(), 2)]);
    // One that's too big goes without its fields, and can be acknowledged.
    let (f, _) = feed(orders(), 9);
    f.push_entry(Entry { id: "1-0".into(), fields: Some(json!({ "k": "x".repeat(MAX_BODY) })) }, 3);
    f.push_entry(Entry { id: "2-0".into(), fields: None }, 1);
    let now = Instant::now();
    let (t, v) = next(&f, now).unwrap();
    assert_eq!(v, json!({ "source": "s", "id": "1-0", "attempts": 3, "too_big": true }));
    assert_eq!(next(&f, now).unwrap().1["id"], "2-0");
    f.answered(t, true, now);
    assert_eq!(acks(&f), ["1-0"]);
}

/// A Redis that says these things, one each time it hears something (and
/// the first to the hello), then does `end` with the connection.
fn redis(says: Vec<Vec<u8>>, end: impl FnOnce(TcpStream) + Send + 'static) -> Conn {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = Target::parse(&format!("redis://{}", l.local_addr().unwrap())).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        for say in says {
            if !matches!(s.read(&mut [0u8; 65536]), Ok(n) if n > 0) {
                return;
            }
            let _ = s.write_all(&say);
        }
        end(s)
    });
    let times = Times { connect: Duration::from_secs(10), request: Duration::from_millis(700) };
    Conn::open(&to, None, times).unwrap_or_else(|e| panic!("{}", e.why))
}

fn ok() -> Vec<u8> {
    b"+OK\r\n".to_vec()
}

#[test]
fn a_reader_ends_when_its_broker_lies_or_goes() {
    let on = b"*3\r\n$9\r\nsubscribe\r\n$1\r\na\r\n:1\r\n".to_vec();
    let msg = |m: &[u8]| [b"*3\r\n$7\r\nmessage\r\n$1\r\na\r\n$", m.len().to_string().as_bytes(), b"\r\n", m, b"\r\n"].concat();
    let go = AtomicBool::new(false);
    let hear = |say: Vec<u8>, end: fn(TcpStream)| {
        let (f, _) = feed(channels(), 9);
        let r = subscribe(&f, &mut redis(vec![ok(), say], end), &["a".into()], &[], &go);
        (r, f)
    };
    let (r, f) = hear([on.clone(), msg(b"hi")].concat(), drop);
    assert_eq!(r, Err("Redis closed the connection".into()));
    assert!(up(&f) && missed(&f) && waiting(&f) == 1);
    // Refused, before and after; and what isn't Redis's protocol.
    let (r, f) = hear(b"-NOPERM no\r\n".to_vec(), drop);
    assert!(r == Err("NOPERM no".into()) && !up(&f) && !missed(&f));
    assert!(hear(b"HTTP/1.1 400\r\n".to_vec(), drop).0.unwrap_err().contains("protocol"));
    // Half a message, and then nothing: it isn't waited on for good.
    let (r, _) = hear([on.clone(), b"*3\r\n$7\r\nmess".to_vec()].concat(), |s| {
        std::thread::sleep(Duration::from_secs(5));
        drop(s)
    });
    assert_eq!(r, Err("Redis took too long".into()));
    // One far too big to keep is read past: it's missed, and the next comes.
    let (_, f) = hear([on, msg(&vec![b'x'; 20 << 20]), msg(b"after")].concat(), drop);
    assert!(missed(&f) && waiting(&f) == 1);
    let _ = next(&f, Instant::now());
    assert_eq!(next(&f, Instant::now()).unwrap().1["message"], "after");
    // A stream's: refused as the group is made, and as it's read.
    let read = |says: Vec<&[u8]>| {
        let (f, _) = feed(orders(), 9);
        let says = [ok()].into_iter().chain(says.into_iter().map(<[u8]>::to_vec)).collect();
        (stream(&f, &mut redis(says, drop), "orders", "g", &go), f)
    };
    assert_eq!(read(vec![b"-WRONGTYPE no\r\n"]).0, Err("WRONGTYPE no".into()));
    let (r, f) = read(vec![b"-BUSYGROUP there\r\n", b"*0\r\n", b"*1\r\n*2\r\n$6\r\norders\r\n*1\r\n*2\r\n$3\r\n1-0\r\n*2\r\n$1\r\nk\r\n$1\r\nv\r\n", b"-NOGROUP gone\r\n"]);
    assert_eq!((r, next(&f, Instant::now()).unwrap().1["fields"].clone()), (Err("NOGROUP gone".into()), json!({ "k": "v" })));
}

#[test]
fn what_it_says_is_short_and_said_once() {
    let mut s = Source::new(cfg(channels(), 1));
    s.say("s", &format!("a\nb\x1b[31m{}", "x".repeat(9999)));
    assert!(s.said.starts_with("ab[31mx") && s.said.len() == 300);
}
