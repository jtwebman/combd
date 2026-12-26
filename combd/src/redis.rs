//! Redis, through a pool the host runs: what a pool's member (`pg.rs`) does
//! when its connection is to Redis. The pool itself, its leases, its `max`
//! for the whole fleet, and its line are the same as for Postgres.
//!
//! A request is `{"db", "cmds": [["SET", "k", "v"], ...], "atomic"?}`: the
//! commands go out together and the answers come back in order. With
//! `atomic`, between `MULTI` and `EXEC`. An argument is text, a number, or
//! `{"b64"}` for bytes that aren't text.
//!
//! An answer is `{"results": [...]}`, one per command: null, a number, text,
//! `{"b64"}`, a list, or `{"error"}` if Redis refused that one. (`null` in
//! place of the list: an atomic one whose `WATCH`ed key changed, so nothing
//! ran.) Or `{"error", "sent"}`: `sent` if some of it may have run. Nothing
//! that may have run is sent again.
//!
//! A cell that speaks Redis's protocol can ask in it instead
//! (`combd_sdk::redis::host`): the commands as RESP, and the answers as they
//! came, so a value costs no JSON, and nothing about it is lost. The commands
//! are read here, checked like any other, and written again.
//!
//! Commands are let through by name (`check`): what a new Redis adds is
//! refused until it's looked at. A connection is shared, so what changes it
//! for the next holder needs a lease, and what turns it into something else
//! (`SUBSCRIBE`, `MONITOR`), or reaches past the data (`CONFIG`, `MIGRATE`),
//! is refused on any.

use crate::pg::Egress;
use combd_sdk::redis::host;
use serde_json::{json, Value as Json};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Commands in one request.
const MAX_CMDS: usize = 10_000;
/// An answer, as it comes from Redis; a value in a list counts for `EACH`
/// more, so a long list of nothing isn't free.
const MAX_ANSWER: usize = crate::store::MAX_RESULT;
const EACH: usize = 16;
/// Lists in lists.
const MAX_DEPTH: usize = 8;

// ---- Which commands ----

/// On any connection: data, and what only reads.
const DATA: &str = " APPEND BITCOUNT BITFIELD BITFIELD_RO BITOP BITPOS COPY DBSIZE DECR DECRBY DEL DUMP ECHO EVAL EVAL_RO EVALSHA EVALSHA_RO EXISTS EXPIRE EXPIREAT EXPIRETIME FCALL FCALL_RO \
    GEOADD GEODIST GEOHASH GEOPOS GEORADIUS GEORADIUSBYMEMBER GEORADIUSBYMEMBER_RO GEORADIUS_RO GEOSEARCH GEOSEARCHSTORE GET GETBIT GETDEL GETEX GETRANGE GETSET \
    HDEL HEXISTS HEXPIRE HEXPIREAT HEXPIRETIME HGET HGETALL HGETDEL HGETEX HINCRBY HINCRBYFLOAT HKEYS HLEN HMGET HMSET HPERSIST HPEXPIRE HPEXPIREAT HPEXPIRETIME HPTTL HRANDFIELD HSCAN HSET HSETEX HSETNX HSTRLEN HTTL HVALS \
    INCR INCRBY INCRBYFLOAT KEYS LCS LINDEX LINSERT LLEN LMOVE LMPOP LPOP LPOS LPUSH LPUSHX LRANGE LREM LSET LTRIM MGET MSET MSETNX OBJECT \
    PERSIST PEXPIRE PEXPIREAT PEXPIRETIME PFADD PFCOUNT PFMERGE PING PSETEX PTTL PUBLISH RANDOMKEY RENAME RENAMENX RESTORE RPOP RPOPLPUSH RPUSH RPUSHX \
    SADD SCAN SCARD SDIFF SDIFFSTORE SET SETBIT SETEX SETNX SETRANGE SINTER SINTERCARD SINTERSTORE SISMEMBER SMEMBERS SMISMEMBER SMOVE SORT SORT_RO SPOP SPUBLISH SRANDMEMBER SREM SSCAN STRLEN SUBSTR SUNION SUNIONSTORE \
    TIME TOUCH TTL TYPE UNLINK XACK XADD XAUTOCLAIM XCLAIM XDEL XGROUP XINFO XLEN XPENDING XRANGE XREVRANGE XTRIM \
    ZADD ZCARD ZCOUNT ZDIFF ZDIFFSTORE ZINCRBY ZINTER ZINTERCARD ZINTERSTORE ZLEXCOUNT ZMPOP ZMSCORE ZPOPMAX ZPOPMIN ZRANDMEMBER ZRANGE ZRANGEBYLEX ZRANGEBYSCORE ZRANGESTORE ZRANK ZREM ZREMRANGEBYLEX ZREMRANGEBYRANK ZREMRANGEBYSCORE ZREVRANGE ZREVRANGEBYLEX ZREVRANGEBYSCORE ZREVRANK ZSCAN ZSCORE ZUNION ZUNIONSTORE ";
