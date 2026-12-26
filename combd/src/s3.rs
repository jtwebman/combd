//! A small S3 client: just what D2 needs. Get, put with conditions
//! (`If-None-Match: *`, `If-Match: <etag>`), list, and make a bucket, signed
//! with SigV4, over HTTP/1.1, or HTTPS for a bucket like S3 or R2
//! (`COMBD_S3=https://...`, checked against Mozilla's root certificates).
//!
//! Google Cloud Storage takes the same calls, with its own signature and
//! headers (`S3::google`). It documents `If-Match` and `If-None-Match` for
//! reads only, so a write's condition is on the object's generation there,
//! and the tag we keep is that number. It also slows down writes to one
//! object that come more than about once a second (429), so those are sent
//! again, and a condition that failed after such a try is never read as
//! "someone else won": our own first try may have landed. On a machine of
//! Google's it can use the machine's own credentials (`Lent`).
//!
//! Connections are kept between calls (a few, idle up to 10 s).
//!
//! `check` is the startup storage test: before a node serves, it proves the
//! bucket really honors conditional writes, including when 16 writers race.
//! SeaweedFS 3.97 passes one-at-a-time checks and fails the race (2 to 5
//! "winners" of one CAS), which would give two owners of one object.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct S3 {
    /// `host` or `host:port`, as signed.
    pub host: String,
    /// HTTPS.
    pub tls: bool,
    /// Connections kept open, shared by every copy of this client.
    pub(crate) pool: std::sync::Arc<std::sync::Mutex<Vec<Conn>>>,
    pub bucket: String,
    pub key: String,
    pub secret: String,
    pub region: String,
    /// It's Google Cloud Storage (by its host's name).
    pub google: bool,
    /// The machine's own credentials, in place of a key.
    pub lent: Option<std::sync::Arc<Lent>>,
}

/// The credentials of the machine that the node is on, `COMBD_S3_KEY=host`:
/// a token for its service account, from Google's metadata server, which
/// lasts about an hour. It's kept here, in the memory of the process that has
/// the bucket's keys otherwise, and goes nowhere but to the bucket, over TLS.
///
/// ponytail: Google's IPv4 address only. A machine with only IPv6 has
/// fd20:ce::254.
pub struct Lent {
    /// Always `METADATA`, but in the tests.
    at: std::net::SocketAddr,
    /// The token, and when it ends, by the steady clock.
    token: std::sync::Mutex<Option<(String, Instant)>>,
    /// Held by whoever asks for the next one. When that last was, and what
    /// went wrong, if it did.
    asked: std::sync::Mutex<Option<(Instant, Option<String>)>>,
}

const METADATA: std::net::SocketAddr = std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)), 80);
/// Ask for the next token when the one we have has less than this left. The
/// metadata server gives the same one out until 5 minutes before its end, and
/// GKE's until 3:45, so asking sooner brings nothing.
const TOKEN_LEFT: Duration = Duration::from_secs(225);
/// All the time that asking may take. Calls wait for it if there's no token.
const TOKEN_ASK: Duration = Duration::from_secs(3);
/// Not asked for again sooner than this while the old one is good.
const TOKEN_AGAIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

impl Lent {
    fn new(at: std::net::SocketAddr) -> std::sync::Arc<Lent> {
        std::sync::Arc::new(Lent { at, token: Default::default(), asked: Default::default() })
    }

    #[cfg(test)]
    pub fn from(at: std::net::SocketAddr) -> std::sync::Arc<Lent> {
        Lent::new(at)
    }

    /// The token it has.
    #[cfg(test)]
    pub fn now(&self) -> Option<String> {
        self.have(Duration::ZERO)
    }

    /// The token, unless it has no more than `left`.
    fn have(&self, left: Duration) -> Option<String> {
        let t = self.token.lock().unwrap();
        t.as_ref().filter(|(_, ends)| *ends > Instant::now() + left).map(|(t, _)| t.clone())
    }

    /// A token to use now. One caller asks for the next, and the others go on
    /// with the old one until its end.
    fn token(&self) -> Io<String> {
        if let Some(t) = self.have(TOKEN_LEFT) {
            return Ok(t);
        }
        let mut asked = match (self.asked.try_lock(), self.have(Duration::ZERO)) {
            (Ok(a), _) => a,
            (Err(_), Some(t)) => return Ok(t),
            (Err(_), None) => self.asked.lock().unwrap(),
        };
        // Someone else may have got it while we waited.
        if let Some(t) = self.have(TOKEN_LEFT) {
            return Ok(t);
        }
        // Not again at once: a metadata server that's down would hold up
        // every call, one after another.
        let old = self.have(Duration::ZERO);
        match (&old, &*asked) {
            (Some(t), Some((at, _))) if at.elapsed() < TOKEN_AGAIN => return Ok(t.clone()),
            (None, Some((at, Some(why)))) if at.elapsed() < Duration::from_secs(1) => return Err(std::io::Error::other(why.clone())),
            _ => {}
        }
        // Its life counts from before we asked.
        let now = Instant::now();
        let got = self.ask().map_err(|e| format!("no credentials from this machine's metadata server, {}: {e}", self.at));
        *asked = Some((Instant::now(), got.as_ref().err().cloned()));
        match got {
            Ok((t, life)) => {
                *self.token.lock().unwrap() = Some((t.clone(), now + life));
                Ok(t)
            }
            Err(e) => old.ok_or_else(|| std::io::Error::other(e)),
        }
    }

    /// The bucket didn't take `t`: another one.
    fn instead_of(&self, t: &str) -> Io<String> {
        let mut have = self.token.lock().unwrap();
        if have.as_ref().is_some_and(|(h, _)| h == t) {
            *have = None;
        }
        drop(have);
        self.token()
    }

