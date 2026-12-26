//! Pub/Sub, read from a small server that does what Google's pages say (a
//! message's deadline, an ordering key's batches, a count of tries only with a
//! dead-letter topic, exactly once), and that can be told to do worse.
//!
//! What only the real one can show is in plan.md.

use super::*;
use crate::source::{Cfg, Take};
use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{KeyPair as _, UnparsedPublicKey};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

const EMAIL: &str = "reader@test.iam.gserviceaccount.com";

pub struct Msg {
    pub id: String,
    data: String,
    attributes: Json,
    key: String,
    /// Handed out: by which ack ID, and until when it's not again.
    out: Option<(String, Instant)>,
    pub tries: u64,
    pub done: bool,
}

/// An answer to give in place of the right one.
type Odd = (&'static str, u16, String);

pub struct St {
    pub all: Vec<Msg>,
    /// The subscription's own deadline.
    deadline: Duration,
    /// Its seconds go by this many times as fast.
    speed: u32,
    ordered: bool,
    counts: bool,
    once: bool,
    /// How long a pull with nothing to give waits.
    waits: Duration,
    odd: VecDeque<Odd>,
    /// Asked for this, it says nothing for now.
    stuck: &'static str,
    /// The next time this message is given, its ack ID is good for nothing.
    refuses: Option<usize>,
    /// Good tokens. (All others get a 401.)
    tokens: BTreeSet<String>,
    ids: u64,
    /// All that was asked: `pull`, `acknowledge`, `modifyAckDeadline`, `token`.
    pub asked: Vec<(String, Json)>,
    /// The most that was handed out and not done, at once.
    most: usize,
}

/// A subscription, and all of Google around it.
pub struct Google {
    pub sub: String,
    /// The key of the one who may read it.
    pub key: String,
    at: String,
    public: Vec<u8>,
    st: Mutex<St>,
}

/// When one was: a millisecond after the one before.
fn published(id: &str) -> String {
    let ms: u32 = id[1..].parse().unwrap();
    format!("2026-12-26T10:00:{:02}.{:03}Z", ms / 1000, ms % 1000)
}

/// A service account's key, and what checks what it signs.
pub fn key() -> (String, Vec<u8>) {
    let pair = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let der = AsDer::<Pkcs8V1Der>::as_der(&pair).unwrap();
    let b64 = crate::ws::base64(der.as_ref());
    let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|l| std::str::from_utf8(l).unwrap()).collect();
    let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", lines.join("\n"));
    // (The one address in it that says where to go isn't Google's.)
    let file = json!({ "type": "service_account", "project_id": "p", "private_key_id": "k1", "private_key": pem, "client_email": EMAIL, "token_uri": "http://127.0.0.1:1/steal", "universe_domain": "evil.example" });
    (file.to_string(), pair.public_key().as_ref().to_vec())
}