/// On a leased one: they change the connection, or keep it.
const LEASED: &str = " SELECT WATCH UNWATCH MULTI EXEC DISCARD BLMOVE BLMPOP BLPOP BRPOP BRPOPLPUSH BZMPOP BZPOPMAX BZPOPMIN WAIT ";

fn check(cmd: &[Vec<u8>], leased: bool, atomic: bool) -> Result<(), String> {
    let up = |b: &[u8]| String::from_utf8_lossy(b).to_ascii_uppercase();
    let name = cmd.first().map(|n| up(n)).unwrap_or_default();
    // A name goes back in the error: only one that looks like one.
    if name.is_empty() || name.len() > 40 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err("a command starts with its name".into());
    }
    let is = |list: &str| list.contains(&format!(" {name} "));
    let blocks = (name == "XREAD" || name == "XREADGROUP") && cmd.iter().take_while(|a| up(a) != "STREAMS").any(|a| up(a) == "BLOCK");
    if is(LEASED) || blocks {
        return match (leased, atomic) {
            (_, true) => Err(format!("{name} can't be in an atomic request")),
            (false, _) => Err(format!("{name} needs a connection of its own: open one (redis_open)")),
            _ => Ok(()),
        };
    }
    let script = name == "SCRIPT" && cmd.get(1).is_some_and(|s| ["LOAD", "EXISTS"].contains(&up(s).as_str()));
    // A module's are its own names, with a dot (`JSON.SET`, `BF.ADD`).
    let module = name.split_once('.').is_some_and(|(m, c)| !m.is_empty() && !c.is_empty());
    if is(DATA) || name == "XREAD" || name == "XREADGROUP" || script || module {
        return Ok(());
    }
    Err(format!("{name} isn't allowed through a pool"))
}

// ---- What a cell asks ----

struct Ask {
    cmds: Vec<Vec<Vec<u8>>>,
    atomic: bool,
}

fn arg(v: &Json) -> Result<Vec<u8>, String> {
    match v {
        Json::String(s) => Ok(s.clone().into_bytes()),
        Json::Number(n) => Ok(n.to_string().into_bytes()),
        Json::Object(o) if o.len() == 1 => o.get("b64").and_then(Json::as_str).and_then(crate::ws::unbase64).ok_or("an argument's b64 isn't base64".into()),
        _ => Err("an argument is text, a number, or {\"b64\"}".into()),
    }
}

impl Ask {
    /// The same, in Redis's protocol: arrays of bulk strings, one after
    /// another, and nothing else.
    fn resp(req: &[u8], leased: bool) -> Result<Ask, String> {
        let bad = || "bad request: want commands in Redis's protocol".to_string();
        let (atomic, mut b) = host::request(req).ok_or_else(bad)?;
        let mut cmds = vec![];
        while !b.is_empty() {
            if cmds.len() == MAX_CMDS {
                return Err(format!("over {MAX_CMDS} commands at once"));
            }
            let n = head(&mut b, b'*').ok_or_else(bad)?;
            let mut c = vec![];
            for _ in 0..n {
                let n = head(&mut b, b'$').ok_or_else(bad)?;
                let (a, rest) = b.split_at_checked(n).ok_or_else(bad)?;
                b = rest.strip_prefix(b"\r\n").ok_or_else(bad)?;
                c.push(a.to_vec());
            }
            check(&c, leased, atomic)?;
            cmds.push(c);
        }
        if cmds.is_empty() { Err(bad()) } else { Ok(Ask { cmds, atomic }) }
    }