    fn ask(&self) -> Result<(String, Duration), String> {
        let until = Instant::now() + TOKEN_ASK;
        let e = |e: std::io::Error| e.to_string();
        let mut s = TcpStream::connect_timeout(&self.at, TOKEN_ASK).map_err(e)?;
        s.set_write_timeout(Some(TOKEN_ASK)).map_err(e)?;
        s.write_all(b"GET /computeMetadata/v1/instance/service-accounts/default/token HTTP/1.1\r\nhost: metadata.google.internal\r\nmetadata-flavor: Google\r\nconnection: close\r\n\r\n").map_err(e)?;
        // All of it, or what came in time.
        let (mut all, mut buf) = (vec![], [0; 4096]);
        while all.len() < 64 << 10 {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s.set_read_timeout(Some(left)).map_err(e)?;
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => all.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        lent_token(&all)
    }
}

/// The token in the metadata server's answer, and how long it lasts. An error
/// never says what was in it.
fn lent_token(answer: &[u8]) -> Result<(String, Duration), String> {
    let text = std::str::from_utf8(answer).unwrap_or_default();
    let (head, mut body) = text.split_once("\r\n\r\n").ok_or("it didn't answer")?;
    let mut lines = head.split("\r\n");
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).unwrap_or_default();
    let heads: Vec<(String, &str)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.to_ascii_lowercase(), v.trim())).collect();
    let is = |k: &str, v: &str| heads.iter().any(|(h, x)| h == k && x.eq_ignore_ascii_case(v));
    if !is("metadata-flavor", "Google") {
        return Err("what answers there isn't Google's, so this isn't a machine of Google's".into());
    }
    match status {
        "200" => {}
        "404" => return Err("HTTP 404: this machine has no service account".into()),
        // (Its number only: what came may be anything.)
        s => return Err(format!("HTTP {}", s.parse::<u16>().unwrap_or(0))),
    }
    let mut whole = String::new();
    if is("transfer-encoding", "chunked") {
        while let Some((n, rest)) = body.split_once("\r\n") {
            let n = usize::from_str_radix(n.split(';').next().unwrap_or_default().trim(), 16).unwrap_or(0);
            let Some(part) = rest.get(..n).filter(|p| !p.is_empty()) else { break };
            whole.push_str(part);
            body = rest[n..].strip_prefix("\r\n").unwrap_or_default();
        }
        body = &whole;
    }
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| "its answer isn't whole, or isn't JSON")?;
    let t = v["access_token"].as_str().unwrap_or_default();
    // It goes in a header as it is.
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_graphic()) || !v["token_type"].as_str().unwrap_or("Bearer").eq_ignore_ascii_case("Bearer") {
        return Err("its answer has no token that can be used".into());
    }
    let life = v["expires_in"].as_u64().ok_or("it doesn't say how long its token lasts")?;
    Ok((t.into(), Duration::from_secs(life.min(24 * 3600))))
}

/// Does the node take the machine's credentials for this bucket? Only if
/// it's told to by name, so a forgotten key is never another identity.
/// `plain`: without TLS too, for the tests.
fn lends(url: &str, google: bool, key: &str, secret: &str, plain: bool) -> Result<bool, String> {
    if key != "host" {
        return Ok(false);
    }
    match (google, secret.is_empty()) {
        // Some other server's user, by that name.
        (false, false) => Ok(false),
        (false, true) => Err(format!("COMBD_S3_KEY=host takes the machine's own credentials. That's for a bucket on Google Cloud Storage, and {url} isn't. Set COMBD_S3_KEY and COMBD_S3_SECRET.")),
        (true, false) => Err("COMBD_S3_KEY=host takes the machine's own credentials, so there's no COMBD_S3_SECRET. Unset one of the two.".into()),
        // Whoever has the token has the bucket.
        (true, true) if !url.starts_with("https://") && !plain => Err(format!("COMBD_S3_KEY=host sends a token that must not be read on the way: COMBD_S3 is {url}, and has to be https://")),
        (true, true) => Ok(true),
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// A connection kept for the next call (a TCP and TLS handshake saved: two
/// round trips, a third of a far bucket's call), and since when it's idle.
pub(crate) struct Conn {
    s: Box<dyn ReadWrite + Send>,
    idle: std::time::Instant,
}

/// Kept no longer than this idle (servers close idle connections), and no
/// more than this many.
const KEEP_IDLE: Duration = Duration::from_secs(10);
const MAX_POOLED: usize = 16;
/// How long to wait to connect, and for each read and write. Longer in the
/// tests: what they check isn't these, and on a busy Mac whose connections
/// go through a filter (a VPN's, an antivirus's), one to this same machine
/// can take seconds.
const CONNECT: Duration = Duration::from_secs(if cfg!(test) { 20 } else { 2 });
const IO: Duration = Duration::from_secs(if cfg!(test) { 30 } else { 5 });

/// How long to wait before a request that Google slowed down is sent again
/// (each time twice as long, give or take half), and how many times. A
/// bucket thread waits meanwhile, so not for long.
const SLOW: Duration = Duration::from_secs(1);
const SLOW_TRIES: u32 = 3;

/// Google's condition on a write: the object's generation, or 0 for none.
const IF_GENERATION: &str = "x-goog-if-generation-match";

/// HTTPS: Mozilla's root certificates, made once.
pub fn tls_config() -> std::sync::Arc<rustls::ClientConfig> {
    static C: std::sync::OnceLock<std::sync::Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        let c = crate::tls::client(false).with_root_certificates(roots()).with_no_client_auth();
        std::sync::Arc::new(c)
    })
    .clone()
}

/// Mozilla's root certificates.
pub fn roots() -> rustls::RootCertStore {
    rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    Any,
    IfAbsent,
    /// The tag that a `get` or a `put` gave: an etag, or Google's generation.
    IfMatch(String),
}

pub struct Resp {
    pub status: u16,
    /// The etag, or on Google the generation.
    pub etag: Option<String>,
    /// It was sent before, and the answer then didn't say if it landed.
    again: bool,
    /// `Last-Modified`, in Unix seconds: the bucket's own clock.
    pub modified: Option<u64>,
    pub body: Vec<u8>,
}

type Io<T> = std::io::Result<T>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn hmac(k: &[u8], m: &str) -> Vec<u8> {
    let mut h = Hmac::<Sha256>::new_from_slice(k).unwrap();
    h.update(m.as_bytes());
    h.finalize().into_bytes().to_vec()
}

