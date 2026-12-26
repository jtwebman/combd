//! Google Pub/Sub, as a source reads it (`source.rs`): pull, over REST.
//!
//! - **A message is held** from when it comes until it's acknowledged: its
//!   deadline is moved `HOLD` on before anything is done with it, and again
//!   and again after (`renew`). So how long the consumer takes doesn't matter,
//!   and what a dead node held comes again within `HOLD`.
//! - **One pull waits at Google** while the rest goes on: what's done is
//!   acknowledged, and what's held stays held, on requests of their own.
//! - **In order**: of the messages with one ordering key, one is at work at a
//!   time (`Feed::next`). When one fails, those behind it are given back with
//!   it, and Google sends them all again, in order. When Google sends one
//!   again by itself, those after it are done again too (`take`).
//!
//! **Where it goes** is fixed: Google's two hosts below, over HTTPS, at
//! addresses on the internet, with no redirect. The key is the app's, a
//! service account's, and what it says of where tokens come from
//! (`token_uri`) is never read. Neither it nor the token it's traded for is in
//! an error, a log, or a `Debug`.

use super::{backoff, Feed, Item, GRACE, MAX_PER_APP, WAIT};
use crate::fetch::{Fetcher, Held, Limits, List, Said};
use crate::redis::Val;
use crate::stream::End;
use aws_lc_rs::{rand::SystemRandom, rsa::KeyPair, signature};
use rustls::pki_types::{pem::PemObject, PrivatePkcs8KeyDer};
use serde::Deserialize;
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TOKEN: &str = "https://oauth2.googleapis.com/token";
const API: &str = "https://pubsub.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/pubsub";

/// How long a message is held for, each time. (Google takes up to 10 minutes.
/// This is also how long a dead node's messages stay away.)
const HOLD: Duration = Duration::from_secs(30);
const RENEW: Duration = Duration::from_secs(10);
/// When a message whose call failed may come again.
const AGAIN: Duration = Duration::from_secs(10);
/// Google holds a pull with nothing to give for a while, and then answers
/// with nothing. Longer than this, and nobody is there.
const PULL: Duration = Duration::from_secs(120);
/// Pulling this long without a word, it's connected: a refusal comes at once.
const TAKEN: Duration = Duration::from_secs(10);
/// Any other request.
const ASK: Duration = Duration::from_secs(10);
/// The biggest answer: Google's are 10 MB at most, before base64.
const MAX_ANSWER: usize = 20 << 20;
/// Bigger than this, and an answer waits its turn: so many at once on a node.
const SMALL: usize = 1 << 20;
const BIG_AT_ONCE: usize = 4;
/// Messages in one pull.
const AT_ONCE: usize = 100;

/// A subscription, and the key that opens it.
#[derive(Clone, PartialEq)]
pub struct Sub {
    pub name: String,
    pub key: String,
}