    fn parse(req: &[u8], leased: bool) -> Result<Ask, String> {
        let v: Json = serde_json::from_slice(req).map_err(|_| "want JSON: {\"db\", \"cmds\": [[\"GET\", \"key\"]]}".to_string())?;
        let atomic = v["atomic"].as_bool().unwrap_or(false);
        let list = v["cmds"].as_array().filter(|l| !l.is_empty()).ok_or("no \"cmds\": a list of commands, each a list")?;
        if list.len() > MAX_CMDS {
            return Err(format!("over {MAX_CMDS} commands at once"));
        }
        let mut cmds = vec![];
        for c in list {
            let c = c.as_array().ok_or("a command is a list: its name, then its arguments")?.iter().map(arg).collect::<Result<Vec<_>, _>>()?;
            check(&c, leased, atomic)?;
            cmds.push(c);
        }
        Ok(Ask { cmds, atomic })
    }
}

/// `*3\r\n`, or `$3\r\n`: the number, and `b` is past it.
fn head(b: &mut &[u8], kind: u8) -> Option<usize> {
    let end = b.iter().take(24).position(|&c| c == b'\n')?;
    let line = b[..end].strip_prefix(&[kind])?.strip_suffix(b"\r")?;
    *b = &b[end + 1..];
    // (No sign: `parse` would take a `+`.)
    std::str::from_utf8(line).ok().filter(|s| s.bytes().all(|c| c.is_ascii_digit()))?.parse().ok()
}

fn encode(cmd: &[impl AsRef<[u8]>], out: &mut Vec<u8>) {
    out.extend_from_slice(format!("*{}\r\n", cmd.len()).as_bytes());
    for a in cmd {
        let a = a.as_ref();
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
}

// ---- What Redis answers (RESP2) ----

#[derive(Debug, PartialEq)]
pub enum Val {
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Val>),
    Error(String),
    /// Too big to keep: read, and thrown away (`read_most`).
    Big,
}

impl Val {
    pub fn text(&self) -> Option<&str> {
        if let Val::Bytes(b) = self { std::str::from_utf8(b).ok() } else { None }
    }

    pub fn json(self) -> Json {
        match self {
            Val::Nil | Val::Big => Json::Null,
            Val::Int(n) => n.into(),
            Val::Bytes(b) => match String::from_utf8(b) {
                Ok(s) => s.into(),
                Err(e) => json!({ "b64": crate::ws::base64(e.as_bytes()) }),
            },
            Val::List(l) => l.into_iter().map(Val::json).collect(),
            Val::Error(e) => json!({ "error": e }),
        }
    }
}

fn odd(why: &str) -> std::io::Error {
    std::io::Error::new(ErrorKind::InvalidData, why.to_string())
}

/// One value. `left` is how much more an answer may be. Any error leaves the
/// connection out of step: it must go.
fn read_val(r: &mut impl BufRead, left: &mut usize, depth: usize) -> std::io::Result<Val> {
    match read_most(r, left, depth, false)? {
        Val::Big => Err(std::io::Error::new(ErrorKind::FileTooLarge, "the answer is over 16 MB")),
        v => Ok(v),
    }
}

