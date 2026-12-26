//! A small server that does what Google's documents say Cloud Storage's XML
//! API does, for the tests: its signature, generations, conditions on writes
//! by generation only, a 429 for writes to one object that come too fast,
//! and answers that get lost. It isn't Google: what only a real bucket can
//! show is listed in plan.md.
//!
//! The pages: request-preconditions, authentication/signatures,
//! authentication/canonical-requests, quotas, and xml-api/reference-status,
//! under <https://docs.cloud.google.com/storage/docs/>.

use crate::s3::{enc, Cond, Lent, S3};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const KEY: &str = "GOOGTESTKEY";
const SECRET: &str = "a-test's-secret";

/// What one write to come gets, whatever it asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// This status, and nothing is done.
    Refused(u16),
    /// This status, though it was done.
    Done(u16),
    /// It was done, and the connection closes without an answer.
    DoneNoAnswer,
}

/// What's wrong with this server, for the storage test to find.
#[derive(Clone, Copy, PartialEq)]
enum Wrong {
    Nothing,
    /// It doesn't look at conditions.
    Ignores,
    /// It looks, and then writes, with time for another in between.
    Races,
    /// It doesn't look at them in the race, but it takes one of those writes
    /// a second: only one seems to win, to who doesn't ask again for long.
    IgnoresInTheRace,
    /// It doesn't say what generation it wrote.
    NoGeneration,
}

struct Object {
    generation: u64,
    body: Vec<u8>,
    written: Instant,
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Object>,
    generation: u64,
    /// When each object was last written or deleted.
    last: HashMap<String, Instant>,
    /// What the next writes to a key that has this in it get.
    faults: VecDeque<(String, Fault)>,
    /// How many requests got each status (0: no answer).
    said: HashMap<u16, usize>,
}

pub struct Google {
    pub port: u16,
    state: Mutex<State>,
    wrong: Wrong,
    /// An object takes one write in this long.
    every: Duration,
    /// Whose tokens it takes.
    meta: std::sync::OnceLock<Arc<Meta>>,
}

/// What the metadata server does when it's asked.
#[derive(Clone, PartialEq)]
enum Says {
    /// A new token each time.
    Token,
    /// The last one again.
    Same,
    /// This, and then it closes.
    Text(String),
    /// Nothing, and it stays.
    Nothing,
    /// A little at a time, for as long as anyone listens.
    Drip,
}

/// A server that does what Google's pages say the metadata server does:
/// `docs.cloud.google.com/compute/docs/metadata/querying-metadata` and
/// `.../compute/docs/access/authenticate-workloads`.
pub struct Meta {
    pub at: std::net::SocketAddr,
    state: Mutex<MetaState>,
}

