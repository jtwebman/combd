//! Redis, through a pool the host runs (`[pool.<name>]` with `module =
//! "combd:redis"`, and this process among its `callers`). The cell waits,
//! paused; it never holds a socket or a password.
//!
//! ```ignore
//! use combd_sdk::redis::{atomic, cmd, pipe};
//!
//! cmd("SET").arg(key).arg(value).arg("EX").arg(60).send("cache")?;
//! let hit = cmd("GET").arg(key).send("cache")?.text();      // None: no such key
//!
//! // Several in one round trip, and all or nothing:
//! let both = pipe().cmd(cmd("GET").arg("a")).cmd(cmd("GET").arg("b")).send("cache")?;
//! atomic().cmd(cmd("INCR").arg("n")).cmd(cmd("EXPIRE").arg("n").arg(60)).send("cache")?;
//! ```
//!
//! In a `cell_async!` handler, use `wait(..).await` for `send(..)`: other
//! requests run meanwhile. What needs a connection of its own (`WATCH`,
//! `BLPOP`) goes on a [`Session`].
//!
//! combd never sends a command twice by itself. [`Error::sent`] says whether
//! one that failed may have run anyway.

use crate::{json, Value};

/// Something a command takes: text, bytes, or a number.
pub trait Arg {
    fn arg(self) -> Value;
}

macro_rules! args {
    ($($t:ty),*) => { $(impl Arg for $t { fn arg(self) -> Value { json!(self) } })* };
}
args!(&str, &String, String, i32, i64, u32, u64, usize);

impl Arg for f64 {
    fn arg(self) -> Value {
        // (JSON has no infinity; Redis does, by this name.)
        if self.is_finite() { json!(self) } else { json!(self.to_string()) }
    }
}
impl Arg for &[u8] {
    fn arg(self) -> Value {
        match std::str::from_utf8(self) {
            Ok(s) => json!(s),
            Err(_) => json!({ "b64": base64(self) }),
        }
    }
}
impl Arg for Vec<u8> {
    fn arg(self) -> Value {
        self.as_slice().arg()
    }
}
impl Arg for &Vec<u8> {
    fn arg(self) -> Value {
        self.as_slice().arg()
    }
}

/// One command.
#[derive(Clone, Debug)]
#[must_use = "it isn't sent until `send` or `wait`"]
pub struct Cmd(Vec<Value>);

pub fn cmd(name: &str) -> Cmd {
    Cmd(vec![json!(name)])
}

impl Cmd {
    pub fn arg(mut self, a: impl Arg) -> Cmd {
        self.0.push(a.arg());
        self
    }

    /// One after another: `cmd("DEL").args(keys)`.
    pub fn args<A: Arg>(mut self, all: impl IntoIterator<Item = A>) -> Cmd {
        self.0.extend(all.into_iter().map(Arg::arg));
        self
    }

    /// Run it on pool `db`, holding up the cell until the answer is in.
    pub fn send(self, db: &str) -> Result<Reply, Error> {
        one(pipe().cmd(self).send(db)?)
    }

    /// The same, letting other requests on the instance run meanwhile.
    pub async fn wait(self, db: &str) -> Result<Reply, Error> {
        one(pipe().cmd(self).wait(db).await?)
    }
}

/// A command Redis refused is an error when it's alone.
fn one(all: Option<Vec<Reply>>) -> Result<Reply, Error> {
    match all.and_then(|a| a.into_iter().next()) {
        Some(Reply::Refused(message)) => Err(Error { message, sent: true }),
        Some(r) => Ok(r),
        None => Err(Error { message: "no answer".into(), sent: true }),
    }
}

/// Several commands in one round trip.
#[derive(Clone, Debug)]
#[must_use = "it isn't sent until `send` or `wait`"]
pub struct Batch {
    cmds: Vec<Vec<Value>>,
    atomic: bool,
}

/// Commands that go out together. Other clients' may run between them, and
/// one that's refused doesn't stop the rest.
pub fn pipe() -> Batch {
    Batch { cmds: vec![], atomic: false }
}

/// The same between `MULTI` and `EXEC`: nothing runs between them. (As ever
/// in Redis, one that fails as it runs doesn't undo the others.)
pub fn atomic() -> Batch {
    Batch { cmds: vec![], atomic: true }
}

impl Batch {
    pub fn cmd(mut self, c: Cmd) -> Batch {
        self.cmds.push(c.0);
        self
    }

    /// Each command's answer, in order. `None`: atomic, and a key this
    /// session `WATCH`ed changed, so nothing ran.
    pub fn send(self, db: &str) -> Result<Option<Vec<Reply>>, Error> {
        unpack(&crate::pg::raw(self.pack(Some(db))?.as_bytes()))
    }

    pub async fn wait(self, db: &str) -> Result<Option<Vec<Reply>>, Error> {
        let msg = self.pack(Some(db))?;
        unpack(&crate::task::ask_pool(msg, None).await.map_err(unsent)?)
    }

