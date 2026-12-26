//! A small server that does what Google's documents say Cloud Storage's XML
//! API does, for the tests: its signature, generations, conditions on writes
//! by generation only, a 429 for writes to one object that come too fast,
//! and answers that get lost. It isn't Google: what only a real bucket can
//! show is listed in plan.md.
//!
//! The pages: request-preconditions, authentication/signatures,
//! authentication/canonical-requests, quotas, and xml-api/reference-status,
//! under <https://docs.cloud.google.com/storage/docs/>.

use crate::s3::{enc, Cond, S3};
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
        let g = Arc::new(Google { port: l.local_addr().unwrap().port(), state: Mutex::new(State { generation: 1_766_700_000_000_000, ..Default::default() }), wrong, every });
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
        S3 { host: format!("127.0.0.1:{}", self.port), tls: false, pool: Default::default(), bucket: "b".into(), key: KEY.into(), secret: SECRET.into(), region: "us-east-1".into(), google: true }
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
        if let Err(why) = signed(method, target, hs, &body) {
            return no(403, &why);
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

/// The server alone, to run other tests on: the ones that take a bucket from
/// the environment (`COMBD_S3`), with `COMBD_TEST_GOOGLE=1` to speak to it
/// as Google. An object takes one write a second, as Google's limit says.
/// `COMBD_GCS_PORT=29100 cargo test --release -- --ignored serve_google`
#[test]
#[ignore]
fn serve_google() {
    let port = std::env::var("COMBD_GCS_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(29100);
    let g = Google::start(port, Wrong::Nothing, Duration::from_secs(1));
    eprintln!("COMBD_S3=http://127.0.0.1:{} COMBD_S3_KEY={KEY} COMBD_S3_SECRET=\"{SECRET}\" COMBD_TEST_GOOGLE=1", g.port);
    loop {
        std::thread::sleep(Duration::from_secs(60));
        eprintln!("{:?}", g.state.lock().unwrap().said);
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
    assert!(S3 { secret: "nope".into(), ..b.clone() }.get(&k).is_err());
}