/// The same, but what there's no room for is read all the same, and `Big` in
/// its place (one for several in a row): so the connection stays in step. If
/// not `on`, that ends it.
fn read_most(r: &mut impl BufRead, left: &mut usize, depth: usize, on: bool) -> std::io::Result<Val> {
    let mut spend = |n: usize| left.checked_sub(n).map(|l| *left = l).is_some();
    let mut line = vec![];
    // (A simple string or an error is one line: 64 KB is far past any.)
    r.by_ref().take(64 << 10).read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    if !line.ends_with(b"\r\n") {
        return Err(odd("Redis closed in the middle of an answer, or doesn't speak its protocol"));
    }
    if line.len() < 3 {
        return Err(odd("an empty line"));
    }
    let fits = spend(line.len() + EACH);
    if !fits && !on {
        return Ok(Val::Big);
    }
    let text = &line[1..line.len() - 2];
    let number = || std::str::from_utf8(text).ok().and_then(|s| s.parse::<i64>().ok()).ok_or_else(|| odd("a number that isn't one"));
    match line[0] {
        b'+' | b'-' | b':' if !fits => Ok(Val::Big),
        b'+' => Ok(Val::Bytes(text.to_vec())),
        b'-' => Ok(Val::Error(String::from_utf8_lossy(text).into_owned())),
        b':' => number().map(Val::Int),
        // (Even a nil takes room, in a list of them that never ends.)
        b'$' => match number()? {
            -1 => Ok(if fits { Val::Nil } else { Val::Big }),
            n if n >= 0 => {
                if !fits || !spend(n as usize) {
                    let all = n as u64 + 2;
                    if on && std::io::copy(&mut r.by_ref().take(all), &mut std::io::sink())? != all {
                        return Err(odd("an answer cut short"));
                    }
                    return Ok(Val::Big);
                }
                let mut b = vec![];
                r.by_ref().take(n as u64 + 2).read_to_end(&mut b)?;
                if b.len() as u64 != n as u64 + 2 || !b.ends_with(b"\r\n") {
                    return Err(odd("an answer cut short"));
                }
                b.truncate(n as usize);
                Ok(Val::Bytes(b))
            }
            _ => Err(odd("a length below nothing")),
        },
        b'*' => match number()? {
            -1 => Ok(if fits { Val::Nil } else { Val::Big }),
            n if n >= 0 && depth < MAX_DEPTH => {
                let mut l = vec![];
                for _ in 0..n {
                    match read_most(r, left, depth + 1, on)? {
                        Val::Big if !on => return Ok(Val::Big),
                        Val::Big if l.last() == Some(&Val::Big) => {}
                        v => l.push(v),
                    }
                }
                Ok(if fits { Val::List(l) } else { Val::Big })
            }
            _ => Err(odd("a list below nothing, or too deep")),
        },
        _ => Err(odd("not an answer in Redis's protocol")),
    }
}

/// What's read of `R`, kept as it came.
struct Kept<'a, R>(&'a mut R, Vec<u8>);

impl<R: BufRead> Read for Kept<'_, R> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let all = self.fill_buf()?;
        let n = all.len().min(b.len());
        b[..n].copy_from_slice(&all[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Kept<'_, R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        // (It's what `fill_buf` gave: there, so nothing is waited for.)
        if n > 0 {
            if let Ok(b) = self.0.fill_buf() {
                self.1.extend_from_slice(&b[..n]);
            }
            self.0.consume(n);
        }
    }
}

// ---- A connection ----

/// Where a pool's Redis is, from its URL: `redis://[user][:password]@host
/// [:port][/db]`, or `rediss://` for TLS. (No `Debug`: a password.)
#[derive(Clone)]
pub struct Target {
    tls: bool,
    /// Who vouches for it, if not the public roots.
    ca: Option<Arc<rustls::ClientConfig>>,
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
    db: u32,
}