struct MetaState {
    says: Says,
    /// How long a token lasts, in seconds.
    life: u64,
    asked: usize,
    /// The tokens that are good, and until when.
    good: Vec<(String, Instant)>,
    /// How the bucket says no to another one.
    no: (u16, &'static str),
}

impl Meta {
    fn start(port: u16, life: u64) -> Arc<Meta> {
        let l = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let m = Arc::new(Meta { at: l.local_addr().unwrap(), state: Mutex::new(MetaState { says: Says::Token, life, asked: 0, good: vec![], no: (401, "InvalidAuthentication") }) });
        let me = m.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let m = me.clone();
                std::thread::spawn(move || m.serve(s));
            }
        });
        m
    }

    fn serve(&self, s: TcpStream) {
        let mut r = BufReader::new(s);
        let mut asked = String::new();
        while !asked.ends_with("\r\n\r\n") {
            if r.read_line(&mut asked).unwrap_or(0) == 0 {
                return;
            }
        }
        let mut w = r.into_inner();
        let mut st = self.state.lock().unwrap();
        st.asked += 1;
        let ok = asked.starts_with("GET /computeMetadata/v1/instance/service-accounts/default/token HTTP/1.1\r\n") && asked.contains("\r\nmetadata-flavor: Google\r\n") && asked.contains("\r\nhost: metadata.google.internal\r\n");
        let text = match st.says.clone() {
            _ if !ok => "HTTP/1.1 403 Forbidden\r\nMetadata-Flavor: Google\r\n\r\n".into(),
            Says::Text(t) => t,
            Says::Nothing | Says::Drip => {
                let drip = st.says == Says::Drip;
                drop(st);
                while !drip || w.write_all(b"HTTP").is_ok() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                return;
            }
            says => {
                if says == Says::Token || st.good.is_empty() {
                    let t = format!("ya29.secret-{}", st.asked);
                    let ends = Instant::now() + Duration::from_secs(st.life);
                    st.good.push((t, ends));
                }
                let (t, ends) = st.good.last().unwrap();
                let left = ends.saturating_duration_since(Instant::now()).as_secs_f64().round();
                let body = format!("{{\"access_token\":\"{t}\",\"expires_in\":{left:.0},\"token_type\":\"Bearer\"}}");
                format!("HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
            }
        };
        let _ = w.write_all(text.as_bytes());
    }

    fn says(&self, s: Says) {
        self.state.lock().unwrap().says = s;
    }

    fn asked(&self) -> usize {
        self.state.lock().unwrap().asked
    }

    /// Every token there is ends now, for the bucket.
    fn end(&self, no: (u16, &'static str)) {
        let mut st = self.state.lock().unwrap();
        st.good.clear();
        st.no = no;
    }

    /// Is this a good token? The answer to one that isn't has it in it, as a
    /// careless server's might.
    fn takes(&self, auth: &str) -> Result<(), (u16, String)> {
        let st = self.state.lock().unwrap();
        match auth.strip_prefix("Bearer ") {
            Some(t) if st.good.iter().any(|(g, ends)| g == t && *ends > Instant::now()) => Ok(()),
            t => Err((st.no.0, format!("{}</Code><Details>{t:?}</Details><Code>", st.no.1))),
        }
    }
}

type Heads = Vec<(String, String)>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hmac(k: &[u8], m: &str) -> Vec<u8> {
    let mut h = Hmac::<Sha256>::new_from_slice(k).unwrap();
    h.update(m.as_bytes());
    h.finalize().into_bytes().to_vec()
}

impl Google {
    fn start(port: u16, wrong: Wrong, every: Duration) -> Arc<Google> {
        let l = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let g = Arc::new(Google { port: l.local_addr().unwrap().port(), state: Mutex::new(State { generation: 1_766_700_000_000_000, ..Default::default() }), wrong, every, meta: Default::default() });
        let me = g.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let g = me.clone();
                std::thread::spawn(move || g.serve(s));
            }
        });
        g
    }

    fn client(&self) -> S3 {
        S3 { host: format!("127.0.0.1:{}", self.port), tls: false, pool: Default::default(), bucket: "b".into(), key: KEY.into(), secret: SECRET.into(), region: "us-east-1".into(), google: true, lent: None }
    }

    /// The same, with the machine's credentials in place of a key.
    fn lent(&self, meta: &Arc<Meta>) -> S3 {
        let _ = self.meta.set(meta.clone());
        S3 { key: "host".into(), secret: String::new(), lent: Some(Lent::from(meta.at)), ..self.client() }
    }

    fn next(&self, key: &str, faults: &[Fault]) {
        self.state.lock().unwrap().faults.extend(faults.iter().map(|f| (key.to_string(), *f)));
    }

    fn said(&self, status: u16) -> usize {
        self.state.lock().unwrap().said.get(&status).copied().unwrap_or(0)
    }

    fn serve(&self, s: TcpStream) {
        let mut r = BufReader::new(s);
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut w = line.split_whitespace().map(String::from);
            let (Some(method), Some(target)) = (w.next(), w.next()) else { return };
            let mut hs: Heads = vec![];
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 {
                    return;
                }
                let Some((k, v)) = l.trim_end().split_once(':') else { break };
                hs.push((k.to_ascii_lowercase(), v.trim().to_string()));
            }
            let len = head(&hs, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut body = vec![0; len];
            if r.read_exact(&mut body).is_err() {
                return;
            }
            let a = self.answer(&method, &target, &hs, body);
            *self.state.lock().unwrap().said.entry(a.as_ref().map_or(0, |a| a.0)).or_default() += 1;
            let Some((status, more, body)) = a else { return };
            // A 204 has no body, and says nothing of its length.
            let len = if status == 204 { String::new() } else { format!("content-length: {}\r\n", body.len()) };
            let more: String = more.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            if r.get_mut().write_all(&[format!("HTTP/1.1 {status} X\r\n{more}{len}\r\n").as_bytes(), &body].concat()).is_err() {
                return;
            }
        }
    }

    /// `None`: the connection closes.
    fn answer(&self, method: &str, target: &str, hs: &Heads, body: Vec<u8>) -> Option<(u16, Heads, Vec<u8>)> {
        let no = |status: u16, code: &str| Some((status, vec![], format!("<?xml version='1.0'?><Error><Code>{code}</Code></Error>").into_bytes()));
        match (self.meta.get(), head(hs, "authorization")) {
            (Some(m), Some(a)) if a.starts_with("Bearer ") => {
                if let Err((status, code)) = m.takes(a) {
                    return no(status, &code);
                }
            }
            _ => {
                if let Err(why) = signed(method, target, hs, &body) {
                    return no(403, &why);
                }
            }
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = unenc(path);
        let Some((bucket, key)) = path[1..].split_once('/') else {
            return if method == "GET" { Some((200, vec![], self.list(&path[1..], query).into_bytes())) } else { no(403, "AccessDenied") };
        };
        let name = format!("{bucket}/{key}");
        if method == "GET" {
            let st = self.state.lock().unwrap();
            let Some(o) = st.objects.get(&name) else { return no(404, "NoSuchKey") };
            return Some((200, self.heads(o), o.body.clone()));
        }
        if !matches!(method, "PUT" | "DELETE") {
            return no(405, "MethodNotAllowed");
        }
        let mut st = self.state.lock().unwrap();
        let fault = match st.faults.iter().position(|(k, _)| key.contains(k.as_str())) {
            Some(i) => st.faults.remove(i).map(|f| f.1),
            None => None,
        };
        if let Some(Fault::Refused(s)) = fault {
            return no(s, "SlowDown");
        }
        let blind = self.wrong == Wrong::IgnoresInTheRace && body.starts_with(b"racer");
        let raced = st.objects.get(&name).is_some_and(|o| o.body.starts_with(b"racer"));
        let every = if !blind { self.every } else if raced { Duration::from_secs(1) } else { Duration::ZERO };
        if fault.is_none() && st.last.get(&name).is_some_and(|t| t.elapsed() < every) {
            return no(429, "SlowDown");
        }
        // Its own condition. (`If-Match` and `If-None-Match` are for reads:
        // on a write they say nothing.)
        if let Some(g) = head(hs, "x-goog-if-generation-match").filter(|_| self.wrong != Wrong::Ignores && !blind) {
            let Ok(g) = g.parse::<u64>() else { return no(400, "InvalidArgument") };
            if st.objects.get(&name).map_or(0, |o| o.generation) != g {
                return no(412, "PreconditionFailed");
            }
        }
        if self.wrong == Wrong::Races {
            drop(st);
            std::thread::sleep(Duration::from_millis(20));
            st = self.state.lock().unwrap();
        }
        st.last.insert(name.clone(), Instant::now());
        let a = if method == "PUT" {
            st.generation += 1009;
            let o = Object { generation: st.generation, body, written: Instant::now() };
            let hs = self.heads(&o);
            st.objects.insert(name, o);
            Some((200, hs, vec![]))
        } else if st.objects.remove(&name).is_some() {
            Some((204, vec![], vec![]))
        } else {
            no(404, "NoSuchKey")
        };
        match fault {
            Some(Fault::Done(s)) => no(s, "ServiceUnavailable"),
            Some(Fault::DoneNoAnswer) => None,
            _ => a,
        }
    }

    fn heads(&self, o: &Object) -> Heads {
        // The same bytes have the same ETag, and another generation. The
        // ETag is last, so a client that takes both has the wrong one.
        let mut hs = vec![];
        if self.wrong != Wrong::NoGeneration {
            hs.push(("x-goog-generation".to_string(), o.generation.to_string()));
        }
        hs.extend([("ETag".to_string(), format!("\"{}\"", &hex(&Sha256::digest(&o.body))[..32])), ("Last-Modified".into(), date(o.written))]);
        hs
    }

    /// At most 100 at a time, though 1,000 may be asked for.
    fn list(&self, bucket: &str, query: &str) -> String {
        let q: HashMap<&str, String> = query.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k, unenc(v))).collect();
        assert_eq!(q.get("list-type").map(String::as_str), Some("2"));
        let (prefix, after) = (q.get("prefix").cloned().unwrap_or_default(), q.get("continuation-token").cloned().unwrap_or_default());
        let st = self.state.lock().unwrap();
        let mut keys = st.objects.keys().filter_map(|k| k.strip_prefix(bucket)?.strip_prefix('/')).filter(|k| k.starts_with(&prefix) && **k > *after);
        let page: Vec<&str> = keys.by_ref().take(100).collect();
        let more = keys.next().is_some();
        let contents: String = page.iter().map(|k| format!("<Contents><Key>{k}</Key></Contents>")).collect();
        let next = if more { format!("<NextContinuationToken>{}</NextContinuationToken>", page.last().unwrap()) } else { String::new() };
        format!("<?xml version='1.0'?><ListBucketResult><IsTruncated>{more}</IsTruncated>{next}{contents}</ListBucketResult>")
    }
}