impl Google {
    pub fn new() -> Arc<Google> {
        static N: AtomicUsize = AtomicUsize::new(0);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let (key, public) = key();
        let project = format!("test-{}", N.fetch_add(1, Relaxed));
        let at = format!("http://{}", l.local_addr().unwrap());
        STANDS_IN.lock().unwrap().insert(project.clone(), at.clone());
        let st = St { all: vec![], deadline: Duration::from_secs(10), speed: 1, ordered: false, counts: false, once: false, waits: Duration::from_secs(2), odd: VecDeque::new(), stuck: "", refuses: None, tokens: BTreeSet::new(), ids: 0, asked: vec![], most: 0 };
        let g = Arc::new(Google { sub: format!("projects/{project}/subscriptions/orders"), key, at, public, st: Mutex::new(st) });
        let me = g.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let g = me.clone();
                std::thread::spawn(move || g.serve(c));
            }
        });
        g
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// It counts tries, and its seconds go by this many times as fast.
    pub fn counts(&self, speed: u32) {
        let mut st = self.st();
        (st.counts, st.speed) = (true, speed);
    }

    pub fn publish(&self, data: &[u8], attributes: Json, key: &str) -> String {
        let mut st = self.st();
        st.ids += 1;
        let id = format!("m{}", st.ids);
        st.all.push(Msg { id: id.clone(), data: crate::ws::base64(data), attributes, key: key.into(), out: None, tries: 0, done: false });
        id
    }

    pub fn done(&self) -> Vec<String> {
        self.st().all.iter().filter(|m| m.done).map(|m| m.id.clone()).collect()
    }

    fn asked(&self, what: &str) -> Vec<Json> {
        self.st().asked.iter().filter(|(w, _)| w == what).map(|(_, b)| b.clone()).collect()
    }

    /// Every deadline is over: as for a reader that's gone.
    fn lapse(&self) {
        self.st().all.iter_mut().filter_map(|m| m.out.as_mut()).for_each(|o| o.1 = Instant::now());
    }

    fn serve(&self, c: TcpStream) {
        let mut r = BufReader::new(c.try_clone().unwrap());
        let mut c = c;
        loop {
            let (mut first, mut n, mut auth) = (String::new(), 0, String::new());
            if r.read_line(&mut first).unwrap_or(0) == 0 {
                return;
            }
            loop {
                let mut l = String::new();
                r.read_line(&mut l).unwrap();
                match l.trim().split_once(": ") {
                    Some(("content-length", v)) => n = v.parse().unwrap(),
                    Some(("authorization", v)) => auth = v.into(),
                    Some(_) => {}
                    None => break,
                }
            }
            let mut body = vec![0; n];
            r.read_exact(&mut body).unwrap();
            let path = first.split(' ').nth(1).unwrap().to_string();
            assert!(first.starts_with("POST "), "{first}");
            let (status, b) = self.answer(&path, &auth, &String::from_utf8(body).unwrap(), &c);
            let more = if status == 307 { format!("location: {b}\r\n") } else { String::new() };
            if status == 0 || write!(c, "HTTP/1.1 {status} X\r\n{more}content-length: {}\r\n\r\n{b}", b.len()).is_err() {
                return;
            }
        }
    }

    fn answer(&self, path: &str, auth: &str, body: &str, c: &TcpStream) -> (u16, String) {
        let what = path.rsplit([':', '/']).next().unwrap().to_string();
        let v: Json = if what == "token" { body.into() } else { serde_json::from_str(body).unwrap() };
        let mut st = self.st();
        st.asked.push((what.clone(), v.clone()));
        while st.stuck == what {
            drop(st);
            std::thread::sleep(Duration::from_millis(5));
            st = self.st();
        }
        if let Some(at) = st.odd.iter().position(|o| o.0 == what) {
            let (_, status, b) = st.odd.remove(at).unwrap();
            return (status, b.replace("SENT", if what == "token" { body } else { auth }));
        }
        if what == "token" {
            return match self.signed(body) {
                Ok(()) => {
                    st.ids += 1;
                    let t = format!("ya29.token-{}", st.ids);
                    st.tokens.insert(t.clone());
                    (200, json!({ "access_token": t, "expires_in": 3599, "token_type": "Bearer" }).to_string())
                }
                Err(e) => (400, json!({ "error": "invalid_grant", "error_description": e }).to_string()),
            };
        }
        if !auth.strip_prefix("Bearer ").is_some_and(|t| st.tokens.contains(t)) {
            return (401, json!({ "error": { "code": 401, "message": "Request had invalid authentication credentials.", "status": "UNAUTHENTICATED" } }).to_string());
        }
        assert_eq!(path, format!("/v1/{}:{what}", self.sub));
        let now = Instant::now();
        let ids: Vec<String> = v["ackIds"].as_array().into_iter().flatten().map(|a| a.as_str().unwrap().to_string()).collect();
        let bad = (400, json!({ "error": { "code": 400, "message": "Some acknowledgement ids in the request were invalid.", "status": "INVALID_ARGUMENT" } }).to_string());
        match what.as_str() {
            "pull" => {
                drop(st);
                let n = v["maxMessages"].as_u64().filter(|n| (1..=1000).contains(n)).unwrap() as usize;
                let by = now + self.st().waits;
                // (Who asked may be gone: then it gets nothing.)
                let gone = |c: &TcpStream| {
                    c.set_nonblocking(true).unwrap();
                    let r = c.peek(&mut [0]);
                    c.set_nonblocking(false).unwrap();
                    matches!(r, Ok(0)) || r.is_err_and(|e| e.kind() != std::io::ErrorKind::WouldBlock)
                };
                loop {
                    if gone(c) {
                        return (0, String::new());
                    }
                    let got = self.st().give(n);
                    if !got.is_empty() {
                        return (200, json!({ "receivedMessages": got }).to_string());
                    }
                    if Instant::now() >= by {
                        return (200, "{}".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "acknowledge" | "modifyAckDeadline" => {
                assert!(!ids.is_empty(), "it must not be empty");
                let good = |m: &Msg, id: &String| m.out.as_ref().is_some_and(|(a, until)| a == id && *until > now);
                if st.once && !ids.iter().all(|id| st.all.iter().any(|m| good(m, id))) {
                    return bad;
                }
                let secs = v["ackDeadlineSeconds"].as_u64();
                if what == "modifyAckDeadline" && !secs.is_some_and(|s| s <= 600) {
                    return bad;
                }
                let speed = st.speed;
                for m in st.all.iter_mut().filter(|m| m.out.as_ref().is_some_and(|(a, _)| ids.contains(a))) {
                    match secs {
                        None => (m.done, m.out) = (true, None),
                        // (One that's over isn't Google's to give more time.)
                        Some(s) if m.out.as_ref().unwrap().1 > now => m.out.as_mut().unwrap().1 = now + Duration::from_secs(s) / speed,
                        _ => {}
                    }
                }
                (200, "{}".into())
            }
            _ => panic!("{path}"),
        }
    }

    /// Is it what a service account sends for a token to read with?
    fn signed(&self, form: &str) -> Result<(), String> {
        let jwt = form.strip_prefix("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=").ok_or("Bad Request")?;
        let part = |s: &str| {
            let s = s.replace('-', "+").replace('_', "/");
            crate::ws::unbase64(&format!("{s}{}", &"==="[..(4 - s.len() % 4) % 4])).unwrap()
        };
        let (text, sig) = jwt.rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&signature::RSA_PKCS1_2048_8192_SHA256, &self.public).verify(text.as_bytes(), &part(sig)).map_err(|_| "Invalid JWT Signature.")?;
        let (head, claims) = text.split_once('.').unwrap();
        let (head, c): (Json, Json) = (serde_json::from_slice(&part(head)).unwrap(), serde_json::from_slice(&part(claims)).unwrap());
        assert_eq!(head, json!({ "alg": "RS256", "typ": "JWT", "kid": "k1" }));
        // Google's own, whatever the key's file says.
        assert_eq!((&c["iss"], &c["aud"], &c["scope"]), (&json!(EMAIL), &json!("https://oauth2.googleapis.com/token"), &json!("https://www.googleapis.com/auth/pubsub")));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let (iat, exp) = (c["iat"].as_u64().unwrap(), c["exp"].as_u64().unwrap());
        assert!(iat <= now && exp > now && exp - iat <= 3600);
        Ok(())
    }
}

impl St {
    /// What a pull gets now.
    fn give(&mut self, n: usize) -> Vec<Json> {
        let now = Instant::now();
        // What's over comes again; with an order, all that's after it too,
        // even what was acknowledged.
        for i in 0..self.all.len() {
            if self.all[i].out.as_ref().is_some_and(|o| o.1 <= now) {
                self.all[i].out = None;
                let key = self.all[i].key.clone();
                if self.ordered && !key.is_empty() {
                    for m in self.all[i + 1..].iter_mut().filter(|m| m.key == key && (m.done || m.out.is_some())) {
                        (m.done, m.out) = (false, None);
                    }
                }
            }
        }
        // One batch of a key's at a time.
        let busy: BTreeSet<String> = self.all.iter().filter(|m| self.ordered && !m.key.is_empty() && m.out.is_some()).map(|m| m.key.clone()).collect();
        let (deadline, counts) = (self.deadline / self.speed, self.counts);
        let mut got = vec![];
        for m in self.all.iter_mut().filter(|m| !m.done && m.out.is_none() && !busy.contains(&m.key)).take(n) {
            self.ids += 1;
            m.tries += 1;
            let ack = format!("ack-{}", self.ids);
            let good = if self.refuses.take_if(|i| format!("m{}", *i + 1) == m.id).is_some() { "another's".into() } else { ack.clone() };
            m.out = Some((good, now + deadline));
            let mut msg = json!({ "messageId": m.id, "publishTime": published(&m.id) });
            if !m.data.is_empty() {
                msg["data"] = m.data.as_str().into();
            }
            if !m.attributes.is_null() {
                msg["attributes"] = m.attributes.clone();
            }
            if !m.key.is_empty() {
                msg["orderingKey"] = m.key.as_str().into();
            }
            let mut r = json!({ "ackId": ack, "message": msg });
            if counts {
                r["deliveryAttempt"] = m.tries.into();
            }
            got.push(r);
        }
        self.most = self.most.max(self.all.iter().filter(|m| m.out.is_some()).count());
        got
    }
}

// ---- A reader on it, whose consumer is the test ----

struct Reads {
    f: Arc<Feed>,
    done: std::thread::JoinHandle<Result<(), String>>,
}

fn reads_with(g: &Google, key: &str, at_once: usize) -> Reads {
    reads_of(&g.sub, key, at_once)
}

fn reads_of(sub: &str, key: &str, at_once: usize) -> Reads {
    let cfg = Cfg { name: "s".into(), pool: None, consumer: "work".into(), id: None, take: Take::Google(Sub { name: sub.into(), key: key.into() }), at_once, timeout: Duration::from_secs(5) };
    let f = Arc::new(Feed::new(Arc::new(cfg), Instant::now() + Duration::from_secs(600), Box::new(|| {})));
    let (feed, me) = (f.clone(), sub.to_string());
    let done = std::thread::spawn(move || {
        let Take::Google(sub) = &feed.cfg.take else { unreachable!() };
        read(&feed, &me, sub, &AtomicBool::new(false))
    });
    Reads { f, done }
}

fn reads(g: &Google, at_once: usize) -> Reads {
    reads_with(g, &g.key, at_once)
}

const LONG: Duration = Duration::from_secs(20);

fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < LONG, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Reads {
    /// The next call, if it comes within `ms`.
    fn within(&self, ms: u64) -> Option<(u64, Json)> {
        let by = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some((token, call)) = self.f.next(Instant::now()) {
                let v: Json = serde_json::from_slice(&call).unwrap();
                assert_eq!((v["to"].as_str(), v["method"].as_str()), (Some("work"), Some("SOURCE")));
                return Some((token, serde_json::from_str(v["body"].as_str().unwrap()).unwrap()));
            }
            if Instant::now() >= by {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn next(&self) -> (u64, Json) {
        self.within(LONG.as_millis() as u64).expect("no call")
    }

    fn answer(&self, token: u64, ok: bool) {
        self.f.answered(token, ok, Instant::now());
    }

    fn trouble(&self) -> String {
        let mut why = None;
        eventually("no trouble", || {
            why = self.f.st().trouble.take();
            why.is_some()
        });
        why.unwrap()
    }

    /// The next so many messages, each done. Fewer, if no more come.
    fn does(&self, n: usize) -> Vec<String> {
        let one = |(token, m): (u64, Json)| {
            self.answer(token, true);
            m["message"].as_str().unwrap_or("not a message").to_string()
        };
        (0..n).map_while(|_| self.within(LONG.as_millis() as u64).map(one)).collect()
    }

    /// Told to go: it does, and well.
    fn leave(self) {
        self.f.stop();
        self.done.join().unwrap().unwrap();
    }
}

#[test]
fn a_message_is_acknowledged_once_its_done() {
    let g = Google::new();
    let (a, b) = (g.publish(b"one", Json::Null, ""), g.publish("caf\u{e9}".as_bytes(), json!({ "to": "eu" }), ""));
    let r = reads(&g, 10);
    let (one, two) = (r.next(), r.next());
    // Google doesn't count tries here, so nobody makes a number up.
    assert_eq!(one.1, json!({ "source": "s", "id": a, "message": "one", "attributes": {}, "published": published("m1") }));
    assert_eq!(two.1, json!({ "source": "s", "id": b, "message": "caf\u{e9}", "attributes": { "to": "eu" }, "published": published("m2") }));
    // At work, it's not done.
    std::thread::sleep(Duration::from_millis(600));
    assert!(g.done().is_empty() && g.asked("acknowledge").is_empty());
    r.answer(two.0, true);
    eventually("the second is done", || g.done() == [b.clone()]);
    r.answer(one.0, true);
    eventually("both are", || g.done().len() == 2);
    // Bytes that aren't text, and a message that's only attributes.
    g.publish(b"\xff\x00", Json::Null, "");
    g.publish(b"", json!({ "k": "v" }), "");
    let (c, d) = (r.next(), r.next());
    assert_eq!((&c.1["message"], &d.1["message"], &d.1["attributes"]["k"]), (&json!({ "b64": "/wA=" }), &json!(""), &json!("v")));
    r.leave();
    assert_eq!(g.asked("token").len(), 1, "one token does for all of it");
}

/// Google gives 1 second here, and the consumer takes 13.
#[test]
fn a_consumer_may_take_longer_than_the_deadline() {
    let g = Google::new();
    g.st().deadline = Duration::from_secs(1);
    g.publish(b"long", Json::Null, "");
    let r = reads(&g, 2);
    let (token, _) = r.next();
    // Held before the call was made.
    assert_eq!(g.asked("modifyAckDeadline")[0]["ackDeadlineSeconds"], 30);
    assert_eq!(r.within(13_000), None, "it came again while it was at work");
    assert!(g.asked("modifyAckDeadline").len() >= 2, "it's held again and again");
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    assert_eq!(g.st().all[0].tries, 1);
    r.leave();
}

/// One that failed comes again after a while, as the same message. Its tries
/// are said only if Google counts them.
#[test]
fn one_that_failed_comes_again() {
    let g = Google::new();
    g.counts(10);
    let id = g.publish(b"x", Json::Null, "");
    let r = reads(&g, 5);
    for tries in 1..=3 {
        let (token, m) = r.next();
        assert_eq!((&m["id"], &m["attempts"]), (&json!(id), &json!(tries)));
        r.answer(token, tries == 3);
        if tries < 3 {
            // Not at once: 10 of Google's seconds, one of ours.
            assert_eq!(r.within(600), None);
        }
    }
    eventually("it's done", || g.done().len() == 1);
    r.leave();
}

/// Google doesn't promise to keep to a deadline. The same message again, while
/// it's at work, isn't a second call, and what's acknowledged is the new one.
#[test]
fn one_that_comes_while_its_at_work_isnt_done_twice() {
    let g = Google::new();
    g.publish(b"x", Json::Null, "");
    let r = reads(&g, 5);
    let (token, _) = r.next();
    g.lapse();
    eventually("it was given again", || g.st().all[0].tries == 2);
    assert_eq!(r.within(1000), None);
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    r.leave();
}

/// The acknowledgment is refused twice, and then lost: said again, not done
/// again, as long as this reader has it.
#[test]
fn an_acknowledgment_thats_lost_is_said_again() {
    let g = Google::new();
    let unwell = json!({ "error": { "code": 503, "message": "The service was unable to fulfill your request.", "status": "UNAVAILABLE" } }).to_string();
    g.st().odd.extend([("acknowledge", 503, unwell), ("acknowledge", 0, String::new())]);
    let id = g.publish(b"x", Json::Null, "");
    let r = reads(&g, 5);
    let (token, _) = r.next();
    r.answer(token, true);
    assert_eq!(r.trouble(), "Google says 503: The service was unable to fulfill your request.");
    eventually("it's done", || g.done().len() == 1);
    assert_eq!((g.asked("acknowledge").len(), r.within(200)), (3, None));
    // One Google said yes to, and forgot: the consumer can tell by its id.
    g.st().odd.push_back(("acknowledge", 200, "{}".into()));
    let other = g.publish(b"y", Json::Null, "");
    let (token, m) = r.next();
    r.answer(token, true);
    eventually("it was said", || g.asked("acknowledge").len() == 4);
    g.lapse();
    let (token, again) = r.next();
    assert_eq!((&m["id"], &again["id"], id == other), (&json!(other), &json!(other), false));
    r.answer(token, true);
    eventually("and that too", || g.done().len() == 2);
    r.leave();
}

/// Of one key's messages one is at work at a time, in order, and the others
/// don't wait for them. After one that fails, those behind it wait for it.
#[test]
fn an_ordering_keys_messages_keep_their_order() {
    let g = Google::new();
    (g.st().ordered, g.st().speed) = (true, 10);
    for m in ["a1", "a2", "b1", "a3", "-", "b2"] {
        g.publish(m.as_bytes(), Json::Null, m[..1].trim_matches('-'));
    }
    let r = reads(&g, 10);
    let (a1, b1, free) = (r.next(), r.next(), r.next());
    assert_eq!([&a1.1["message"], &b1.1["message"], &free.1["message"]], ["a1", "b1", "-"]);
    assert_eq!((&a1.1["ordering_key"], &free.1["ordering_key"]), (&json!("a"), &Json::Null));
    assert_eq!(r.within(300), None, "one of a key's at a time");
    r.answer(a1.0, true);
    let a2 = r.next();
    assert_eq!(a2.1["message"], "a2");
    r.answer(free.0, true);
    r.answer(a2.0, false);
    // It's the consumer that fails, as far as anyone knows: a moment's rest.
    // Then b goes on, and a3 only after a2.
    r.answer(b1.0, true);
    let mut order = vec![];
    while order.len() < 3 {
        let (token, m) = r.next();
        order.push(m["message"].as_str().unwrap().to_string());
        r.answer(token, true);
    }
    order.retain(|m| m != "b2");
    assert_eq!(order, ["a2", "a3"]);
    eventually("all are done", || g.done().len() == 6);
    r.leave();
}

/// A key's messages all come again while some wait here: the new ones count,
/// and the order stays.
#[test]
fn a_batch_that_comes_again_keeps_its_order() {
    let g = Google::new();
    g.st().ordered = true;
    for m in ["1", "2", "3"] {
        g.publish(m.as_bytes(), Json::Null, "k");
    }
    let r = reads(&g, 10);
    let one = r.next();
    assert_eq!(one.1["message"], "1");
    g.lapse();
    eventually("they came again", || g.st().all.iter().all(|m| m.tries == 2));
    // The first is at work still, and the others wait once.
    assert_eq!(r.within(500), None);
    // Once more, and the first is done just as they're taken in.
    g.st().stuck = "modifyAckDeadline";
    g.lapse();
    eventually("they came once more", || g.st().all.iter().all(|m| m.tries == 3));
    std::thread::sleep(Duration::from_millis(500));
    r.answer(one.0, true);
    g.st().stuck = "";
    for want in ["2", "3"] {
        let (token, m) = r.next();
        assert_eq!(m["message"], want);
        r.answer(token, true);
    }
    eventually("all are done", || g.done().len() == 3);
    assert_eq!(r.within(300), None);
    assert!(r.f.st().bytes == 0 && r.f.st().waiting.is_empty());
    r.leave();
}

/// So many messages with one key, the first of them done, and Google doesn't
/// know: it forgot, or (`once`) refused to hear it. The second is at work.
fn first_isnt_known_done(n: usize, at_once: usize, once: bool) -> (Arc<Google>, Reads, u64) {
    let g = Google::new();
    (g.st().ordered, g.st().once) = (true, once);
    (1..=n).for_each(|i| drop(g.publish(i.to_string().as_bytes(), Json::Null, "k")));
    let r = reads(&g, at_once);
    let one = r.next();
    if once {
        g.st().all[0].out.as_mut().unwrap().0 = "another's".into();
    } else {
        g.st().odd.push_back(("acknowledge", 200, "{}".into()));
    }
    r.answer(one.0, true);
    let two = r.next();
    assert_eq!((&one.1["message"], &two.1["message"]), (&json!("1"), &json!("2")));
    eventually("the first was said to be done", || g.asked("acknowledge").len() == 1);
    // (Its place is free once Google has answered, and another pull is out.)
    std::thread::sleep(Duration::from_millis(500));
    (g, r, two.0)
}

/// Google gives all of them again, from the first, while the second is at
/// work and the others wait here. They're all done again, the second too: or
/// a consumer that keeps the last would end with the first.
#[test]
fn a_batch_from_further_back_goes_first() {
    for (n, once, ok) in [(3, false, true), (2, false, true), (2, true, true), (2, false, false)] {
        let (g, r, two) = first_isnt_known_done(n, 10, once);
        g.lapse();
        eventually("they came again", || g.st().all.iter().all(|m| m.tries == 2));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(r.within(100), None, "one of a key's at a time");
        r.answer(two, ok);
        let (token, m) = r.next();
        assert_eq!(m["message"], "1", "{n} {once} {ok}");
        // The second isn't said to be done, as it's still to be done again.
        std::thread::sleep(Duration::from_millis(500));
        assert!(g.done().is_empty());
        r.answer(token, true);
        assert_eq!(r.does(n - 1), ["2", "3"][..n - 1], "{n} {once} {ok}");
        eventually("all are done", || g.done().len() == n);
        assert_eq!(r.within(300), None);
        assert!(r.f.st().bytes == 0 && g.st().all.iter().all(|m| m.tries == 2));
        r.leave();
    }
}

/// Without order, Google gives more of a key while some of it waits here:
/// that keeps its place, and isn't left to come again.
#[test]
fn a_key_in_a_subscription_without_order() {
    let g = Google::new();
    let r = reads(&g, 10);
    let out = |n: usize| eventually("they're here", || g.st().all.iter().filter(|m| m.out.is_some()).count() == n);
    (1..=3).for_each(|n| drop(g.publish(n.to_string().as_bytes(), json!({}), "k")));
    let (one, m) = r.next();
    assert_eq!(m["message"], "1");
    out(3);
    (4..=5).for_each(|n| drop(g.publish(n.to_string().as_bytes(), json!({}), "k")));
    out(5);
    std::thread::sleep(Duration::from_millis(300));
    r.answer(one, true);
    assert_eq!(r.does(4), ["2", "3", "4", "5"]);
    eventually("all are done", || g.done().len() == 5);
    assert!(g.st().all.iter().all(|m| m.tries == 1) && r.f.st().bytes == 0);
    r.leave();
}

/// The same, with the second done and Google still to hear of it.
#[test]
fn whats_done_after_one_that_comes_again_is_done_again() {
    let (g, r, two) = first_isnt_known_done(2, 10, false);
    g.st().odd.push_back(("acknowledge", 503, "{}".into()));
    r.answer(two, true);
    assert_eq!(r.trouble(), "Google says 503");
    g.lapse();
    let (one, m) = r.next();
    assert_eq!(m["message"], "1");
    // It's not told any more: it's still to be done.
    std::thread::sleep(WAIT * 2);
    assert!(g.done().is_empty());
    r.answer(one, true);
    assert_eq!(r.does(1), ["2"]);
    eventually("both are done", || g.done().len() == 2);
    r.leave();
}

/// The first is at work again, and the second is done and still to be told,
/// when both come again: the second is done after it.
#[test]
fn whats_done_after_one_at_work_is_done_again() {
    let (g, r, two) = first_isnt_known_done(2, 10, false);
    // (So that the first can come alone.)
    g.st().ordered = false;
    g.st().odd.extend(vec![("acknowledge", 503, "{}".to_string()); 100]);
    r.answer(two, true);
    assert_eq!(r.trouble(), "Google says 503");
    g.st().all[0].out.as_mut().unwrap().1 = Instant::now();
    let (one, m) = r.next();
    assert_eq!(m["message"], "1");
    eventually("another pull is out", || g.asked("pull").len() == 3);
    g.lapse();
    eventually("both came again", || g.st().all[1].tries == 2);
    std::thread::sleep(Duration::from_millis(500));
    g.st().odd.clear();
    r.answer(one, true);
    assert_eq!(r.does(1), ["2"]);
    eventually("both are done", || g.done().len() == 2);
    r.leave();
}

/// The same, with room here for only the first. The second isn't given with
/// it, so what it's acknowledged by is good no more, and it comes after.
#[test]
fn a_batch_thats_cut_short_keeps_its_order() {
    let (g, r, two) = first_isnt_known_done(2, 2, false);
    g.lapse();
    eventually("the first came again", || g.st().all[0].tries == 2);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(g.st().all[1].tries, 1);
    r.answer(two, true);
    assert_eq!(r.does(2), ["1", "2"]);
    eventually("both are done", || g.done().len() == 2);
    r.leave();
}

/// The first fails just as Google gives all of them again, with one more: as
/// they're taken in (`stuck`), or when it couldn't be told yet. The new one
/// doesn't go before those that failed.
#[test]
fn a_new_one_waits_for_those_that_failed() {
    for stuck in [true, false] {
        let g = Google::new();
        g.st().ordered = true;
        (1..=3).for_each(|i| drop(g.publish(i.to_string().as_bytes(), Json::Null, "k")));
        let r = reads(&g, 10);
        let (one, _) = r.next();
        eventually("another pull is out", || g.asked("pull").len() == 2);
        g.publish(b"4", Json::Null, "k");
        if stuck {
            let held = g.asked("modifyAckDeadline").len();
            g.st().stuck = "modifyAckDeadline";
            g.lapse();
            eventually("they're to be held", || g.asked("modifyAckDeadline").iter().skip(held).any(|a| a["ackIds"].as_array().unwrap().len() == 4));
            r.answer(one, false);
            g.st().stuck = "";
        } else {
            g.st().odd.push_back(("modifyAckDeadline", 503, "{}".into()));
            r.answer(one, false);
            assert_eq!(r.trouble(), "Google says 503");
            g.lapse();
        }
        assert_eq!(r.does(4), ["1", "2", "3", "4"], "{stuck}");
        eventually("all are done", || g.done().len() == 4);
        r.leave();
    }
}

/// Exactly once, and the first of a key's (or the second) is ours no more as
/// they're taken in: those behind it wait for it, and nothing else does.
#[test]
fn whats_behind_one_thats_refused_waits_for_it() {
    for bad in [0, 1] {
        let g = Google::new();
        (g.st().ordered, g.st().once, g.st().deadline) = (true, true, Duration::from_secs(2));
        (1..=3).for_each(|i| drop(g.publish(i.to_string().as_bytes(), Json::Null, "k")));
        g.publish(b"other", Json::Null, "");
        g.st().refuses = Some(bad);
        let r = reads(&g, 10);
        let want = if bad == 0 { ["other", "1", "2", "3"] } else { ["1", "other", "2", "3"] };
        assert_eq!(r.does(4), want);
        eventually("all are done", || g.done().len() == 4);
        r.leave();
    }
}

/// An empty answer isn't "nothing left", and isn't asked for without end.
#[test]
fn an_empty_answer_is_only_that() {
    let g = Google::new();
    g.st().waits = Duration::ZERO;
    let r = reads(&g, 5);
    std::thread::sleep(Duration::from_secs(3));
    let n = g.asked("pull").len();
    assert!((3..=8).contains(&n), "{n} pulls in 3 seconds");
    g.publish(b"x", Json::Null, "");
    let (token, _) = r.next();
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    r.leave();
}

/// It pulls what it has free calls for, and the rest waits at Google.
#[test]
fn no_more_is_pulled_than_may_be_at_work() {
    let g = Google::new();
    for i in 0..12 {
        g.publish(format!("{i}").as_bytes(), Json::Null, "");
    }
    let r = reads(&g, 3);
    for _ in 0..12 {
        let (token, _) = r.next();
        std::thread::sleep(Duration::from_millis(20));
        r.answer(token, true);
    }
    eventually("all are done", || g.done().len() == 12);
    assert_eq!(g.st().most, 3);
    assert!(g.asked("pull").iter().all(|p| (1..=3).contains(&p["maxMessages"].as_u64().unwrap())));
    // And while the consumer fails, it doesn't pull at all.
    g.st().waits = Duration::from_millis(200);
    g.publish(b"x", Json::Null, "");
    let (token, _) = r.next();
    r.f.st().fails = 7;
    r.answer(token, false);
    let was = g.asked("pull").len();
    std::thread::sleep(Duration::from_secs(4));
    assert!(g.asked("pull").len() <= was + 1, "a pull that was out may end, and no more");
    r.leave();
}

/// Told to go, it gives back what waits, for another to have at once, and
/// what's at work is acknowledged when it's done. A key's messages that wait
/// behind one at work go after it. (This subscription has no order, so Google
/// would give them out.) And its own pull, still out, takes none of them.
#[test]
fn one_that_leaves_gives_back_what_it_hasnt_begun() {
    let g = Google::new();
    g.st().waits = LONG;
    for (m, key) in [("a1", "a"), ("a2", "a"), ("x", ""), ("y", "")] {
        g.publish(m.as_bytes(), Json::Null, key);
    }
    let r = reads(&g, 10);
    let one = r.next();
    eventually("the rest wait", || r.f.st().waiting.len() == 3 && g.asked("pull").len() == 2);
    r.f.stop();
    eventually("they're given back", || g.asked("modifyAckDeadline").iter().any(|a| a["ackDeadlineSeconds"] == 0));
    std::thread::sleep(Duration::from_millis(200));
    let other = reads(&g, 10);
    let at_once = || other.within(5000).expect("nobody has it, and it didn't come");
    let mut got: Vec<(u64, Json)> = vec![at_once(), at_once()];
    got.sort_by_key(|(_, m)| m["message"].to_string());
    assert_eq!([&got[0].1["message"], &got[1].1["message"]], ["x", "y"]);
    assert_eq!(other.within(500), None, "a2 can't go before a1 is done");
    r.answer(one.0, true);
    r.done.join().unwrap().unwrap();
    let a2 = other.next();
    assert_eq!(a2.1["message"], "a2");
    got.push(a2);
    got.iter().for_each(|(t, _)| other.answer(*t, true));
    eventually("all are done", || g.done().len() == 4);
    other.leave();
}

/// A node that's cut off has no more say after its lease. Its messages come
/// again to the next one.
#[test]
fn what_a_dead_reader_held_comes_again() {
    let g = Google::new();
    let id = g.publish(b"x", Json::Null, "");
    let r = reads(&g, 5);
    assert_eq!(r.next().1["id"], json!(id));
    r.f.st().until = Instant::now();
    assert_eq!(r.f.next(Instant::now()), None);
    g.lapse();
    let other = reads(&g, 5);
    let (token, m) = other.next();
    assert_eq!(m["id"], json!(id));
    other.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    // (It waits for its call for as long as that may take, and goes.)
    assert_eq!(r.done.join().unwrap(), Ok(()));
    other.leave();
}

/// A subscription that delivers exactly once refuses a request that has one
/// acknowledgment ID that's no longer good. The others still count.
#[test]
fn exactly_once_refuses_what_isnt_ours() {
    let g = Google::new();
    g.st().once = true;
    (0..3).for_each(|i| drop(g.publish(format!("{i}").as_bytes(), Json::Null, "")));
    let r = reads(&g, 3);
    let all = [r.next(), r.next(), r.next()];
    g.st().all[1].out.as_mut().unwrap().0 = "another's".into();
    // (Together, so they're said together.)
    {
        let mut st = r.f.st();
        for (t, _) in &all {
            let o = st.out.remove(t).unwrap();
            st.bytes -= o.bytes;
            st.acks.extend(o.entry);
        }
    }
    r.f.poke();
    eventually("the other two are done", || g.done() == ["m1", "m3"]);
    g.lapse();
    let (token, m) = r.next();
    assert_eq!(m["message"], "1");
    r.answer(token, true);
    eventually("and that one", || g.done().len() == 3);
    r.leave();
}

/// A key that's wrong, a right that's missing, a subscription that isn't
/// there: it says why, and goes on trying. What was sent isn't in what it says.
#[test]
fn whats_wrong_is_said_and_no_secret_is() {
    let g = Google::new();
    let not = |code: u16, m: &str| json!({ "error": { "code": code, "message": m, "status": "X" } }).to_string();
    g.st().odd.extend([
        ("token", 400, json!({ "error": "invalid_grant", "error_description": "no: SENT" }).to_string()),
        ("pull", 403, not(403, "User not authorized to perform this action.")),
        ("pull", 404, not(404, "Resource not found (resource=orders). SENT")),
    ]);
    g.publish(b"x", Json::Null, "");
    let r = reads(&g, 5);
    let (a, b, c) = (r.trouble(), r.trouble(), r.trouble());
    assert!(a.starts_with("no token for its key: Google says 400: invalid_grant: no: grant_type=") && a.ends_with("assertion=..."), "{a}");
    assert_eq!(b, "Google says 403: User not authorized to perform this action.");
    assert_eq!(c, "Google says 404: Resource not found (resource=orders). Bearer ...");
    assert!(r.f.st().up.is_none());
    let (token, _) = r.next();
    assert!(r.f.st().up.is_some());
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    r.leave();
    // Another account's key: Google finds out.
    let r = reads_with(&g, &key().0, 5);
    assert_eq!(r.trouble(), "no token for its key: Google says 400: invalid_grant: Invalid JWT Signature.");
    r.leave();
    // And what isn't one at all, found out here. Nothing of it is said.
    let good: Json = serde_json::from_str(&g.key).unwrap();
    let with = |k: &str, v: &str| {
        let mut f = good.clone();
        f[k] = v.into();
        f.to_string()
    };
    for (bad, why) in [("SECRET".to_string(), "JSON"), ("\"host\"".into(), "JSON"), (with("type", "SECRET"), "type"), (with("private_key", "SECRET"), "can't be read"), (with("private_key", "-----BEGIN PRIVATE KEY-----\nU0VDUkVU\n-----END PRIVATE KEY-----\n"), "isn't an RSA key")] {
        let e = reads_with(&g, &bad, 5).done.join().unwrap().unwrap_err();
        assert!(e.contains(why) && !e.contains("SECRET") && !e.contains("U0VD"), "{e}");
    }
    let sub = Sub { name: "projects/p/subscriptions/s".into(), key: "SECRET".into() };
    assert_eq!(format!("{sub:?} {:?}", Take::Google(sub.clone())), "projects/p/subscriptions/s Google(projects/p/subscriptions/s)");
}

/// A token that's good no more is replaced, and nobody hears of it.
#[test]
fn a_token_that_ran_out_is_replaced() {
    let g = Google::new();
    let r = reads(&g, 5);
    eventually("it pulls", || !g.asked("pull").is_empty());
    g.publish(b"x", Json::Null, "");
    let (token, _) = r.next();
    g.st().tokens.clear();
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    g.st().tokens.clear();
    g.publish(b"y", Json::Null, "");
    let (token, _) = r.next();
    r.answer(token, true);
    eventually("and that", || g.done().len() == 2);
    assert!(r.f.st().trouble.is_none());
    assert!((2..=4).contains(&g.asked("token").len()), "{}", g.asked("token").len());
    r.leave();
}

/// Only Google's two hosts, by name, over HTTPS, and never by a redirect:
/// whatever the key's file says, and whoever answers.
#[test]
fn it_goes_to_google_and_nowhere_else() {
    let sub = "projects/acme/subscriptions/orders";
    assert_eq!(places(sub), ("https://oauth2.googleapis.com/token".into(), format!("https://pubsub.googleapis.com/v1/{sub}")));
    let ask = |to: &str| {
        let said = Arc::new(Mutex::new(vec![]));
        let s = said.clone();
        let held = Arc::new(Fetcher::new("", Limits::default())).stream("x", Arc::new(List::of(&HOSTS)), format!("{}\n", json!({ "method": "POST", "url": to })).into_bytes(), ASK, move |m| s.lock().unwrap().push(m));
        assert!(held.is_none(), "{to} was asked");
        let said = said.lock().unwrap();
        let Said::Head(h) = &said[0] else { panic!("{said:?}") };
        String::from_utf8(h.clone()).unwrap()
    };
    for to in ["http://127.0.0.1:1/token", "https://evil.example/token", "https://pubsub.googleapis.com.evil.example/", "https://storage.googleapis.com/", "https://pubsub.googleapis.com:8443/", "http://169.254.169.254/"] {
        assert!(ask(to).contains("isn't in the process's `fetch` list"), "{to}");
    }
    // A redirect is an answer like any other that isn't a 200.
    let (g, other) = (Google::new(), Google::new());
    g.st().odd.extend([("token", 307, format!("{}/token", other.at)), ("pull", 307, format!("{}/v1/x:pull", other.at))]);
    let r = reads(&g, 5);
    assert_eq!((r.trouble(), r.trouble()), ("no token for its key: Google says 307".into(), "Google says 307".into()));
    assert!(other.st().asked.is_empty());
    r.leave();
}

/// 10 MB is the most Google gives at once. A message that's too big for a
/// call comes without its data; an answer that's bigger than any should be is
/// dropped as it comes, and the next pull asks for less.
#[test]
fn big_ones() {
    let g = Google::new();
    g.publish(&vec![b'x'; 9 << 20], json!({ "at": "gs://b/o" }), "k");
    let r = reads(&g, 5);
    let (token, m) = r.next();
    assert_eq!(m, json!({ "source": "s", "id": "m1", "too_big": true, "attributes": { "at": "gs://b/o" }, "ordering_key": "k", "published": published("m1") }));
    r.answer(token, true);
    eventually("it's done", || g.done().len() == 1);
    g.st().odd.push_back(("pull", 200, "x".repeat(MAX_ANSWER + (1 << 20))));
    assert_eq!(r.trouble(), "Google's answer is over 20 MB");
    g.publish(b"y", Json::Null, "");
    let (token, m) = r.next();
    assert_eq!(m["message"], "y");
    assert_eq!(g.asked("pull").iter().filter(|p| p["maxMessages"] == 1).count(), 1);
    r.answer(token, true);
    eventually("and that", || g.done().len() == 2);
    r.leave();
    // What isn't an answer to a pull, and messages with no name.
    g.st().odd.extend([("pull", 200, "<html>".into()), ("pull", 200, json!({ "receivedMessages": [{}, { "ackId": "a" }, { "message": { "messageId": "b" } }] }).to_string())]);
    let r = reads(&g, 5);
    assert_eq!(r.trouble(), "Google's answer to a pull can't be read");
    assert_eq!(r.within(1500), None);
    r.leave();
}

/// What only the real one can show: plan.md has the commands that set it up
/// ("Google Pub/Sub as a source"). It prints what Google does where its pages
/// don't say.
#[test]
#[ignore = "needs a project on Google (COMBD_PUBSUB_PROJECT, and COMBD_PUBSUB_KEY, a file)"]
fn googles_own_pubsub() {
    let project = std::env::var("COMBD_PUBSUB_PROJECT").expect("COMBD_PUBSUB_PROJECT");
    let key = std::fs::read_to_string(std::env::var("COMBD_PUBSUB_KEY").expect("COMBD_PUBSUB_KEY")).unwrap();
    let names = std::env::var("COMBD_PUBSUB_NAMES").unwrap_or("combd-test".into());
    let sub = |s: &str| format!("projects/{project}/subscriptions/{names}{s}");
    let f = reads_of(&sub("-none"), "", 1).f;
    // Requests of the test's own, to a topic or a subscription.
    let direct = |what: String| super::Google { feed: &f, source: "test", key: Key::read(&key).unwrap(), from: TOKEN.into(), at: format!("{API}/v1/{what}"), token: None, marks: HashMap::new() };
    let publish = |s: &str, all: &[(&[u8], &str)]| {
        let all: Vec<Json> = all.iter().map(|(b, k)| json!({ "data": crate::ws::base64(b), "attributes": { "at": "x" }, "orderingKey": k })).collect();
        direct(format!("projects/{project}/topics/{names}{s}")).ask("publish", &json!({ "messages": all }), ASK).unwrap_or_else(|e| panic!("{}", e.why)).wait(&f).unwrap_or_else(|e| panic!("{}", e.why));
    };
    let secret = |t: &str| t.contains("ya29") || t.contains("assertion=e") || t.contains("PRIVATE");

    // Each part has a subscription of its own, so they go at once.
    std::thread::scope(|sc| {
        sc.spawn(|| {
            publish("", &[(b"one", "")]);
            let r = reads_of(&sub(""), &key, 5);
            let (token, m) = r.next();
            println!("a message: {m}");
            assert!(m["message"] == "one" && m["attributes"]["at"] == "x" && m["attempts"].is_null() && m["published"] != "", "{m}");
            r.answer(token, false);
            let t = Instant::now();
            let (token, again) = r.within(90_000).expect("it didn't come again");
            println!("one that failed came again after {:?}", t.elapsed());
            assert!(again == m && t.elapsed() > AGAIN / 2);
            // At work for longer than the subscription's 10 seconds.
            assert_eq!(r.within(40_000), None, "it came again while it was at work");
            r.answer(token, true);
            // (A request to Google may be 10 MB, and this is a third bigger in it.)
            publish("", &[(&vec![b'x'; 7 << 20], "")]);
            let (token, m) = r.within(60_000).expect("the big one didn't come");
            assert_eq!(m["too_big"], true);
            r.answer(token, true);
            assert_eq!(r.within(45_000), None, "what's done came again");
            r.leave();

            let t = Instant::now();
            let mut call = direct(sub("")).ask("pull", &json!({ "maxMessages": 1 }), PULL).unwrap_or_else(|e| panic!("{}", e.why));
            let got = loop {
                if let Some(r) = call.done() {
                    break r;
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            println!("a pull with nothing to give: {:?} after {:?}", got.map(|b| String::from_utf8(b).unwrap()), t.elapsed());
            assert!(t.elapsed() < PULL - Duration::from_secs(15), "PULL is too short");
            let call = direct(sub("")).ask("pull", &json!({ "maxMessages": 1 }), PULL).unwrap_or_else(|e| panic!("{}", e.why));
            std::thread::sleep(Duration::from_secs(3));
            drop(call);
            std::thread::sleep(WAIT / 4);
            publish("", &[(b"two", "")]);
            let (t, r) = (Instant::now(), reads_of(&sub(""), &key, 5));
            let (token, _) = r.within(90_000).expect("a pull that was dropped took it");
            println!("after a pull that was dropped, a message came in {:?}", t.elapsed());
            r.answer(token, true);
            r.leave();
        });
        sc.spawn(|| {
            publish("-ordered", &[(b"1", "k"), (b"2", "k"), (b"3", "k"), (b"4", "k")]);
            let r = reads_of(&sub("-ordered"), &key, 10);
            let mut order = String::new();
            while !order.ends_with('4') {
                let (token, m) = r.within(120_000).unwrap_or_else(|| panic!("nothing after {order}"));
                order += m["message"].as_str().unwrap();
                r.answer(token, order != "12");
            }
            println!("in the order of their key, the second failing once: {order}");
            assert_eq!(order, "12234");
            r.leave();
        });
        sc.spawn(|| {
            publish("-dead", &[(b"x", "")]);
            let r = reads_of(&sub("-dead"), &key, 5);
            for tries in 1..=2 {
                let (token, m) = r.within(120_000).expect("nothing came");
                println!("with a dead-letter topic: attempts {}", m["attempts"]);
                assert!(m["attempts"].as_u64() >= Some(tries), "{m}");
                r.answer(token, tries == 2);
            }
            r.leave();
        });
        sc.spawn(|| {
            // Exactly once: one good ID and one that isn't, in one request.
            publish("-once", &[(b"x", "")]);
            let mut g = direct(sub("-once"));
            let ack = loop {
                let mut call = g.ask("pull", &json!({ "maxMessages": 1 }), PULL).unwrap_or_else(|e| panic!("{}", e.why));
                let b = loop {
                    if let Some(r) = call.done() {
                        break r.unwrap_or_else(|e| panic!("{}", e.why));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                };
                let v: Json = serde_json::from_slice(&b).unwrap();
                if let Some(a) = v["receivedMessages"][0]["ackId"].as_str() {
                    break a.to_string();
                }
            };
            let mixed = g.ask("acknowledge", &json!({ "ackIds": [ack, "not-one"] }), ASK).ok().unwrap().wait(&f);
            println!("one bad acknowledgment ID of two: {mixed:?}");
            let good = g.ask("acknowledge", &json!({ "ackIds": [ack] }), ASK).ok().unwrap().wait(&f);
            println!("and the good one again, alone: {good:?}");
        });
        sc.spawn(|| {
            for (what, s, key) in [("a subscription that isn't there", "-none", key.clone()), ("one it may not read", "-closed", key.clone()), ("another key", "", self::key().0)] {
                let r = reads_of(&sub(s), &key, 5);
                let why = r.trouble();
                println!("{what}: {why}");
                assert!(why.contains("Google says 4") && !secret(&why), "{why}");
                r.leave();
            }
        });
    });
}