/// RFC 3986 encoding, as SigV4 wants it. `/` stays in paths.
pub(crate) fn enc(s: &str, path: bool) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            b'/' if path => o.push('/'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// `YYYYMMDD'T'HHMMSS'Z'` for now, without a date crate.
fn amz_date() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The bucket's keys, once `take_keys` has taken them from the environment.
static KEYS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// Takes the bucket's keys out of the environment, so a process combd
/// starts doesn't inherit them. (`/proc/<pid>/environ` still holds them;
/// only root can read it once `main` makes the process non-dumpable.)
/// First thing in `main`, before any other thread runs.
pub fn take_keys() {
    let take = |k: &str| {
        let v = std::env::var(k).unwrap_or_default();
        std::env::remove_var(k);
        v
    };
    let _ = KEYS.set((take("COMBD_S3_KEY"), take("COMBD_S3_SECRET")));
}

/// Google's own hosts: `storage.googleapis.com`, and its regional ones. A
/// wrong guess either way isn't unsafe: a bucket whose conditions mean
/// nothing, asked that way, is refused by the storage test.
fn is_google(host: &str) -> bool {
    host.split(':').next().unwrap_or_default().to_ascii_lowercase().ends_with(".googleapis.com")
}

/// `d`, give or take half, so that writers slowed down together don't all
/// come back together.
fn about(d: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let r = std::collections::hash_map::RandomState::new().build_hasher().finish();
    d.mul_f64(0.5 + (r % 1000) as f64 / 1000.0)
}

/// Google didn't take the token: it ended, or was taken back. (Its pages have
/// this as a 401, and as a 400 with one of three names.)
fn refused(r: &Resp) -> bool {
    r.status == 401 || r.status == 400 && ["ExpiredToken", "InvalidToken", "TokenRefreshRequired"].iter().any(|c| String::from_utf8_lossy(&r.body).contains(&format!("<Code>{c}</Code>")))
}

impl S3 {
    pub fn from_env() -> Option<S3> {
        let url = std::env::var("COMBD_S3").ok()?;
        let (key, secret) = KEYS.get().cloned().unwrap_or_else(|| (std::env::var("COMBD_S3_KEY").unwrap_or_default(), std::env::var("COMBD_S3_SECRET").unwrap_or_default()));
        let host = url.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_string();
        // (The tests can say that a server here is Google's: gcs_test.rs.)
        let google = is_google(&host) || cfg!(test) && std::env::var("COMBD_TEST_GOOGLE").is_ok();
        let lent = lends(&url, google, &key, &secret, cfg!(test)).unwrap_or_else(|e| {
            eprintln!("combd     {e}");
            std::process::exit(1);
        });
        // (And where a metadata server of their own is. Nothing in a release
        // reads this.)
        #[cfg(test)]
        let at = std::env::var("COMBD_TEST_METADATA").map_or(METADATA, |a| a.parse().unwrap());
        #[cfg(not(test))]
        let at = METADATA;
        Some(S3 {
            pool: Default::default(),
            tls: url.starts_with("https://"),
            google,
            lent: lent.then(|| Lent::new(at)),
            host,
            bucket: std::env::var("COMBD_S3_BUCKET").unwrap_or_else(|_| "combd".into()),
            key,
            secret,
            region: std::env::var("COMBD_S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
        })
    }

    /// `SLOW`, and less for the tests' own server, unless it's as slow as
    /// Google (`serve_google`).
    fn slow(&self) -> Duration {
        if cfg!(test) && !is_google(&self.host) && std::env::var("COMBD_TEST_GOOGLE").is_err() {
            Duration::from_millis(50)
        } else {
            SLOW
        }
    }

    /// One request, sent again a few times if Google says to slow down (429,
    /// or a 503, which may have landed all the same), and once with another
    /// token if it doesn't take the machine's.
    fn send(&self, method: &str, path: &str, query: &[(&str, &str)], extra: &[(&str, String)], body: &[u8]) -> Io<Resp> {
        let mut token = self.lent.as_ref().map(|l| l.token()).transpose()?;
        let mut r = self.send_once(method, path, query, extra, body, token.as_deref())?;
        let (mut slowed, mut renewed) = (0, false);
        loop {
            match (&self.lent, &token) {
                (Some(l), Some(t)) if !renewed && refused(&r) => {
                    renewed = true;
                    token = Some(l.instead_of(t)?);
                }
                _ if self.google && matches!(r.status, 429 | 503) && slowed < SLOW_TRIES => {
                    std::thread::sleep(about(self.slow() * (1 << slowed)));
                    slowed += 1;
                }
                _ => break,
            }
            r = Resp { again: true, ..self.send_once(method, path, query, extra, body, token.as_deref())? };
        }
        // An error's words go to the log.
        if let Some(t) = token.filter(|_| r.status >= 400) {
            r.body = String::from_utf8_lossy(&r.body).replace(&t, "(the token)").into_bytes();
        }
        Ok(r)
    }

    /// One request, signed, or with the machine's `token`. `path` is the
    /// object key (empty for the bucket).
    fn send_once(&self, method: &str, path: &str, query: &[(&str, &str)], extra: &[(&str, String)], body: &[u8], token: Option<&str>) -> Io<Resp> {
        // Google's signature is the same as SigV4 but for these names, and
        // the two kinds of header don't mix in one request.
        let (x, alg, prefix, service, kind) = if self.google {
            ("x-goog", "GOOG4-HMAC-SHA256", "GOOG4", "storage", "goog4_request")
        } else {
            ("x-amz", "AWS4-HMAC-SHA256", "AWS4", "s3", "aws4_request")
        };
        let date = amz_date();
        let day = &date[..8];
        let uri = if path.is_empty() { format!("/{}", self.bucket) } else { format!("/{}/{}", self.bucket, enc(path, true)) };
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (enc(k, false), enc(v, false))).collect();
        q.sort();
        let qs: String = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let payload = sha(body);
        let mut hs: Vec<(String, String)> = vec![
            ("host".into(), self.host.clone()),
            (format!("{x}-content-sha256"), payload.clone()),
            (format!("{x}-date"), date.clone()),
        ];
        hs.extend(extra.iter().map(|(k, v)| (k.to_lowercase(), v.clone())));
        hs.sort();
        let canon_h: String = hs.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
        let signed: String = hs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
        let canon = format!("{method}\n{uri}\n{qs}\n{canon_h}\n{signed}\n{payload}");
        let scope = format!("{day}/{}/{service}/{kind}", self.region);
        let to_sign = format!("{alg}\n{date}\n{scope}\n{}", sha(canon.as_bytes()));
        let mut k = hmac(format!("{prefix}{}", self.secret).as_bytes(), day);
        for part in [self.region.as_str(), service, kind] {
            k = hmac(&k, part);
        }
        let sig = hex(&hmac(&k, &to_sign));
        let mut auth = format!("{alg} Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}", self.key);
        if let Some(t) = token {
            // Nothing's signed, so what only a signature needs stays out.
            auth = format!("Bearer {t}");
            hs.retain(|(k, _)| !k.starts_with(x) || k == IF_GENERATION);
        }

        let target = if qs.is_empty() { uri } else { format!("{uri}?{qs}") };
        let mut req = format!("{method} {target} HTTP/1.1\r\nauthorization: {auth}\r\ncontent-length: {}\r\nconnection: keep-alive\r\n", body.len());
        for (k, v) in &hs {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        // A kept connection the server has since closed fails before any
        // answer: try a fresh one, unless this is a conditional write (it
        // may have landed: then it's lost, as the cores expect, never
        // "the condition failed" for our own write).
        let conditional = extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("if-match") || k.eq_ignore_ascii_case("if-none-match") || *k == IF_GENERATION);
        if let Some(c) = self.pooled() {
            match self.exchange(c, &req, body, method == "HEAD") {
                Ok(r) => return Ok(r),
                Err((e, answered)) if answered || conditional => return Err(e),
                Err(_) => {}
            }
        }
        let c = self.connect()?;
        self.exchange(c, &req, body, method == "HEAD").map_err(|(e, _)| e)
    }

    /// A kept connection, if one is fresh enough (servers close idle ones).
    fn pooled(&self) -> Option<Conn> {
        let mut pool = self.pool.lock().unwrap();
        while let Some(c) = pool.pop() {
            if c.idle.elapsed() < KEEP_IDLE {
                return Some(c);
            }
        }
        None
    }

    fn connect(&self) -> Io<Conn> {
        // Timeouts well under a lease: a cut link must show up as a lost
        // call quickly, not hold a bucket thread for long.
        use std::net::ToSocketAddrs;
        let mut s = None;
        let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "the bucket's name doesn't resolve");
        let addr = if self.host.contains(':') { self.host.clone() } else { format!("{}:{}", self.host, if self.tls { 443 } else { 80 }) };
        for a in addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&a, CONNECT) {
                Ok(c) => {
                    s = Some(c);
                    break;
                }
                Err(e) => last = e,
            }
        }
        let s = s.ok_or(last)?;
        s.set_read_timeout(Some(IO))?;
        s.set_write_timeout(Some(IO))?;
        s.set_nodelay(true)?;
        let s: Box<dyn ReadWrite + Send> = if self.tls {
            let name = rustls::pki_types::ServerName::try_from(self.host.split(':').next().unwrap_or_default().to_string()).map_err(std::io::Error::other)?;
            Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(tls_config(), name).map_err(std::io::Error::other)?, s))
        } else {
            Box::new(s)
        };
        Ok(Conn { s, idle: std::time::Instant::now() })
    }

    /// One request and its answer on `c`, which goes back in the pool if the
    /// answer was read in full and the server keeps it open. The error says
    /// whether any of an answer came.
    fn exchange(&self, c: Conn, req: &str, body: &[u8], head: bool) -> Result<Resp, (std::io::Error, bool)> {
        let mut s = c.s;
        let no = |e: std::io::Error| (e, false);
        s.write_all(req.as_bytes()).map_err(no)?;
        s.write_all(body).map_err(no)?;
        s.flush().map_err(no)?;
        let mut r = BufReader::new(s);
        let mut line = String::new();
        if r.read_line(&mut line).map_err(no)? == 0 {
            return Err(no(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed before an answer")));
        }
        let yes = |e: std::io::Error| (e, true);
        // A line of it. The end of the connection isn't a blank one: taken for
        // that, a listing cut off there was one of a bucket with less in it.
        let cut = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed in the middle of an answer");
        let next = |r: &mut BufReader<_>, line: &mut String| {
            line.clear();
            match r.read_line(line) {
                Ok(_) if line.ends_with('\n') => Ok(()),
                Ok(_) => Err(yes(cut())),
                Err(e) => Err(yes(e)),
            }
        };
        let status = line.split(' ').nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| yes(std::io::Error::other(format!("bad status line {line:?}"))))?;
        let (mut etag, mut len, mut chunked, mut keep, mut modified) = (None, None, false, true, None);
        loop {
            next(&mut r, &mut line)?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            let Some((k, v)) = l.split_once(':') else { continue };
            match k.trim().to_ascii_lowercase().as_str() {
                "etag" if !self.google => etag = Some(v.trim().to_string()),
                "x-goog-generation" if self.google => etag = Some(v.trim().to_string()),
                "last-modified" => modified = http_date(v.trim()),
                "content-length" => len = v.trim().parse().ok(),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "connection" => keep = !v.to_ascii_lowercase().contains("close"),
                _ => {}
            }
        }
        let mut body = vec![];
        // These have no body, whatever the headers say (a DELETE's 204 has no
        // length: read "to the end", it waited out the socket's timeout on a
        // kept connection, and every delete failed).
        if head || status == 204 || status == 304 || (100..200).contains(&status) {
        } else if chunked {
            loop {
                next(&mut r, &mut line)?;
                let size = line.split(';').next().unwrap_or_default().trim();
                let n = usize::from_str_radix(size, 16).map_err(|_| yes(std::io::Error::other(format!("bad chunk size {size:?}"))))?;
                if n == 0 {
                    // The trailer, to its blank line.
                    while !line.trim_end().is_empty() {
                        next(&mut r, &mut line)?;
                    }
                    break;
                }
                let mut chunk = vec![0; n + 2];
                r.read_exact(&mut chunk).map_err(yes)?;
                body.extend_from_slice(&chunk[..n]);
            }
        } else if let Some(n) = len {
            body.resize(n, 0);
            r.read_exact(&mut body).map_err(yes)?;
        } else if status == 200 && req.starts_with("GET ") {
            // Nothing would tell all of it from the first half.
            return Err(yes(std::io::Error::other("an answer that doesn't say how long it is")));
        } else {
            // To the end: a TLS server that closes without saying so is the end too.
            keep = false;
            if let Err(e) = r.read_to_end(&mut body) {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    return Err(yes(e));
                }
            }
        }
        if keep && r.buffer().is_empty() {
            let mut pool = self.pool.lock().unwrap();
            if pool.len() < MAX_POOLED {
                pool.push(Conn { s: r.into_inner(), idle: std::time::Instant::now() });
            }
        }
        Ok(Resp { status, etag, again: false, modified, body })
    }

    fn fail(what: &str, r: &Resp) -> std::io::Error {
        std::io::Error::other(format!("{what}: HTTP {}: {}", r.status, String::from_utf8_lossy(&r.body[..r.body.len().min(300)])))
    }

    /// The tag of an object just read or written. On Google, an answer
    /// without a generation is an error: a tag that says nothing would turn
    /// the next write's condition into no condition.
    fn tag(&self, r: &Resp) -> Io<String> {
        let tag = r.etag.clone().unwrap_or_default();
        if self.google {
            generation(&tag)?;
        }
        Ok(tag)
    }

    /// Google's buckets are never made here: their names are shared by all
    /// of Google, a new one keeps all that's deleted for a week (billed),
    /// and its place can't be changed later. It has to be there.
    pub fn make_bucket(&self) -> Io<()> {
        if self.google {
            let r = self.send("GET", "", &[("list-type", "2"), ("max-keys", "1")], &[], b"")?;
            return if r.status == 200 { Ok(()) } else { Err(Self::fail("combd doesn't make a bucket on Google Cloud Storage, and can't list this one", &r)) };
        }
        let r = self.send("PUT", "", &[], &[], b"")?;
        // 409: it's already there. 403: this key may not make buckets (an R2
        // key scoped to one), fine if the bucket's there and it can read it.
        if r.status == 200 || r.status == 409 {
            return Ok(());
        }
        if r.status == 403 && self.send("GET", "", &[("list-type", "2"), ("max-keys", "1")], &[], b"").is_ok_and(|l| l.status == 200) {
            return Ok(());
        }
        Err(Self::fail("make bucket", &r))
    }

    /// The object and its etag, or `None` if it isn't there.
    pub fn get(&self, key: &str) -> Io<Option<(Vec<u8>, String)>> {
        let r = self.send("GET", key, &[], &[], b"")?;
        match r.status {
            200 => {
                let tag = self.tag(&r)?;
                Ok(Some((r.body, tag)))
            }
            404 => Ok(None),
            _ => Err(Self::fail("get", &r)),
        }
    }

    /// As `get`, with when the bucket last wrote it (`Last-Modified`, Unix
    /// seconds; `None` if it didn't say).
    pub fn get_modified(&self, key: &str) -> Io<Option<(Vec<u8>, Option<u64>)>> {
        let r = self.send("GET", key, &[], &[], b"")?;
        match r.status {
            200 => Ok(Some((r.body, r.modified))),
            404 => Ok(None),
            _ => Err(Self::fail("get", &r)),
        }
    }

    /// The new etag, or `Err(())` if the condition failed. An error means it
    /// may or may not have landed: a caller that must know reads it back.
    pub fn put(&self, key: &str, body: &[u8], cond: &Cond) -> Io<Result<String, ()>> {
        match self.put_seen(key, body, cond)? {
            // What's there may be our own first try.
            (Err(()), true) => Err(std::io::Error::other("put: slowed down, and then its condition failed: it may have landed")),
            (r, _) => Ok(r),
        }
    }

    /// As `put`, and whether an earlier try of it may have landed.
    fn put_seen(&self, key: &str, body: &[u8], cond: &Cond) -> Io<(Result<String, ()>, bool)> {
        let extra: Vec<(&str, String)> = match cond {
            Cond::Any => vec![],
            Cond::IfAbsent if self.google => vec![(IF_GENERATION, "0".into())],
            Cond::IfMatch(g) if self.google => vec![(IF_GENERATION, generation(g)?.to_string())],
            Cond::IfAbsent => vec![("if-none-match", "*".into())],
            Cond::IfMatch(e) => vec![("if-match", e.clone())],
        };
        let r = self.send("PUT", key, &[], &extra, body)?;
        match r.status {
            200 => Ok((Ok(self.tag(&r)?), r.again)),
            412 => Ok((Err(()), r.again)),
            _ => Err(Self::fail("put", &r)),
        }
    }

    pub fn delete(&self, key: &str) -> Io<()> {
        let r = self.send("DELETE", key, &[], &[], b"")?;
        // 404: already gone, which is what we wanted.
        if matches!(r.status, 200 | 204 | 404) {
            Ok(())
        } else {
            Err(Self::fail("delete", &r))
        }
    }

    /// Every key under `prefix`, in order.
    pub fn list(&self, prefix: &str) -> Io<Vec<String>> {
        let mut keys = vec![];
        let mut token = String::new();
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix)];
            if !token.is_empty() {
                q.push(("continuation-token", token.as_str()));
            }
            let r = self.send("GET", "", &q, &[], b"")?;
            if r.status != 200 {
                return Err(Self::fail("list", &r));
            }
            let x = String::from_utf8_lossy(&r.body);
            keys.extend(tags(&x, "Key").into_iter().map(|k| unxml(&k)));
            match tags(&x, "NextContinuationToken").pop() {
                Some(t) if x.contains("<IsTruncated>true</IsTruncated>") => token = unxml(&t),
                // Half a listing would pass for all of an object's history.
                None if x.contains("<IsTruncated>true</IsTruncated>") => return Err(std::io::Error::other("list: there's more, but it doesn't say from where")),
                _ => return Ok(keys),
            }
        }
    }

    /// The startup storage test. A node that fails it must not serve. A
    /// bucket that passed once in this process isn't tested again (a node's
    /// start reaches it twice, and each run is seconds against a far bucket).
    pub fn check(&self) -> Result<(), String> {
        static PASSED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        let me = (self.host.clone(), self.bucket.clone());
        if PASSED.lock().unwrap().contains(&me) {
            return Ok(());
        }
        self.check_now()?;
        PASSED.lock().unwrap().push(me);
        Ok(())
    }

    /// The storage test, once for a bucket on this node's disk: one that
    /// passed is noted in `data/bucket-ok`, and a later start doesn't test
    /// it again. The test is 36 billed writes, and a node that couldn't
    /// start ran it every 5 seconds for 11 days (2026-11).
    pub fn check_once(&self, data: &std::path::Path) -> Result<(), String> {
        // The 1 is the test's version: a changed test runs again.
        // (Google's has its own, for the conditions it's tested with.)
        let (note, me) = (data.join("bucket-ok"), format!("1 {}{} {}\n", if self.google { "google " } else { "" }, self.host, self.bucket));
        if std::fs::read_to_string(&note).is_ok_and(|s| s == me) {
            return Ok(());
        }
        self.check()?;
        let _ = std::fs::write(&note, me);
        Ok(())
    }

    fn check_now(&self) -> Result<(), String> {
        let e = |x: std::io::Error| x.to_string();
        self.make_bucket().map_err(e)?;
        // Unique per run: several nodes check at once (and in containers
        // their process ids are all 1).
        let mut nonce = [0u8; 16];
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut nonce)).map_err(e)?;
        let nonce = hex(&nonce);
        let k = format!("_combd/check/{nonce}");
        let first = self.put(&k, b"one", &Cond::IfAbsent).map_err(e)?.map_err(|_| "a create-if-absent of a new key failed")?;
        if self.put_seen(&k, b"two", &Cond::IfAbsent).map_err(e)?.0.is_ok() {
            return Err("If-None-Match: * overwrote an existing object".into());
        }
        // (Google's are numbers of 16 digits, from the time.)
        let wrong = if self.google { "1" } else { "\"nope\"" };
        if self.put_seen(&k, b"three", &Cond::IfMatch(wrong.into())).map_err(e)?.0.is_ok() {
            return Err("If-Match with a wrong etag succeeded".into());
        }
        let second = self.put(&k, b"four", &Cond::IfMatch(first.clone())).map_err(e)?.map_err(|_| "If-Match with the right etag failed")?;
        if self.get(&k).map_err(e)?.map(|(b, _)| b) != Some(b"four".to_vec()) {
            return Err("an object didn't read back as written".into());
        }
        // The race: exactly one of 16 writers may win, for each kind.
        let race = |cond: Cond, key: String| -> Result<usize, String> {
            if self.google {
                return self.google_race(&cond, &key).map_err(e);
            }
            let puts: Vec<_> = std::thread::scope(|sc| {
                let hs: Vec<_> = (0..16)
                    .map(|i| {
                        let (cond, key) = (cond.clone(), key.clone());
                        sc.spawn(move || self.put(&key, format!("racer {i}").as_bytes(), &cond))
                    })
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            });
            winners(puts).map_err(e)
        };
        let n = race(Cond::IfMatch(second), k.clone())?;
        if n != 1 {
            return Err(format!("{n} of 16 racing If-Match writers won (must be 1): CAS isn't atomic"));
        }
        let n = race(Cond::IfAbsent, format!("{k}-fresh"))?;
        if n != 1 {
            return Err(format!("{n} of 16 racing If-None-Match writers won (must be 1): create-if-absent isn't atomic"));
        }
        // Its two keys go (a delete isn't billed): every start left them.
        let _ = self.delete(&k);
        let _ = self.delete(&format!("{k}-fresh"));
        Ok(())
    }
}