fn head<'a>(hs: &'a Heads, k: &str) -> Option<&'a str> {
    hs.iter().find(|(h, _)| h == k).map(|(_, v)| v.as_str())
}

fn unenc(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn date(t: Instant) -> String {
    let at = (std::time::SystemTime::now() - t.elapsed()).duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // The day of the week isn't read by anyone.
    let (days, s) = (at / 86_400, at % 86_400);
    let (mut y, mut d) = (1970, days);
    let leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    while d >= 365 + leap(y) as u64 {
        d -= 365 + leap(y) as u64;
        y += 1;
    }
    let mut m = 0;
    for n in [31, 28 + leap(y) as u64, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if d < n {
            break;
        }
        d -= n;
        m += 1;
    }
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][m];
    format!("Sat, {:02} {mon} {y} {:02}:{:02}:{:02} GMT", d + 1, s / 3600, s % 3600 / 60, s % 60)
}

/// The signature, worked out from what came, as Google's pages say to: its
/// own kind with `x-goog-*` headers, or Amazon's with `x-amz-*`.
fn signed(method: &str, target: &str, hs: &Heads, body: &[u8]) -> Result<(), String> {
    let auth = head(hs, "authorization").ok_or("no signature")?;
    let (alg, auth) = auth.split_once(" Credential=").ok_or("no credential")?;
    let (prefix, service, kind, ours, other) = match alg {
        "GOOG4-HMAC-SHA256" => ("GOOG4", "storage", "goog4_request", "x-goog-", "x-amz-"),
        "AWS4-HMAC-SHA256" => ("AWS4", "s3", "aws4_request", "x-amz-", "x-goog-"),
        _ => return Err(format!("{alg}?")),
    };
    // One kind's names in a request signed as the other.
    if let Some((k, _)) = hs.iter().find(|(k, _)| k.starts_with(other)) {
        return Err(format!("{k} with {alg}"));
    }
    let mut parts = auth.split(", ");
    let (id, scope) = parts.next().and_then(|c| c.split_once('/')).ok_or("no scope")?;
    let names = parts.next().and_then(|p| p.strip_prefix("SignedHeaders=")).ok_or("no headers")?;
    let sig = parts.next().and_then(|p| p.strip_prefix("Signature=")).ok_or("no signature")?;
    let at = head(hs, &format!("{ours}date")).ok_or("no date")?;
    let [day, place, s, k] = scope.split('/').collect::<Vec<_>>()[..] else { return Err(format!("scope {scope}")) };
    if (s, k) != (service, kind) || id != KEY || !at.starts_with(day) {
        return Err("another scope, key, or day".into());
    }
    let list: Vec<&str> = names.split(';').collect();
    if !list.is_sorted() || !list.contains(&"host") || hs.iter().any(|(k, _)| k.starts_with(ours) && !list.contains(&k.as_str())) {
        return Err(format!("signed headers {names}"));
    }
    let payload = head(hs, &format!("{ours}content-sha256")).ok_or("no hash")?;
    if payload != hex(&Sha256::digest(body)) {
        return Err("another body".into());
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if !query.split('&').is_sorted() || path != enc(&unenc(path), true) {
        return Err("the path or the query isn't in its one form".into());
    }
    let mut canon = format!("{method}\n{path}\n{query}\n");
    for n in &list {
        canon += &format!("{n}:{}\n", head(hs, n).ok_or("a signed header that isn't there")?);
    }
    canon += &format!("\n{names}\n{payload}");
    let mut k = format!("{prefix}{SECRET}").into_bytes();
    for p in [day, place, service, kind] {
        k = hmac(&k, p);
    }
    let want = hex(&hmac(&k, &format!("{alg}\n{at}\n{scope}\n{}", hex(&Sha256::digest(canon.as_bytes())))));
    if want == sig { Ok(()) } else { Err("SignatureDoesNotMatch".into()) }
}

const FAST: Duration = Duration::from_millis(40);

/// The storage test passes, though the server takes one write to an object
/// at a time and slows the rest down. Spoken to as S3 (its host wasn't known
/// for Google's), its answers are good but for the conditions, which mean
/// nothing there: refused.
#[test]
fn a_google_bucket_passes_the_storage_test_and_only_as_googles() {
    let g = Google::start(0, Wrong::Nothing, FAST);
    let b = g.client();
    b.check().unwrap();
    assert!(g.said(429) > 0, "the race was slowed down: {:?}", g.state.lock().unwrap().said);
    assert_eq!(g.said(403), 0);
    let g = Google::start(0, Wrong::Nothing, Duration::ZERO);
    let e = S3 { google: false, ..g.client() }.check().unwrap_err();
    assert!(e.contains("overwrote an existing"), "{e}");
    assert_eq!(g.said(403), 1, "its key may not make buckets, and its signature is good");
}

/// A bucket that ignores conditions, one whose compare and write aren't one
/// step, and one that doesn't say what it wrote: refused, slowed down or not.
#[test]
fn a_google_bucket_that_breaks_its_promise_is_refused() {
    for every in [Duration::ZERO, FAST] {
        for (wrong, why) in [(Wrong::Ignores, "overwrote an existing"), (Wrong::Races, "must be 1"), (Wrong::IgnoresInTheRace, ""), (Wrong::NoGeneration, "generation")] {
            let e = Google::start(0, wrong, every).client().check().unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }
}

/// The heart of it: a write sent again never turns "someone else won" into
/// "I won", nor the other way round, when the first try's answer was a 429,
/// a 503, or nothing. What can't be told is an error, and reading it back
/// tells.
#[test]
fn a_write_sent_again_never_changes_who_won() {
    let g = Google::start(0, Wrong::Nothing, Duration::ZERO);
    let b = g.client();
    let all = [Fault::Refused(429), Fault::Refused(503), Fault::Done(429), Fault::Done(503), Fault::DoneNoAnswer];
    let mut n = 0;
    for first in all {
        for taken in [false, true] {
            for fresh in [true, false] {
                n += 1;
                let k = format!("k{n}");
                // What I know: nothing there, or the first one's generation.
                let cond = if fresh { Cond::IfAbsent } else { Cond::IfMatch(b.put(&k, b"old", &Cond::Any).unwrap().unwrap()) };
                if taken {
                    b.put(&k, b"theirs", &Cond::Any).unwrap().unwrap();
                    // Its condition fails: it isn't done, whatever is said.
                    if matches!(first, Fault::Done(_) | Fault::DoneNoAnswer) {
                        continue;
                    }
                }
                g.next(&k, &[first]);
                let said = b.put(&k, b"mine", &cond);
                let (there, tag) = b.get(&k).unwrap().unwrap();
                let mine = there == b"mine";
                assert_eq!(mine, !taken, "{first:?} {cond:?}");
                match said {
                    Ok(Ok(t)) => assert!(mine && t == tag, "{first:?} {cond:?}: told it won"),
                    Ok(Err(())) => panic!("{first:?} {cond:?}: told for certain that it lost, after a try that may have landed"),
                    Err(_) => assert!(taken || !matches!(first, Fault::Refused(_)), "{first:?} {cond:?}: not known, for no reason"),
                }
            }
        }
    }
    // Refused each time: an error, and never a "no".
    g.next("full", &[Fault::Refused(429); 4]);
    assert!(b.put("full", b"x", &Cond::IfAbsent).is_err());
    assert!(b.get("full").unwrap().is_none());
    // A plain "no" at the first try is certain.
    assert_eq!(b.put("k1", b"x", &Cond::IfAbsent).unwrap(), Err(()));
}

/// A tag that isn't a generation is never sent: "0" would ask that nothing
/// is there, and nothing at all would be no condition. The ETag, the same
/// for the same bytes, isn't taken for one.
#[test]
fn only_a_generation_is_a_tag() {
    let g = Google::start(0, Wrong::Nothing, Duration::ZERO);
    let b = g.client();
    for bad in ["", "0", "-1", "\"abc\"", "*", "1 2"] {
        assert!(b.put("t", b"x", &Cond::IfMatch(bad.into())).is_err(), "{bad:?}");
    }
    assert!(b.get("t").unwrap().is_none());
    let one = b.put("t", b"same", &Cond::IfAbsent).unwrap().unwrap();
    let two = b.put("t", b"same", &Cond::IfMatch(one.clone())).unwrap().unwrap();
    assert_ne!(one, two);
    assert_eq!(b.put("t", b"same", &Cond::IfMatch(one)).unwrap(), Err(()), "the same bytes, a generation later");
}

/// Listing past a page, deleting (a 204, and a 404 for what's gone), and
/// keys that need encoding.
#[test]
fn a_google_bucket_lists_and_deletes() {
    let g = Google::start(0, Wrong::Nothing, Duration::ZERO);
    let b = g.client();
    for i in 0..250 {
        b.put(&format!("l/{i:03} é+"), b"x", &Cond::Any).unwrap().unwrap();
    }
    let keys = b.list("l/").unwrap();
    assert_eq!((keys.len(), keys[249].as_str()), (250, "l/249 é+"));
    b.delete(&keys[0]).unwrap();
    b.delete(&keys[0]).unwrap();
    assert_eq!(b.list("l/").unwrap().len(), 249);
    let (_, at) = b.get_modified(&keys[1]).unwrap().unwrap();
    assert!((crate::host::now_ms() as u64 / 1000).abs_diff(at.unwrap()) < 60);
}

/// Two nodes write the catalog at once, on a bucket that slows them down and
/// loses answers: every change that was accepted is there, once.
#[test]
fn the_catalog_keeps_every_change_on_a_google_bucket() {
    let g = Google::start(0, Wrong::Nothing, FAST);
    let dir = std::env::temp_dir().join(format!("combd-gcs-cat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let nodes: Vec<_> = (0..2).map(|n| crate::catnode::CatNode::start(Arc::new(g.client()), dir.join(format!("{n}")), vec![])).collect();
    for i in 0..12 {
        g.next(&format!("{:x}", i % 10), &[[Fault::Done(503), Fault::Refused(429), Fault::DoneNoAnswer][i % 3]]);
    }
    let slots: Vec<u64> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..2)
            .map(|n| {
                let node = nodes[n].clone();
                sc.spawn(move || (0..15).map(|i| node.submit(&format!("n{n}/a{i}"), b"{}".to_vec()).unwrap()).collect::<Vec<_>>())
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let mut each = slots.clone();
    each.sort();
    each.dedup();
    assert_eq!(each.len(), 30, "each has a slot of its own: {slots:?}");
    let b = g.client();
    let mut there = vec![];
    for k in b.list("").unwrap() {
        if let Some(e) = crate::catalog::decode(&b.get(&k).unwrap().unwrap().0) {
            there.push(e.app);
        }
    }
    let all = there.len();
    there.sort();
    there.dedup();
    assert_eq!((all, there.len()), (30, 30), "every change once");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With the machine's credentials it's the same bucket, and one token does for
/// all the calls until it's near its end.
#[test]
fn a_google_bucket_takes_the_machines_credentials() {
    let (g, m) = (Google::start(0, Wrong::Nothing, FAST), Meta::start(0, 3600));
    let b = g.lent(&m);
    b.check().unwrap();
    std::thread::scope(|sc| {
        for i in 0..16 {
            let b = &b;
            sc.spawn(move || b.put(&format!("a/{i:02} é"), b"x", &Cond::IfAbsent).unwrap().unwrap());
        }
    });
    let keys = b.list("a/").unwrap();
    assert_eq!((keys.len(), keys[3].as_str()), (16, "a/03 é"));
    b.delete(&keys[0]).unwrap();
    assert!(b.get(&keys[0]).unwrap().is_none() && b.get(&keys[1]).unwrap().is_some());
    assert_eq!((m.asked(), g.said(401), g.said(403)), (1, 0, 0));
    // The node's many, at its start, ask once too.
    let b = g.lent(&m);
    std::thread::scope(|sc| (0..16).for_each(|_| drop(sc.spawn(|| b.get("a/01 é").unwrap()))));
    assert_eq!(m.asked(), 2);
}

/// The metadata server is slow, down, or something else: the token there is
/// works to its end, nobody waits long, and it isn't asked by every call.
/// After that every call is an error, until it's back.
#[test]
fn a_metadata_server_thats_down() {
    let (g, m) = (Google::start(0, Wrong::Nothing, Duration::ZERO), Meta::start(0, 9));
    let b = g.lent(&m);
    let t = Instant::now();
    b.put("k", b"x", &Cond::Any).unwrap().unwrap();
    // It has under 225 s left, so another is asked for, and doesn't come.
    m.says(Says::Drip);
    let waited = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|sc| (0..8).for_each(|_| drop(sc.spawn(|| {
        let mut most = Duration::ZERO;
        while t.elapsed() < Duration::from_secs(6) {
            let one = Instant::now();
            assert!(b.get("k").unwrap().is_some());
            most = most.max(one.elapsed());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(most < Duration::from_secs(8), "{most:?}");
        waited.fetch_add((most > Duration::from_secs(2)) as usize, std::sync::atomic::Ordering::Relaxed);
    }))));
    // Only who asks waits for the answer. The others go on with the old one.
    assert!(waited.into_inner() < 8, "all of them waited");
    assert!((2..=3).contains(&m.asked()), "{}", m.asked());
    std::thread::sleep(Duration::from_secs(10).saturating_sub(t.elapsed()));
    let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let to = format!("http://{}/", elsewhere.local_addr().unwrap());
    let (good, flavor) = ("{\"access_token\":\"ya29.secret-x\",\"expires_in\":3600}", "Metadata-Flavor: Google\r\n");
    let whole = |status: &str, more: &str| Says::Text(format!("HTTP/1.1 {status}\r\n{more}Content-Length: {}\r\n\r\n{good}", good.len()));
    for (says, why) in [
        (Says::Drip, "didn't answer"),
        (Says::Nothing, "didn't answer"),
        (Says::Text(String::new()), "didn't answer"),
        (whole("503 Service Unavailable", flavor), "HTTP 503"),
        (whole("302 Found", &format!("{flavor}Location: {to}\r\n")), "HTTP 302"),
        (whole("200 OK", ""), "isn't Google's"),
    ] {
        m.says(says);
        // (Past the second in which it isn't asked again.)
        std::thread::sleep(Duration::from_millis(1100));
        let (one, asked) = (Instant::now(), m.asked());
        std::thread::scope(|sc| (0..8).for_each(|_| drop(sc.spawn(|| {
            let e = b.put("k", b"y", &Cond::Any).unwrap_err().to_string();
            assert!(e.contains(why) && e.contains(&m.at.to_string()) && !e.contains("ya29"), "{e}, want {why}");
        }))));
        assert!(one.elapsed() < Duration::from_secs(8), "{why}: {:?}", one.elapsed());
        assert_eq!(m.asked(), asked + 1, "{why}");
    }
    assert!(elsewhere.accept().is_err(), "a redirect isn't followed");
    let e = S3 { lent: Some(Lent::from(elsewhere.local_addr().unwrap())), ..b.clone() };
    drop(elsewhere);
    assert!(e.get("k").unwrap_err().to_string().contains("no credentials"));
    m.says(Says::Token);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(b.get("k").unwrap().unwrap().0, b"x", "back");
}

/// The metadata server gives the same token out until near its end: it isn't
/// asked by every call until then.
#[test]
fn the_same_token_again() {
    let (g, m) = (Google::start(0, Wrong::Nothing, Duration::ZERO), Meta::start(0, 100));
    let b = g.lent(&m);
    m.says(Says::Same);
    let t = Instant::now();
    for _ in 0..50 {
        assert!(b.get("k").unwrap().is_none());
    }
    let most = 1 + t.elapsed().as_secs() as usize / 2;
    assert!(m.asked() <= most, "{} in {:?}", m.asked(), t.elapsed());
    std::thread::sleep(Duration::from_millis(2100));
    let asked = m.asked();
    assert!(b.get("k").unwrap().is_none());
    assert_eq!(m.asked(), asked + 1, "and then it is");
}

/// The bucket says that the token ended: one new token, and one more try. A
/// write with a condition is then never told that it lost for certain. And no
/// error has a token in it, whatever the bucket answers.
#[test]
fn a_token_that_ends_in_the_middle() {
    let (g, m) = (Google::start(0, Wrong::Nothing, Duration::ZERO), Meta::start(0, 3600));
    let b = g.lent(&m);
    let mut tag = b.put("k", b"0", &Cond::IfAbsent).unwrap().unwrap();
    for no in [(401, "InvalidAuthentication"), (400, "ExpiredToken"), (400, "InvalidToken"), (400, "TokenRefreshRequired")] {
        let asked = m.asked();
        m.end(no);
        assert!(b.get("k").unwrap().is_some(), "{no:?}");
        m.end(no);
        tag = b.put("k", b"1", &Cond::IfMatch(tag)).unwrap().unwrap();
        m.end(no);
        let e = b.put("k", b"2", &Cond::IfAbsent).unwrap_err().to_string();
        assert!(e.contains("may have landed"), "{no:?}: {e}");
        assert_eq!(m.asked(), asked + 3, "{no:?}");
    }
    assert_eq!(b.put("k", b"2", &Cond::IfAbsent).unwrap(), Err(()), "the first try: certain");
    // Many calls at once, and one asks.
    let asked = m.asked();
    m.end((401, "InvalidAuthentication"));
    std::thread::scope(|sc| (0..16).for_each(|_| drop(sc.spawn(|| b.get("k").unwrap().unwrap()))));
    assert_eq!(m.asked(), asked + 1);
    // Any other 400 or 403 isn't about the token. (The bucket's words are in
    // the error, and the token that this one puts in them isn't.)
    let (asked, said) = (m.asked(), (g.said(400), g.said(403)));
    m.end((400, "InvalidArgument"));
    let e = b.get("k").unwrap_err().to_string();
    assert!(e.contains("InvalidArgument") && e.contains("(the token)") && !e.contains("ya29"), "{e}");
    m.end((403, "AccessDenied"));
    assert!(b.get("k").is_err());
    assert_eq!((m.asked(), g.said(400) - said.0, g.said(403) - said.1), (asked, 1, 1));
    // Never good: two tries, and then an error.
    m.says(Says::Text("HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\n\r\n{\"access_token\":\"ya29.secret-bad\",\"expires_in\":3600}".into()));
    m.end((401, "InvalidAuthentication"));
    let said = g.said(401);
    let e = b.get("k").unwrap_err().to_string();
    assert!(e.contains("HTTP 401") && !e.contains("ya29"), "{e}");
    assert_eq!(g.said(401) - said, 2);
    // A process that's started now has none of it.
    let env = std::process::Command::new("env").output().unwrap();
    assert!(!String::from_utf8_lossy(&env.stdout).contains("ya29.secret"));
}

/// The server alone, to run other tests on: the ones that take a bucket from
/// the environment (`COMBD_S3`), with `COMBD_TEST_GOOGLE=1` to speak to it
/// as Google. An object takes one write a second, as Google's limit says.
/// `COMBD_GCS_PORT=29100 cargo test --release -- --ignored serve_google`
#[test]
#[ignore]
fn serve_google() {
    let port = std::env::var("COMBD_GCS_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(29100);
    let g = Google::start(port, Wrong::Nothing, Duration::from_secs(1));
    // Its tokens last 5 minutes, so the ones that use them ask often.
    let m = Meta::start(port + 1, 300);
    let _ = g.meta.set(m.clone());
    eprintln!("COMBD_S3=http://127.0.0.1:{} COMBD_S3_KEY=host COMBD_TEST_METADATA={} COMBD_TEST_GOOGLE=1", g.port, m.at);
    eprintln!("COMBD_S3=http://127.0.0.1:{} COMBD_S3_KEY={KEY} COMBD_S3_SECRET=\"{SECRET}\" COMBD_TEST_GOOGLE=1", g.port);
    loop {
        std::thread::sleep(Duration::from_secs(60));
        eprintln!("{:?}, tokens asked for: {}", g.state.lock().unwrap().said, m.asked());
    }
}

/// What only Google itself can show (plan.md, "A fleet's bucket on Google
/// Cloud Storage"). It writes a few keys under `_combd/`, and removes them.
/// `COMBD_S3=https://storage.googleapis.com COMBD_S3_BUCKET=... COMBD_S3_KEY=...
/// COMBD_S3_SECRET=... cargo test --release -- --ignored googles_own --nocapture`
#[test]
#[ignore]
fn googles_own_bucket_does_what_its_documents_say() {
    let b = S3::from_env().expect("set COMBD_S3, COMBD_S3_BUCKET, COMBD_S3_KEY, and COMBD_S3_SECRET");
    assert!(b.google, "{} isn't Google's", b.host);
    let t = Instant::now();
    b.check().unwrap();
    eprintln!("the storage test: passed in {:?}", t.elapsed());
    // A write says its generation, a read says the same, and it's new for
    // the same bytes.
    let k = format!("_combd/real/{} é+", crate::host::now_ms());
    let one = b.put(&k, b"same", &Cond::IfAbsent).unwrap().unwrap();
    assert_eq!(b.get(&k).unwrap().unwrap(), (b"same".to_vec(), one.clone()));
    std::thread::sleep(Duration::from_secs(2));
    let two = b.put(&k, b"same", &Cond::IfMatch(one.clone())).unwrap().unwrap();
    assert_ne!(one, two);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(b.put(&k, b"late", &Cond::IfMatch(one)).unwrap(), Err(()), "an old generation");
    let (_, at) = b.get_modified(&k).unwrap().unwrap();
    eprintln!("Google's clock is {} s from ours", at.expect("Last-Modified").abs_diff(crate::host::now_ms() as u64 / 1000));
    // As fast as it goes, to one object: each lands or is an error, and what
    // was told is what's there.
    let (t, mut tag, mut lost) = (Instant::now(), two, 0);
    for i in 0..20 {
        match b.put(&k, format!("{i}").as_bytes(), &Cond::IfMatch(tag.clone())) {
            Ok(Ok(g)) => tag = g,
            Ok(Err(())) => panic!("write {i}: a certain no, with nobody else writing"),
            Err(e) => {
                lost += 1;
                eprintln!("write {i}: {e}");
                std::thread::sleep(Duration::from_secs(2));
                tag = b.get(&k).unwrap().unwrap().1;
            }
        }
    }
    eprintln!("20 writes to one object: {:?}, {lost} not told", t.elapsed());
    // Gone from a read and a list as soon as it's deleted, and twice is fine.
    assert_eq!(b.list(&k).unwrap(), [k.clone()]);
    b.delete(&k).unwrap();
    b.delete(&k).unwrap();
    assert!(b.get(&k).unwrap().is_none() && b.list(&k).unwrap().is_empty());
    // Past a page of Google's.
    let each = |f: &(dyn Fn(usize) + Sync)| std::thread::scope(|sc| (0..10).for_each(|n| drop(sc.spawn(move || (0..1005).filter(|i| i % 10 == n).for_each(f)))));
    let page = format!("{k}/page/");
    each(&|i| drop(b.put(&format!("{page}{i:04}"), b"x", &Cond::Any).unwrap()));
    let keys = b.list(&page).unwrap();
    assert!(keys.len() == 1005 && keys.is_sorted(), "{}", keys.len());
    each(&|i| b.delete(&keys[i]).unwrap());
    // Another secret is refused, and reads as an error, never as "not there".
    // (With the machine's credentials there is none.)
    assert!(b.lent.is_some() || S3 { secret: "nope".into(), ..b.clone() }.get(&k).is_err());
}

/// On a machine of Google's, with `COMBD_S3_KEY=host`: a call every 5 seconds
/// for `COMBD_MINUTES` (70, past the first token's end), and none fails.
#[test]
#[ignore = "needs a machine on Google, for over an hour"]
fn on_googles_machine_the_bucket_outlives_a_token() {
    let b = S3::from_env().expect("set COMBD_S3, COMBD_S3_BUCKET, and COMBD_S3_KEY=host");
    let lent = b.lent.clone().expect("COMBD_S3_KEY=host");
    let minutes = std::env::var("COMBD_MINUTES").map_or(70, |m| m.parse().unwrap());
    let (t, k) = (Instant::now(), format!("_combd/real/{}", crate::host::now_ms()));
    let mut tag = b.put(&k, b"0", &Cond::IfAbsent).unwrap().unwrap();
    // (Never the tokens themselves, only that there's another.)
    let (mut first, mut n, mut others) = (lent.now(), 0, 0);
    while t.elapsed() < Duration::from_secs(60 * minutes) {
        n += 1;
        std::thread::sleep(Duration::from_secs(5));
        tag = b.put(&k, n.to_string().as_bytes(), &Cond::IfMatch(tag)).unwrap_or_else(|e| panic!("after {:?}: {e}", t.elapsed())).expect("nobody else writes");
        assert_eq!(b.get(&k).unwrap().unwrap(), (n.to_string().into_bytes(), tag.clone()));
        if lent.now() != first {
            (first, others) = (lent.now(), others + 1);
            println!("another token after {:?}", t.elapsed());
        }
    }
    b.delete(&k).unwrap();
    println!("{n} writes and reads in {:?}, with {others} tokens after the first", t.elapsed());
    assert!(minutes < 65 || others > 0, "the first token never ended: this shows nothing");
}