impl std::fmt::Debug for Sub {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// The sources' own, so that pulls that wait take nothing from what the apps
/// may fetch. (Each source is an "app" of its own here.)
static FETCH: LazyLock<Arc<Fetcher>> = LazyLock::new(|| {
    let owner = if cfg!(test) { "127.0.0.0/8" } else { "" };
    Arc::new(Fetcher::new(owner, Limits { per_app: MAX_PER_APP, per_node: usize::MAX, rate: 0, bytes: usize::MAX, pq: crate::tls::pq().fetch, ..Limits::default() }))
});

/// All it may reach.
const HOSTS: [&str; 2] = ["oauth2.googleapis.com", "pubsub.googleapis.com"];
static GOOGLE: LazyLock<Arc<List>> = LazyLock::new(|| Arc::new(List::of(&[&HOSTS[..], if cfg!(test) { &["127.0.0.0/8"] } else { &[] }].concat())));

/// (test) A server that stands in for Google, for a project of the test's.
#[cfg(test)]
pub static STANDS_IN: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Where tokens come from, and the subscription's own address.
fn places(sub: &str) -> (String, String) {
    #[cfg(test)]
    if let Some(at) = STANDS_IN.lock().unwrap().get(sub.split('/').nth(1).unwrap_or("")) {
        return (format!("{at}/token"), format!("{at}/v1/{sub}"));
    }
    (TOKEN.into(), format!("{API}/v1/{sub}"))
}

// ---- The key ----

struct Key {
    email: String,
    id: Option<String>,
    pair: KeyPair,
}

impl Key {
    /// The file Google gives for a service account. The error never has any
    /// of it.
    fn read(text: &str) -> Result<Key, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(rename = "type")]
            kind: String,
            client_email: String,
            private_key: String,
            private_key_id: Option<String>,
        }
        let not = |what: &str| format!("its key isn't a service account's: {what}");
        let f: File = serde_json::from_str(text).map_err(|_| not("want the JSON file that Google gives for one, as it is"))?;
        if f.kind != "service_account" {
            return Err(not("its \"type\" says something else"));
        }
        let der = PrivatePkcs8KeyDer::from_pem_slice(f.private_key.as_bytes()).map_err(|_| not("its private_key can't be read"))?;
        let pair = KeyPair::from_pkcs8(der.secret_pkcs8_der()).map_err(|_| not("its private_key isn't an RSA key that can be used"))?;
        Ok(Key { email: f.client_email, id: f.private_key_id, pair })
    }

    /// What's traded for a token: signed, and good for an hour.
    fn jwt(&self, now: u64) -> Result<String, String> {
        // (A little earlier, for a clock that's ahead of Google's.)
        let now = now.saturating_sub(10);
        let mut head = json!({ "alg": "RS256", "typ": "JWT" });
        if let Some(id) = &self.id {
            head["kid"] = id.as_str().into();
        }
        let claims = json!({ "iss": self.email, "scope": SCOPE, "aud": TOKEN, "iat": now, "exp": now + 3600 });
        let text = format!("{}.{}", url64(head.to_string().as_bytes()), url64(claims.to_string().as_bytes()));
        let mut sig = vec![0; self.pair.public_modulus_len()];
        self.pair.sign(&signature::RSA_PKCS1_SHA256, &SystemRandom::new(), text.as_bytes(), &mut sig).map_err(|_| "its key can't sign")?;
        Ok(format!("{text}.{}", url64(&sig)))
    }
}

fn url64(b: &[u8]) -> String {
    crate::ws::base64(b).trim_end_matches('=').replace('+', "-").replace('/', "_")
}

// ---- A request ----

/// Why there's no good answer. `status` 0: there's none at all, or `TOO_BIG`.
#[derive(Debug)]
struct Bad {
    status: u16,
    why: String,
}

const TOO_BIG: u16 = 1;

#[derive(Default)]
struct Got {
    head: Vec<u8>,
    body: Vec<u8>,
    end: Option<End>,
}

/// One on its way. Dropped, it stops.
struct Call {
    held: Option<Held>,
    got: Arc<Mutex<Got>>,
    /// What of the body Google may send more after.
    read: usize,
    big: Option<Big>,
    /// What was sent and is nobody's business, should Google say it back.
    secret: String,
}

/// One of the places for a big answer.
struct Big;
static BIG: AtomicUsize = AtomicUsize::new(0);

impl Big {
    fn new() -> Option<Big> {
        BIG.try_update(Relaxed, Relaxed, |n| (n < BIG_AT_ONCE).then_some(n + 1)).ok().map(|_| Big)
    }
}

impl Drop for Big {
    fn drop(&mut self) {
        BIG.fetch_sub(1, Relaxed);
    }
}

impl Call {
    fn new(feed: &Arc<Feed>, source: &str, url: &str, headers: Json, body: &str, wait: Duration, secret: &str) -> Call {
        let ask = json!({ "method": "POST", "url": url, "headers": headers, "timeout_ms": wait.as_millis() as u64, "connect_timeout_ms": ASK.as_millis() as u64, "redirects": 0 });
        let got = Arc::new(Mutex::new(Got::default()));
        let (theirs, feed) = (got.clone(), feed.clone());
        let held = FETCH.stream(source, GOOGLE.clone(), format!("{ask}\n{body}").into_bytes(), wait, move |said| {
            let mut g = theirs.lock().unwrap();
            match said {
                Said::Head(h) => g.head = h,
                Said::Bytes(b) => g.body.extend(b),
                Said::End(e) => g.end = Some(e),
                Said::Room(_) => return,
            }
            drop(g);
            feed.poke();
        });
        Call { held, got, read: 0, big: None, secret: secret.into() }
    }