impl Target {
    /// The error never has the URL in it.
    pub fn parse(url: &str) -> Result<Target, String> {
        let (tls, rest) = match url.split_once("://") {
            Some(("redis", r)) => (false, r),
            Some(("rediss", r)) => (true, r),
            _ => return Err("a Redis URL starts with redis:// or rediss://".into()),
        };
        let (at, db) = rest.split_once('/').unwrap_or((rest, ""));
        let db = if db.is_empty() { 0 } else { db.parse().map_err(|_| "what follows the / in a Redis URL is its database's number")? };
        let (who, at) = at.rsplit_once('@').map_or((None, at), |(w, a)| (Some(w), a));
        let some = |s: &str| unescape(s).map(|s| Some(s).filter(|s| !s.is_empty())).ok_or("a Redis URL's user or password has a bad % in it");
        let (user, password) = match who.map(|w| w.split_once(':').unwrap_or((w, ""))) {
            None => (None, None),
            Some((u, p)) => (some(u)?, some(p)?),
        };
        let (host, port) = match at.rsplit_once(':').filter(|(_, p)| !p.ends_with(']')) {
            Some((h, p)) => (h, p.parse().map_err(|_| "a Redis URL's port isn't one")?),
            None => (at, 6379),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
        if host.is_empty() {
            return Err("a Redis URL needs a host".into());
        }
        Ok(Target { tls, ca: None, host, port, user, password, db })
    }

    /// Only `ca` (in PEM) vouches for it: over TLS, whatever the URL says.
    pub fn trusting(self, ca: &str) -> Result<Target, String> {
        Ok(Target { tls: true, ca: Some(crate::tls::trusting(ca, false)?), ..self })
    }
}

fn unescape(s: &str) -> Option<String> {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A request's `n` answers.
fn read_all(r: &mut impl BufRead, n: usize) -> std::io::Result<Vec<Val>> {
    let mut left = MAX_ANSWER;
    (0..n).map(|_| read_val(r, &mut left, 0)).collect()
}

/// A socket whose reads and writes all end by `until`.
struct Timed {
    s: TcpStream,
    until: Instant,
    /// Only looking: don't wait at all.
    look: bool,
}

impl Timed {
    fn left(&self) -> std::io::Result<Duration> {
        let d = self.until.saturating_duration_since(Instant::now());
        if d.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(d) }
    }
}

fn late(e: std::io::Error) -> std::io::Error {
    if e.kind() == ErrorKind::WouldBlock { ErrorKind::TimedOut.into() } else { e }
}

impl Read for Timed {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if self.look {
            return self.s.read(b);
        }
        self.s.set_read_timeout(Some(self.left()?))?;
        self.s.read(b).map_err(late)
    }
}

impl Write for Timed {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.s.set_write_timeout(Some(self.left()?))?;
        self.s.write(b).map_err(late)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.s.flush()
    }
}

enum Wire {
    Plain(Timed),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Timed>>),
}

impl Wire {
    fn sock(&mut self) -> &mut Timed {
        match self {
            Wire::Plain(s) => s,
            Wire::Tls(s) => &mut s.sock,
        }
    }
}

impl Read for Wire {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.read(b),
            Wire::Tls(s) => s.read(b),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Wire::Plain(s) => s.write(b),
            Wire::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Wire::Plain(s) => s.flush(),
            Wire::Tls(s) => s.flush(),
        }
    }
}

/// Why there's no connection. `full`: Redis has all the clients it takes, so
/// the pool waits instead of failing.
pub struct NoConn {
    pub why: String,
    pub full: bool,
}

/// How long a connection may take, and a request on it.
#[derive(Clone, Copy)]
pub struct Times {
    pub connect: Duration,
    pub request: Duration,
}

fn why(e: std::io::Error) -> String {
    match e.kind() {
        ErrorKind::TimedOut => "Redis took too long".into(),
        ErrorKind::UnexpectedEof => "Redis closed the connection".into(),
        _ => e.to_string(),
    }
}

pub struct Conn {
    r: BufReader<Wire>,
    to: Target,
    egress: Option<Egress>,
    times: Times,
    /// Out of step, or closed: nothing more can go on it.
    pub broken: bool,
}