impl S3 {
    /// The storage test's race on Google: 16 writers at once, where those it
    /// slows down go on until they have an answer. So it's never passed by a
    /// bucket that only refused them for coming too fast. How many won: those
    /// told so, and the one whose write is there, if it couldn't be told.
    fn google_race(&self, cond: &Cond, key: &str) -> Io<usize> {
        // The writes just before count against this object's one a second:
        // let the 16 meet, and not be turned away.
        std::thread::sleep(self.slow() * 2);
        let until = std::time::Instant::now() + self.slow() * 60;
        let name = |i: usize| format!("racer {i}").into_bytes();
        let racer = |i: usize| -> Io<(bool, bool)> {
            let mut again = false;
            loop {
                match self.put_seen(key, &name(i), cond) {
                    Ok((r, a)) => return Ok((r.is_ok(), again || a)),
                    Err(e) if std::time::Instant::now() > until => return Err(e),
                    Err(_) => std::thread::sleep(about(self.slow() * 4)),
                }
                again = true;
            }
        };
        let got: Vec<(bool, bool)> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..16).map(|i| sc.spawn(move || racer(i))).collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect::<Io<_>>()
        })?;
        let there = self.get(key)?.map(|(b, _)| b);
        let Some(there) = (0..16).find(|&i| there == Some(name(i))) else { return Ok(0) };
        // Told for certain that it lost, and yet its write is there.
        if got[there] == (false, false) {
            return Err(std::io::Error::other("a write whose condition failed is there all the same"));
        }
        Ok((0..16).filter(|&i| got[i].0 || there == i).count())
    }
}