    /// Its answer, once that's all here.
    fn done(&mut self) -> Option<Result<Vec<u8>, Bad>> {
        let none = |why: String| Some(Err(Bad { status: 0, why }));
        let mut g = self.got.lock().unwrap();
        if g.body.len() > MAX_ANSWER {
            return Some(Err(Bad { status: TOO_BIG, why: format!("Google's answer is over {} MB", MAX_ANSWER >> 20) }));
        }
        let Some(end) = g.end else {
            if g.body.len() > SMALL && self.big.is_none() {
                self.big = Big::new();
                if self.big.is_none() {
                    return None;
                }
            }
            if let (Some(h), true) = (&self.held, g.body.len() > self.read) {
                let _ = h.more(g.body.len() - self.read);
                self.read = g.body.len();
            }
            return None;
        };
        let head: Json = serde_json::from_slice(&g.head).unwrap_or_default();
        if let Some(e) = head["error"].as_str() {
            return none(e.into());
        }
        if end == End::Cut {
            return none("Google's answer was cut off".into());
        }
        let status = head["status"].as_u64().unwrap_or(0) as u16;
        Some(if status == 200 { Ok(std::mem::take(&mut g.body)) } else { Err(Bad { status, why: words(status, &g.body).replace(&self.secret, "...") }) })
    }

    /// Wait for it, for `ASK` at the longest.
    fn wait(mut self, feed: &Feed) -> Result<Vec<u8>, Bad> {
        let by = Instant::now() + ASK;
        loop {
            if let Some(r) = self.done() {
                return r;
            }
            if Instant::now() >= by {
                return Err(Bad { status: 0, why: "Google took too long to answer".into() });
            }
            feed.doze(WAIT / 4);
        }
    }
}

/// What Google says is wrong.
fn words(status: u16, body: &[u8]) -> String {
    let v: Json = serde_json::from_slice(body).unwrap_or_default();
    let text = |v: &Json| v.as_str().map(|s| format!(": {s}")).unwrap_or_default();
    // Pub/Sub's `{"error": {"message"}}`, and the tokens' `{"error": "...",
    // "error_description"}`.
    format!("Google says {status}{}{}{}", text(&v["error"]), text(&v["error"]["message"]), text(&v["error_description"]))
}

// ---- The reader ----

/// A message we hold.
struct Mark {
    /// What it's acknowledged by: the last time it came.
    ack: String,
    key: Option<String>,
    /// When Google got it, with no `Z`: as text, an earlier one is less.
    published: String,
}

struct Google<'a> {
    feed: &'a Arc<Feed>,
    /// Whose requests these are, for `FETCH`.
    source: &'a str,
    key: Key,
    from: String,
    at: String,
    token: Option<(String, Instant)>,
    marks: HashMap<String, Mark>,
}