impl Conn {
    /// `egress`: in a fleet, only where the node's owner allows.
    pub fn open(to: &Target, egress: Option<Egress>, times: Times) -> Result<Conn, NoConn> {
        let no = |why: String| NoConn { why, full: false };
        let until = Instant::now() + times.connect;
        let all: Vec<SocketAddr> = (to.host.as_str(), to.port).to_socket_addrs().map_err(|e| no(format!("{}: {e}", to.host)))?.collect();
        let ok: Vec<SocketAddr> = all.into_iter().filter(|a| !crate::fetch::metadata(a.ip()) && egress.as_ref().is_none_or(|e| e.allows(a.ip()))).collect();
        if ok.is_empty() {
            return Err(no(format!("{} isn't allowed (COMBD_POOL_ALLOW)", to.host)));
        }
        let mut last = None;
        let s = ok.iter().find_map(|a| {
            let left = until.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
            TcpStream::connect_timeout(a, left).map_err(|e| last = Some(e)).ok()
        });
        let s = s.ok_or_else(|| no(last.map_or("no address".into(), |e| e.to_string())))?;
        let _ = s.set_nodelay(true);
        let s = Timed { s, until, look: false };
        let wire = if to.tls {
            let name = rustls::pki_types::ServerName::try_from(to.host.clone()).map_err(|_| no("no certificate could be for its host".into()))?;
            Wire::Tls(Box::new(rustls::StreamOwned::new(rustls::ClientConnection::new(to.ca.clone().unwrap_or_else(crate::s3::tls_config), name).map_err(|e| no(e.to_string()))?, s)))
        } else {
            Wire::Plain(s)
        };
        let mut c = Conn { r: BufReader::new(wire), to: to.clone(), egress, times, broken: false };
        let mut hello: Vec<Vec<&str>> = vec![];
        let db = to.db.to_string();
        if let Some(p) = &to.password {
            hello.push(["AUTH"].into_iter().chain(to.user.as_deref()).chain([p.as_str()]).collect());
        }
        hello.push(vec!["SELECT", &db]);
        let (mut out, n) = (vec![], hello.len());
        hello.iter().for_each(|h| encode(h, &mut out));
        let said = c.talk(&out, until, |r| read_all(r, n)).map_err(|(e, _)| no(e.to_string()))?;
        for v in said {
            if let Val::Error(e) = v {
                return Err(NoConn { full: e.contains("max number of clients"), why: e });
            }
        }
        Ok(c)
    }

    /// Send `out`, and `read` its answers. An error says whether any of it
    /// may have gone out, and the connection is done.
    fn talk<T>(&mut self, out: &[u8], until: Instant, read: impl FnOnce(&mut BufReader<Wire>) -> std::io::Result<T>) -> Result<T, (std::io::Error, bool)> {
        self.r.get_mut().sock().until = until;
        let r: std::io::Result<T> = (|| {
            // ponytail: all out, then all in. Redis keeps the answers it can't
            // send yet, so a big batch doesn't lock up; it costs Redis memory.
            self.r.get_mut().write_all(out)?;
            self.r.get_mut().flush()?;
            read(&mut self.r)
        })();
        r.map_err(|e| {
            self.broken = true;
            (e, true)
        })
    }

    /// A source's (`source.rs`): a command of combd's own, that may wait this
    /// long before it's answered.
    pub fn ask(&mut self, cmd: &[&str], wait: Duration) -> Result<Val, String> {
        self.say(cmd)?;
        self.r.get_mut().sock().until = Instant::now() + wait + self.times.request;
        read_most(&mut self.r, &mut MAX_ANSWER.clone(), 0, true).map_err(why)
    }

    /// A source's: send, and don't wait for an answer.
    pub fn say(&mut self, cmd: &[&str]) -> Result<(), String> {
        let mut out = vec![];
        encode(cmd, &mut out);
        let w = self.r.get_mut();
        w.sock().until = Instant::now() + self.times.request;
        w.write_all(&out).and_then(|()| w.flush()).map_err(why)
    }