/// A generation, as Google gives it: a number, and never 0 (which would ask
/// that the object isn't there).
fn generation(tag: &str) -> Io<u64> {
    tag.parse().ok().filter(|&g| g > 0).ok_or_else(|| std::io::Error::other(format!("not an object's generation: {tag:?}")))
}

/// How many of the storage test's racing writes won. None, with some of them
/// unanswered, is an error: one of those may have won. That's a bucket out
/// of reach, not one that breaks its promise.
fn winners(puts: Vec<Io<Result<String, ()>>>) -> Io<usize> {
    let won = puts.iter().filter(|p| matches!(p, Ok(Ok(_)))).count();
    match puts.into_iter().find_map(|p| p.err()) {
        Some(x) if won == 0 => Err(x),
        _ => Ok(won),
    }
}

fn tags(x: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = x;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break };
        out.push(after[..j].to_string());
        rest = &after[j + close.len()..];
    }
    out
}

fn unxml(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#34;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// An HTTP date (RFC 9110's IMF-fixdate, `Wed, 21 Oct 2015 07:28:00 GMT`)
/// as Unix seconds.
fn http_date(v: &str) -> Option<u64> {
    let p: Vec<&str> = v.split_whitespace().collect();
    let [_, d, mon, y, t, "GMT"] = p.as_slice() else { return None };
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|x| x == mon)? as i64 + 1;
    let (d, y): (i64, i64) = (d.parse().ok()?, y.parse().ok()?);
    let hms: Vec<i64> = t.split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let [h, mi, s] = hms.as_slice() else { return None };
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + s).ok()
}