pub fn read(feed: &Arc<Feed>, source: &str, sub: &Sub, let_go: &AtomicBool) -> Result<(), String> {
    let (from, at) = places(&sub.name);
    let mut g = Google { feed, source, key: Key::read(&sub.key)?, from, at, token: None, marks: HashMap::new() };
    let mut pull: Option<(Call, Instant)> = None;
    let (mut fails, mut next) = (0, Instant::now());
    // How many to pull: fewer after an answer that was too big.
    let mut most = AT_ONCE;
    // Done, and given up on: Google is still to hear.
    let (mut acks, mut lost) = (vec![], vec![]);
    // What's held is said again by then, and nothing before this.
    let (mut renew, mut soon) = (Instant::now(), Instant::now());
    // Told to stop, it waits for the calls at work, to acknowledge them.
    let mut leave: Option<Instant> = None;
    loop {
        let t = feed.held(let_go);
        acks.extend(t.acks);
        lost.extend(t.lost);
        let now = Instant::now();
        // A pull that waits would get what's given back: it goes first.
        if t.over && pull.take().is_some() {
            soon = soon.max(now + WAIT / 4);
        }
        if now >= soon {
            let r = g.settle(&mut acks, &mut lost, t.over, t.out).and_then(|()| {
                if now >= renew {
                    g.hold()?;
                    renew = now + RENEW;
                }
                Ok(())
            });
            if let Err(e) = r {
                feed.trouble(e.why);
                soon = now + WAIT;
            }
        }
        if t.over {
            let by = *leave.get_or_insert_with(|| now + feed.cfg.timeout + GRACE);
            if t.out == 0 && acks.is_empty() && lost.is_empty() || now >= by {
                return Ok(());
            }
            feed.doze(WAIT / 4);
            continue;
        }
        leave = None;
        let got = match &mut pull {
            Some((call, since)) => {
                if since.elapsed() >= TAKEN {
                    feed.up();
                }
                call.done().map(|r| (r, since.elapsed()))
            }
            None => {
                let room = feed.cfg.at_once.saturating_sub(g.marks.len()).min(most);
                if t.may && room > 0 && now >= next {
                    match g.ask("pull", &json!({ "maxMessages": room }), PULL) {
                        Ok(call) => pull = Some((call, now)),
                        Err(e) => {
                            feed.trouble(e.why);
                            next = now + backoff(fails);
                            fails += 1;
                        }
                    }
                }
                None
            }
        };
        let Some((r, took)) = got else {
            feed.doze(WAIT / 4);
            continue;
        };
        pull = None;
        match r.and_then(|b| g.take(&b, &mut acks, &mut lost)) {
            Ok(n) => {
                feed.up();
                (fails, most) = (0, (most * 2).min(AT_ONCE));
                // (Nothing isn't "nothing left", so it asks again. Not without
                // end, of a server that answers so at once.)
                if n == 0 && took < WAIT {
                    next = now + WAIT / 2;
                }
            }
            // The token is good no more: a new one, and at once.
            Err(Bad { status: 401, .. }) if g.token.take().is_some() && fails == 0 => fails = 1,
            Err(e) => {
                most = if e.status == TOO_BIG { 1 } else { most };
                feed.trouble(e.why);
                next = now + backoff(fails);
                fails += 1;
            }
        }
    }
}