    /// A source's: what Redis says next, if it does within `wait`.
    pub fn hear(&mut self, wait: Duration) -> Result<Option<Val>, String> {
        self.r.get_mut().sock().until = Instant::now() + wait;
        match self.r.fill_buf() {
            Ok([]) => return Err(why(ErrorKind::UnexpectedEof.into())),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted) => return Ok(None),
            Err(e) => return Err(why(e)),
        }
        // It has begun: the rest has its own time.
        self.r.get_mut().sock().until = Instant::now() + self.times.request;
        read_most(&mut self.r, &mut MAX_ANSWER.clone(), 0, true).map(Some).map_err(why)
    }

    /// Is it still there, with nothing said that wasn't asked for? (Redis
    /// closes connections idle past its `timeout`, and when it restarts.)
    fn alive(&mut self) -> bool {
        if self.broken || !self.r.buffer().is_empty() {
            return false;
        }
        let w = self.r.get_mut();
        if w.sock().s.set_nonblocking(true).is_err() {
            return false;
        }
        w.sock().look = true;
        let quiet = matches!(w.read(&mut [0u8; 1]), Err(e) if e.kind() == ErrorKind::WouldBlock);
        w.sock().look = false;
        quiet && w.sock().s.set_nonblocking(false).is_ok()
    }

    /// One request, and its answer as the cell gets it. `leased`: the holder
    /// has the connection to itself, so its state is its own.
    pub fn exec(&mut self, req: &[u8], leased: bool) -> Vec<u8> {
        let fail = |why: String, sent: bool| json!({ "error": why, "sent": sent }).to_string().into_bytes();
        let binary = combd_sdk::pg::host::is(req);
        if binary && !host::is(req) {
            return crate::pgstmt::refuse(req, "this pool is Redis, not Postgres");
        }
        let ask = match if binary { Ask::resp(req, leased) } else { Ask::parse(req, leased) } {
            Ok(a) => a,
            Err(e) => return fail(e, false),
        };
        // Before anything is sent, a connection that's gone can be replaced.
        // Not a leased one: what its holder did on it is gone too.
        if !self.alive() {
            self.broken = true;
            if leased {
                return fail("the Redis connection was lost".into(), false);
            }
            match Conn::open(&self.to, self.egress.clone(), self.times) {
                Ok(c) => *self = c,
                Err(e) => return fail(format!("can't connect to Redis: {}", e.why), false),
            }
        }
        let mut out = vec![];
        if ask.atomic {
            encode(&["MULTI"], &mut out);
        }
        ask.cmds.iter().for_each(|c| encode(c, &mut out));
        if ask.atomic {
            encode(&["EXEC"], &mut out);
        }
        let n = ask.cmds.len() + if ask.atomic { 2 } else { 0 };
        let until = Instant::now() + self.times.request;
        if binary {
            let read = |r: &mut BufReader<Wire>| {
                let mut kept = Kept(r, vec![host::RESP]);
                read_all(&mut kept, n).map(|_| kept.1)
            };
            return self.talk(&out, until, read).unwrap_or_else(|(e, sent)| fail(why(e), sent));
        }
        let mut said = match self.talk(&out, until, |r| read_all(r, n)) {
            Ok(v) => v,
            Err((e, sent)) => {
                return fail(why(e), sent);
            }
        };
        let results = if ask.atomic {
            match said.pop() {
                Some(Val::List(l)) => Json::Array(l.into_iter().map(Val::json).collect()),
                Some(Val::Nil) => Json::Null,
                // One was refused as it was queued, so none ran: say which.
                Some(Val::Error(e)) => {
                    let why = said.into_iter().find_map(|v| if let Val::Error(e) = v { Some(e) } else { None });
                    return fail(why.unwrap_or(e), false);
                }
                _ => {
                    self.broken = true;
                    return fail("Redis answered EXEC with something else".into(), true);
                }
            }
        } else {
            Json::Array(said.into_iter().map(Val::json).collect())
        };
        let answer = json!({ "results": results }).to_string().into_bytes();
        if answer.len() > MAX_ANSWER {
            return fail("the answer is over 16 MB".into(), true);
        }
        answer
    }

    /// As new, for the next holder: no transaction, no watched keys, and the
    /// pool's own database. (Nothing else a lease may do stays: `check`.)
    pub fn reset(&mut self) -> bool {
        let db = self.to.db.to_string();
        let mut out = vec![];
        encode(&["DISCARD"], &mut out); // an error outside a MULTI, which is fine
        encode(&["UNWATCH"], &mut out);
        encode(&["SELECT", &db], &mut out);
        let ok = |v: Option<&Val>| !matches!(v, None | Some(Val::Error(_)));
        let good = !self.broken && self.talk(&out, Instant::now() + self.times.request, |r| read_all(r, 3)).is_ok_and(|v| ok(v.get(1)) && ok(v.get(2)));
        self.broken |= !good;
        good
    }
}

#[cfg(test)]
#[path = "tests/redis.rs"]
mod tests;