#[cfg(test)]
mod tests {
    /// An answer cut off anywhere is an error: a listing with less in it, or
    /// an object with nothing in it, would be taken for what's in the bucket.
    #[test]
    fn a_cut_answer_is_never_whole() {
        use std::io::{Read, Write};
        let list = "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>a</Key></Contents></ListBucketResult>";
        let (one, two) = list.split_at(60);
        let sized = format!("HTTP/1.1 200 OK\r\nETag: \"x\"\r\nContent-Length: {}\r\n\r\n{list}", list.len());
        let chunked = format!("HTTP/1.1 200 OK\r\nETag: \"x\"\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{one}\r\n{:x}\r\n{two}\r\n0\r\n\r\n", one.len(), two.len());
        let unsized_ = format!("HTTP/1.1 200 OK\r\nETag: \"x\"\r\n\r\n{list}");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = l.local_addr().unwrap().to_string();
        let say = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let says = say.clone();
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let _ = s.read(&mut [0; 4096]);
                let _ = s.write_all(&says.lock().unwrap());
            }
        });
        let b = super::S3 { host, tls: false, pool: Default::default(), bucket: "b".into(), key: "k".into(), secret: "s".into(), region: "us-east-1".into(), google: false, lent: None };
        for (whole, all) in [(true, &sized), (true, &chunked), (false, &unsized_), (false, &chunked.replace("\r\n0\r\n", "\r\nzero\r\n"))] {
            for cut in 0..=all.len() {
                *say.lock().unwrap() = all.as_bytes()[..cut].to_vec();
                let whole = whole && cut == all.len();
                let (l, g) = (b.list(""), b.get("a"));
                assert_eq!((l.is_ok(), g.is_ok()), (whole, whole), "cut at {cut}: {:?}", &all[..cut]);
                if whole {
                    assert_eq!((l.unwrap(), g.unwrap().unwrap().0), (vec!["a".to_string()], list.as_bytes().to_vec()));
                }
            }
        }
    }

    /// The keys leave the environment (a process combd starts doesn't get
    /// them), and the bucket still has them. In a child process: they're
    /// taken once per process.
    #[test]
    fn the_bucket_keys_leave_the_environment() {
        if std::env::var("COMBD_KEYS_CASE").is_ok() {
            super::take_keys();
            let s3 = super::S3::from_env().unwrap();
            assert_eq!((s3.key.as_str(), s3.secret.as_str()), ("kee-1y", "sekrit-9q"));
            let env = std::process::Command::new("env").output().unwrap();
            let env = String::from_utf8_lossy(&env.stdout);
            assert!(env.contains("COMBD_KEYS_CASE=1"), "{env}");
            assert!(!env.contains("COMBD_S3_KEY") && !env.contains("COMBD_S3_SECRET"), "{env}");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "s3::tests::the_bucket_keys_leave_the_environment", "--test-threads=1"])
            .env("COMBD_KEYS_CASE", "1")
            .env("COMBD_S3", "http://127.0.0.1:1")
            .env("COMBD_S3_KEY", "kee-1y")
            .env("COMBD_S3_SECRET", "sekrit-9q")
            .output()
            .unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }

    /// A bucket noted as passed isn't asked again (nothing listens at
    /// port 1, so any request fails); another bucket is.
    #[test]
    fn a_bucket_that_passed_isnt_tested_at_the_next_start() {
        let dir = std::env::temp_dir().join(format!("combd-bucket-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = S3 { pool: Default::default(), host: "127.0.0.1:1".into(), tls: false, bucket: "passed".into(), key: "k".into(), secret: "s".into(), region: "auto".into(), google: false, lent: None };
        assert!(b.check_once(&dir).is_err(), "no note: it tests");
        std::fs::write(dir.join("bucket-ok"), "1 127.0.0.1:1 passed\n").unwrap();
        assert_eq!(b.check_once(&dir), Ok(()));
        assert!(S3 { bucket: "other".into(), ..b.clone() }.check_once(&dir).is_err(), "another bucket: it tests");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The machine's credentials are taken only by name, for Google's bucket,
    /// over TLS, and with no secret beside them.
    #[test]
    fn the_machines_credentials_are_asked_for_by_name() {
        let google = "https://storage.googleapis.com";
        for key in ["", "GOOG1E", "HOST", "host "] {
            assert_eq!(lends(google, true, key, "", false), Ok(false), "{key:?}");
        }
        assert_eq!(lends(google, true, "host", "", false), Ok(true));
        assert!(lends(google, true, "host", "s", false).unwrap_err().contains("Unset one"));
        assert!(lends("http://storage.googleapis.com", true, "host", "", false).unwrap_err().contains("https://"));
        assert!(lends("https://s3.amazonaws.com", false, "host", "", false).unwrap_err().contains("https://s3.amazonaws.com isn't"));
        assert_eq!(lends("http://minio:9000", false, "host", "its password", false), Ok(false), "another server's user");
    }

    /// What the metadata server may answer, whole or not. No error has the
    /// token in it.
    #[test]
    fn the_metadata_servers_answer() {
        let ok = "{\"access_token\":\"ya29.t\",\"expires_in\":3599,\"token_type\":\"Bearer\"}";
        let say = |status: &str, more: &str, body: &str| lent_token(format!("HTTP/1.1 {status}\r\nMetadata-Flavor: Google\r\n{more}\r\n{body}").as_bytes());
        let good = Ok(("ya29.t".to_string(), Duration::from_secs(3599)));
        assert_eq!(say("200 OK", "", ok), good);
        let (a, b) = ok.split_at(20);
        assert_eq!(say("200 OK", "Transfer-Encoding: chunked\r\n", &format!("{:x}\r\n{a}\r\n{:X};x=y\r\n{b}\r\n0\r\n\r\n", a.len(), b.len())), good);
        for (bad, why) in [
            (say("404 Not Found", "", ok), "no service account"),
            (say("302 Found", "location: http://127.0.0.1/\r\n", ok), "HTTP 302"),
            (say("ya29.t", "", ok), "HTTP 0"),
            (say("200 OK", "", a), "isn't whole"),
            (say("200 OK", "Transfer-Encoding: chunked\r\n", &format!("ffffffffffffffff\r\n{ok}")), "isn't whole"),
            (say("200 OK", "", &ok.replace("ya29.t", "ya29.t\\r\\nx: y")), "no token"),
            (say("200 OK", "", &ok.replace("Bearer", "Other")), "no token"),
            (say("200 OK", "", &ok.replace("expires_in", "ends")), "how long"),
            (lent_token(format!("HTTP/1.1 200 OK\r\n\r\n{ok}").as_bytes()), "isn't Google's"),
            (lent_token(b""), "didn't answer"),
            (lent_token(b"\xff\xfe"), "didn't answer"),
        ] {
            let e = bad.unwrap_err();
            assert!(e.contains(why) && !e.contains("ya29"), "{e}, want {why}");
        }
        assert_eq!(say("200 OK", "", &ok.replace("3599", "18446744073709551615")).unwrap().1, Duration::from_secs(86400));
    }

    #[test]
    fn http_dates_read_as_unix_seconds() {
        assert_eq!(super::http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
        assert_eq!(super::http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(super::http_date("Thu, 29 Feb 2024 23:59:59 GMT"), Some(1_709_251_199));
        assert_eq!(super::http_date("21 Oct 2015"), None);
    }

    /// How much keeping connections saves, against a real bucket:
    /// `COMBD_S3=... cargo test --release -- --ignored bucket_round_trips --nocapture`.
    #[test]
    #[ignore]
    fn bucket_round_trips() {
        let Some(b) = S3::from_env() else { return };
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let _ = b.get("_combd/latency-probe");
        }
        let kept = t.elapsed() / 20;
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let fresh = S3 { pool: Default::default(), ..b.clone() };
            let _ = fresh.get("_combd/latency-probe");
        }
        let fresh = t.elapsed() / 20;
        eprintln!("a GET to {}: {kept:?} on a kept connection, {fresh:?} on a fresh one", b.host);
    }

    /// HTTPS for real: AWS refuses made-up keys, but only after the TLS
    /// handshake and its certificate check. Needs the internet:
    /// `cargo test --release -- --ignored over_https`.
    #[test]
    #[ignore]
    fn a_bucket_over_https() {
        let b = S3 { pool: Default::default(), host: "s3.amazonaws.com".into(), tls: true, bucket: "combd-tls-check-does-not-exist".into(), key: "AKIAEXAMPLE".into(), secret: "nope".into(), region: "us-east-1".into(), google: false, lent: None };
        let e = b.get("k").err().map(|e| e.to_string()).unwrap_or_default();
        assert!(e.contains("HTTP 403") || e.contains("HTTP 404") || e.contains("HTTP 301"), "a refusal over TLS, not a TLS failure: {e}");
    }

    use super::*;

    /// Against a real bucket: `COMBD_S3=http://localhost:9000 COMBD_S3_KEY=.. COMBD_S3_SECRET=..`.
    #[test]
    fn a_real_bucket_passes_the_storage_test() {
        let Some(s3) = S3::from_env() else {
            eprintln!("skipping: set COMBD_S3 to test against a real bucket");
            return;
        };
        crate::tests::bucket_passes(&s3);
        for i in 0..1005 {
            s3.put(&format!("_combd/list/{i:05}"), b"x", &Cond::Any).unwrap().unwrap();
        }
        let keys = s3.list("_combd/list/").unwrap();
        assert_eq!(keys.len(), 1005, "listing pages past 1,000 keys");
        assert_eq!(keys[0], "_combd/list/00000");
    }

    /// A race nobody is seen to win is the bucket's fault only if it
    /// answered everyone; two winners always is.
    #[test]
    fn an_unanswered_race_is_not_a_lost_one() {
        let won = || Ok(Ok("etag".to_string()));
        let lost = || Ok(Err(()));
        let no_answer = || Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"));
        assert_eq!(winners(vec![won(), lost(), no_answer()]).unwrap(), 1);
        assert_eq!(winners(vec![won(), won(), no_answer()]).unwrap(), 2);
        assert_eq!(winners(vec![lost(), lost()]).unwrap(), 0);
        assert!(winners(vec![lost(), no_answer()]).is_err());
    }

    #[test]
    fn dates_and_encoding() {
        let d = amz_date();
        assert_eq!(d.len(), 16);
        assert!(d.starts_with("20") && d.ends_with('Z'));
        assert_eq!(enc("obj/1/e2/s 000001", true), "obj/1/e2/s%20000001");
        assert_eq!(enc("a/b", false), "a%2Fb");
    }
}