    fn pack(self, db: Option<&str>) -> Result<String, Error> {
        let mut v = json!({ "cmds": self.cmds, "atomic": self.atomic });
        if let Some(db) = db {
            v["db"] = json!(db);
        }
        let msg = crate::to_json(&v);
        if msg.len() > crate::MAX_BIG { Err(unsent("too large: a request to Redis is at most 10 MB".into())) } else { Ok(msg) }
    }
}

fn unsent(message: String) -> Error {
    Error { message, sent: false }
}

/// A connection to itself, in a `cell_async!` handler: for `WATCH` and
/// `atomic`, for `BLPOP`, for `SELECT`. It goes back to the pool, as new,
/// when it's dropped or the request ends.
pub struct Session(crate::task::pg::Session);

impl Session {
    pub async fn open(db: &str) -> Result<Session, Error> {
        crate::task::pg::open(db).await.map(Session).map_err(unsent)
    }

    pub async fn run(&mut self, c: Cmd) -> Result<Reply, Error> {
        one(self.run_all(pipe().cmd(c)).await?)
    }

    pub async fn run_all(&mut self, b: Batch) -> Result<Option<Vec<Reply>>, Error> {
        let msg = b.pack(None)?;
        unpack(&crate::task::ask_pool(msg, Some(&mut self.0)).await.map_err(unsent)?)
    }

    /// As [`resp`], on this connection.
    pub async fn resp(&mut self, cmds: &[u8], atomic: bool) -> Result<Vec<u8>, Error> {
        came(crate::task::ask_pool(host::pack("", cmds, atomic)?, Some(&mut self.0)).await.map_err(unsent)?)
    }
}

/// For a library that speaks Redis's protocol (RESP2) itself: `cmds` is one
/// command after another in it, and the answers are as they came, one after
/// another. With `atomic`, the host puts `MULTI` and `EXEC` around them, and
/// their answers are there too. The same commands are allowed, and the same
/// limits hold. It's an `Err` when there's no answer from Redis: one that says
/// no to a command is among the answers.
pub async fn resp(db: &str, cmds: &[u8], atomic: bool) -> Result<Vec<u8>, Error> {
    came(crate::task::ask_pool(host::pack(db, cmds, atomic)?, None).await.map_err(unsent)?)
}

fn came(mut answer: Vec<u8>) -> Result<Vec<u8>, Error> {
    // (Postgres's own form of an error. Redis's words never begin so.)
    if answer.starts_with(&[host::RESP, 1]) {
        return Err(unsent("this pool isn't Redis".into()));
    }
    if answer.first() == Some(&host::RESP) {
        answer.remove(0);
        return Ok(answer);
    }
    match unpack(&answer) {
        // What a combd without this says to it.
        Err(e) if e.message.contains("name a database binding") || e.message.starts_with("want JSON") => Err(unsent("this needs combd 0.2.1: a node here is older, so update it".into())),
        r => Err(r.err().unwrap_or(Error { message: "no answer".into(), sent: true })),
    }
}

/// The form `resp` asks in, for combd itself too. It begins as a request to
/// Postgres in its own bytes does (`pg::host`), so it finds its pool the same
/// way: 1, what kind, the pool's name after its length, then the commands. An
/// answer is 1, then what Redis said, or JSON if it's combd that says no.
#[doc(hidden)]
pub mod host {
    pub const RESP: u8 = 1;
    /// (Postgres's kinds are below these.)
    const CMDS: u8 = 16;
    const ATOMIC: u8 = 17;

    pub fn is(b: &[u8]) -> bool {
        b.first() == Some(&RESP) && matches!(b.get(1), Some(&CMDS | &ATOMIC))
    }

    pub(super) fn pack(db: &str, cmds: &[u8], atomic: bool) -> Result<Vec<u8>, super::Error> {
        let len = (db.len() as i32).to_be_bytes();
        let msg = [&[RESP, if atomic { ATOMIC } else { CMDS }][..], &len, db.as_bytes(), cmds].concat();
        if msg.len() > crate::MAX_BIG { Err(super::unsent("too large: a request to Redis is at most 10 MB".into())) } else { Ok(msg) }
    }

    /// Is it atomic, and its commands.
    pub fn request(b: &[u8]) -> Option<(bool, &[u8])> {
        let len = u32::from_be_bytes(b.get(2..6)?.try_into().ok()?) as usize;
        is(b).then_some((b[1] == ATOMIC, b[6..].get(len..)?))
    }
}

/// What Redis says to one command.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// No such key.
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Reply>),
    /// Redis refused this one, and says why.
    Refused(String),
}