impl Google<'_> {
    /// A token, which is good for an hour.
    fn token(&mut self) -> Result<String, Bad> {
        if let Some((t, _)) = self.token.as_ref().filter(|(_, until)| Instant::now() < *until) {
            return Ok(t.clone());
        }
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: Option<u64>,
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let jwt = self.key.jwt(now).map_err(|why| Bad { status: 0, why })?;
        let form = format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={jwt}");
        let call = Call::new(self.feed, self.source, &self.from, json!([["content-type", "application/x-www-form-urlencoded"]]), &form, ASK, &jwt);
        let b = call.wait(self.feed).map_err(|e| Bad { why: format!("no token for its key: {}", e.why), ..e })?;
        let t: Token = serde_json::from_slice(&b).map_err(|_| Bad { status: 0, why: "no token for its key: Google's answer has none".into() })?;
        let lasts = t.expires_in.unwrap_or(3600).clamp(60, 3600) - 30;
        self.token = Some((t.access_token.clone(), Instant::now() + Duration::from_secs(lasts)));
        Ok(t.access_token)
    }

    fn ask(&mut self, what: &str, body: &Json, wait: Duration) -> Result<Call, Bad> {
        let token = self.token()?;
        let headers = json!([["authorization", format!("Bearer {token}")], ["content-type", "application/json"]]);
        Ok(Call::new(self.feed, self.source, &format!("{}:{what}", self.at), headers, &body.to_string(), wait, &token))
    }

    /// Say `what` of these. The ones that Google says are ours no more: a
    /// subscription that delivers exactly once refuses them, and with them
    /// the whole request, so it's then one at a time.
    fn say(&mut self, what: &str, acks: &[String], more: Json) -> Result<Vec<String>, Bad> {
        if acks.is_empty() {
            return Ok(vec![]);
        }
        let mut body = more;
        body["ackIds"] = acks.into();
        let mut again = true;
        loop {
            let call = self.ask(what, &body, ASK)?;
            return match call.wait(self.feed) {
                Ok(_) => Ok(vec![]),
                Err(Bad { status: 401, .. }) if again => {
                    (self.token, again) = (None, false);
                    continue;
                }
                Err(Bad { status: 400, .. }) if acks.len() == 1 => Ok(acks.into()),
                Err(Bad { status: 400, .. }) => {
                    let mut gone = vec![];
                    for a in acks {
                        gone.extend(self.say(what, std::slice::from_ref(a), body.clone())?);
                    }
                    Ok(gone)
                }
                Err(e) => Err(e),
            };
        }
    }

    fn acks_of(&self, ids: &[String]) -> Vec<String> {
        ids.iter().filter_map(|id| self.marks.get(id)).map(|m| m.ack.clone()).collect()
    }

    /// Acknowledge what's done, and give back what isn't. One that can't be
    /// told stays held, and is told later.
    fn settle(&mut self, acks: &mut Vec<String>, lost: &mut Vec<String>, over: bool, out: usize) -> Result<(), Bad> {
        // (One Google won't hear of any more comes again: it has the same id.)
        self.say("acknowledge", &self.acks_of(acks), json!({}))?;
        acks.drain(..).for_each(|id| drop(self.marks.remove(&id)));
        // Leaving, all of it may go to another reader at once. But not what's
        // behind one that's still at work here.
        let marks = &self.marks;
        let (now, later) = std::mem::take(lost).into_iter().partition::<Vec<_>, _>(|id| !over || out == 0 || marks.get(id).is_none_or(|m| m.key.is_none()));
        *lost = [&now[..], &later].concat();
        self.say("modifyAckDeadline", &self.acks_of(&now), json!({ "ackDeadlineSeconds": if over { 0 } else { AGAIN.as_secs() } }))?;
        now.iter().for_each(|id| drop(self.marks.remove(id)));
        *lost = later;
        Ok(())
    }

    /// Hold all we have for a while longer.
    fn hold(&mut self) -> Result<(), Bad> {
        let acks: Vec<String> = self.marks.values().map(|m| m.ack.clone()).collect();
        let gone: BTreeSet<String> = self.say("modifyAckDeadline", &acks, json!({ "ackDeadlineSeconds": HOLD.as_secs() }))?.into_iter().collect();
        // Those come again: if one still waits here, it's not done twice.
        let gone: Vec<(String, Option<String>)> = self.marks.iter().filter(|(_, m)| gone.contains(&m.ack)).map(|(id, m)| (id.clone(), m.key.clone())).collect();
        for (id, key) in gone {
            self.forget(&id, key.as_deref());
        }
        Ok(())
    }

    /// `id` comes again, and with it all that has its key: what waits of
    /// those doesn't any more.
    fn forget(&mut self, id: &str, key: Option<&str>) {
        for id in self.feed.unwait(id, key) {
            self.marks.remove(&id);
        }
    }

    /// Take in what a pull gave: how many that was.
    ///
    /// Google gives a key's messages again from the first that isn't done, so
    /// what it gives now counts, and not what was here. Only what's done
    /// already, or at work, at the start of them isn't done again. After those
    /// all are, whatever became of them here: or the consumer would see an old
    /// one last.
    fn take(&mut self, answer: &[u8], acks: &mut Vec<String>, lost: &mut Vec<String>) -> Result<usize, Bad> {
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default)]
        struct Pulled {
            received_messages: Vec<Received>,
        }
        let all: Pulled = serde_json::from_slice(answer).map_err(|_| Bad { status: 0, why: "Google's answer to a pull can't be read".into() })?;
        let mut all = all.received_messages;
        all.retain(|m| !m.ack_id.is_empty() && !m.message.message_id.is_empty());
        let n = all.len();
        // Ours for a while, before anything is done with them. (If that can't
        // be said, they come again.)
        let ids: Vec<String> = all.iter().map(|m| m.ack_id.clone()).collect();
        let gone = self.say("modifyAckDeadline", &ids, json!({ "ackDeadlineSeconds": HOLD.as_secs() }))?;
        let all: Vec<_> = all
            .into_iter()
            .filter_map(|m| {
                let key = m.message.ordering_key.clone().filter(|k| !k.is_empty());
                let (id, mark) = (m.message.message_id.clone(), Mark { ack: m.ack_id.clone(), key, published: m.message.publish_time.trim_end_matches('Z').into() });
                // The first of these that isn't too big.
                Some((id, mark, m.bodies().into_iter().find_map(|b| self.feed.cfg.call(b))?))
            })
            .collect();
        let ids: BTreeSet<String> = all.iter().map(|a| a.0.clone()).collect();
        let feed = self.feed;
        // No call begins or ends until all of them are in. What ended while
        // Google was asked counts too.
        let mut st = feed.st();
        acks.append(&mut st.acks);
        lost.append(&mut st.lost);
        // The keys so far, those with one to be done, and those with one
        // that's ours no more.
        let (mut seen, mut again, mut broken) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut behind = vec![];
        for (id, mark, call) in all {
            let ours = !gone.contains(&mark.ack);
            if let Some(k) = &mark.key {
                if seen.insert(k.clone()) {
                    // Of what waits here, these take their own place, and
                    // what's older keeps it. (A subscription without order
                    // gives more of a key while some of it still waits.)
                    let marks = &self.marks;
                    let new = |e: &String| ids.contains(e) || marks.get(e).is_none_or(|m| m.published >= mark.published);
                    let moved = st.pull(|i| i.key.as_ref() == Some(k) && i.entry.as_ref().is_some_and(new));
                    behind.extend(moved.into_iter().filter(|i| i.entry.as_ref().is_some_and(|e| {
                        let again = ids.contains(e);
                        if again {
                            self.marks.remove(e);
                        }
                        !again
                    })));
                }
                // It comes again, and with it those behind it.
                if !ours {
                    broken.insert(k.clone());
                }
                if broken.contains(k) {
                    continue;
                }
                let first = !again.contains(k);
                if !(first && acks.contains(&id)) {
                    again.insert(k.clone());
                    let at_work = st.out.values_mut().find(|o| o.entry.as_ref() == Some(&id));
                    if !(first && at_work.is_some()) {
                        // What comes of the call at work is nothing now.
                        if let Some(o) = at_work {
                            o.entry = None;
                        }
                        acks.retain(|a| *a != id);
                        lost.retain(|l| *l != id);
                        self.marks.remove(&id);
                    }
                }
            } else if !ours {
                continue;
            }
            // Here already (at work, say): the same message, come again.
            let key = mark.key.clone();
            if self.marks.insert(id.clone(), mark).is_none() {
                st.bytes += call.len();
                st.waiting.push_back(Item { entry: Some(id), key, call });
            }
        }
        for i in behind {
            if i.key.as_ref().is_some_and(|k| broken.contains(k)) {
                i.entry.iter().for_each(|id| drop(self.marks.remove(id)));
            } else {
                st.bytes += i.call.len();
                st.waiting.push_back(i);
            }
        }
        feed.tell(st);
        Ok(n)
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Received {
    ack_id: String,
    message: Message,
    delivery_attempt: u64,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Message {
    data: String,
    attributes: BTreeMap<String, String>,
    message_id: String,
    publish_time: String,
    ordering_key: Option<String>,
}

impl Received {
    /// What the consumer gets; and if that's too big, and if that is.
    fn bodies(self) -> [Json; 3] {
        let m = self.message;
        let mut least = json!({ "id": m.message_id, "published": m.publish_time, "too_big": true });
        if let Some(k) = m.ordering_key.filter(|k| !k.is_empty()) {
            least["ordering_key"] = k.into();
        }
        // 0 is Google's word for "not counted".
        if self.delivery_attempt > 0 {
            least["attempts"] = self.delivery_attempt.into();
        }
        let mut less = least.clone();
        less["attributes"] = json!(m.attributes);
        let mut all = less.clone();
        all.as_object_mut().unwrap().remove("too_big");
        all["message"] = crate::ws::unbase64(&m.data).map_or(Json::Null, |b| Val::Bytes(b).json());
        [all, less, least]
    }
}

#[cfg(test)]
#[path = "tests/pubsub.rs"]
pub mod tests;