impl Reply {
    fn read(v: &Value) -> Reply {
        match v {
            Value::Null => Reply::Nil,
            Value::Array(l) => Reply::List(l.iter().map(Reply::read).collect()),
            Value::String(s) => Reply::Bytes(s.clone().into_bytes()),
            Value::Object(o) => match (o.get("b64").and_then(Value::as_str), o.get("error").and_then(Value::as_str)) {
                (Some(b), _) => Reply::Bytes(unbase64(b)),
                (_, e) => Reply::Refused(e.unwrap_or_default().into()),
            },
            v => v.as_i64().map_or(Reply::Nil, Reply::Int),
        }
    }

    pub fn is_nil(&self) -> bool {
        *self == Reply::Nil
    }

    /// Text, or a number as text. `None`: no such key, or not text.
    pub fn text(&self) -> Option<String> {
        match self {
            Reply::Bytes(b) => String::from_utf8(b.clone()).ok(),
            Reply::Int(n) => Some(n.to_string()),
            _ => None,
        }
    }

    /// A number, also where Redis gives it as text (`GET`).
    pub fn int(&self) -> Option<i64> {
        match self {
            Reply::Int(n) => Some(*n),
            _ => self.text()?.parse().ok(),
        }
    }

    pub fn bytes(self) -> Option<Vec<u8>> {
        match self {
            Reply::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// A list's values; none for anything else.
    pub fn list(self) -> Vec<Reply> {
        match self {
            Reply::List(l) => l,
            _ => vec![],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub message: String,
    /// Some of it may have run.
    pub sent: bool,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

fn unpack(answer: &[u8]) -> Result<Option<Vec<Reply>>, Error> {
    let v: Value = serde_json::from_slice(answer).unwrap_or(Value::Null);
    match v.get("results") {
        Some(Value::Array(l)) => Ok(Some(l.iter().map(Reply::read).collect())),
        Some(Value::Null) => Ok(None),
        // Not told whether it went out: say it may have.
        _ => Err(Error { message: v["error"].as_str().unwrap_or("no answer").into(), sent: v["sent"].as_bool().unwrap_or(true) }),
    }
}

const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn base64(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub(crate) fn unbase64(s: &str) -> Vec<u8> {
    let (mut out, mut n, mut bits) = (vec![], 0u32, 0);
    for v in s.bytes().filter_map(|c| ABC.iter().position(|&a| a == c)) {
        n = n << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_answers() {
        let c = cmd("SET").arg("k").arg(&b"\xff\0"[..]).arg(5u64).arg(1.5).arg(f64::INFINITY).args(["a", "b"]);
        let v: Value = serde_json::from_str(&atomic().cmd(c).pack(Some("cache")).unwrap()).unwrap();
        assert_eq!(v, json!({ "db": "cache", "atomic": true, "cmds": [["SET", "k", { "b64": "/wA=" }, 5, 1.5, "inf", "a", "b"]] }));
        let r = unpack(br#"{"results":["x",null,7,{"b64":"/wA="},["1",{"error":"WRONGTYPE"}]]}"#).unwrap().unwrap();
        assert_eq!((r[0].text().as_deref(), r[1].is_nil(), r[2].int(), r[3].clone().bytes()), (Some("x"), true, Some(7), Some(vec![0xff, 0])));
        assert_eq!(r[4].clone().list(), [Reply::Bytes(b"1".to_vec()), Reply::Refused("WRONGTYPE".into())]);
        assert_eq!(unpack(br#"{"results":null}"#), Ok(None), "a watched key changed");
        assert_eq!(unpack(br#"{"error":"no","sent":false}"#), Err(unsent("no".into())));
        assert!(unpack(b"").unwrap_err().sent && one(Some(vec![Reply::Refused("x".into())])).is_err());
        assert!(!pipe().cmd(cmd("SET").arg("x".repeat(crate::MAX_BIG))).pack(None).unwrap_err().sent);
        // In its own protocol, it finds its pool as a statement does.
        let msg = host::pack("cache", b"*1\r\n$4\r\nPING\r\n", true).unwrap();
        assert_eq!((crate::pg::host::db(&msg), host::request(&msg)), (Some("cache"), Some((true, &b"*1\r\n$4\r\nPING\r\n"[..]))));
        assert!((0..11).all(|n| host::request(&msg[..n]).is_none()) && !host::is(&[1, 0]) && !host::is(b"{"));
        assert!(!host::pack("", &vec![0; crate::MAX_BIG], false).unwrap_err().sent);
        assert_eq!(came(b"\x01+OK\r\n".to_vec()), Ok(b"+OK\r\n".to_vec()));
        assert!(!came(crate::pg::host::error(&crate::pg::Error::default())).unwrap_err().sent);
        assert_eq!(came(br#"{"error":"no","sent":false}"#.to_vec()), Err(unsent("no".into())));
        assert!(came(vec![]).unwrap_err().sent && !came(br#"{"error":"want JSON: x","sent":false}"#.to_vec()).unwrap_err().sent);
        for n in 0..70 {
            let b: Vec<u8> = (0..n).map(|i| (i * 37 + 200) as u8).collect();
            assert_eq!(unbase64(&base64(&b)), b);
        }
    }
}
