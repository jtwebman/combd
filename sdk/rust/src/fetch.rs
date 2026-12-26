//! HTTP requests to the outside, to the hosts the process's `fetch` list
//! allows in `combd.toml`. The host makes the request; the cell waits,
//! paused.
//!
//! ```ignore
//! use combd_sdk::{fetch::Fetch, json};
//!
//! let answer = Fetch::post("https://api.example.com/v1/charges")
//!     .header("authorization", &format!("Bearer {key}"))
//!     .json(&json!({ "amount": 500 }))
//!     .send()?;                 // in a `cell_async!` handler: .wait().await?
//! if answer.status == 200 {
//!     let id = answer.json()["id"].clone();
//! }
//! ```
//!
//! An error is a request that got no answer; a 404 or a 500 is an answer.
//! combd never sends a request twice by itself, and [`Error::sent`] says
//! whether the other end may have acted on one that failed: send one that
//! changes something again only if that's safe there (an idempotency key).
//!
//! `send` and `wait` hold both bodies whole. A large one, or an answer that
//! goes on (events, a feed), goes as it comes with
//! [`Fetch::open`], or [`Fetch::open_async`] in a `cell_async!` handler:
//!
//! ```ignore
//! let up = Fetch::new("PUT", &url).streamed(None).open();
//! // (Cut off, this returns, and drops `up`: the server knows it isn't whole.)
//! while let Some(bytes) = stream::read()? {
//!     if up.write(&bytes).is_err() {
//!         break; // it's over: `answer` says how
//!     }
//! }
//! let head = up.answer()?; // which also says that was all of the body
//! while let Some(bytes) = up.read()? { /* ... */ }
//! ```
//!
//! What only passes through needn't: [`Open::pipe_body`] sends the client's
//! body on, and [`Open::pipe_answer`] the answer.

use crate::stream::Gone;
use crate::{Response, Value};

/// A request, put together, then sent with `send` or `wait`.
#[derive(Clone, Debug)]
#[must_use = "it isn't sent until `send` or `wait`"]
pub struct Fetch {
    method: String,
    url: String,
    sidecar: Option<String>,
    headers: Vec<(String, String)>,
    timeout_ms: Option<u64>,
    connect_timeout_ms: Option<u64>,
    redirects: Option<u32>,
    body: Vec<u8>,
    stream: Option<Option<u64>>,
}

impl Fetch {
    pub fn new(method: &str, url: &str) -> Fetch {
        Fetch { method: method.into(), url: url.into(), sidecar: None, headers: vec![], timeout_ms: None, connect_timeout_ms: None, redirects: None, body: vec![], stream: None }
    }

    pub fn get(url: &str) -> Fetch {
        Fetch::new("GET", url)
    }

    pub fn post(url: &str) -> Fetch {
        Fetch::new("POST", url)
    }

    /// Ask the sidecar of this name, which the node's operator set up. The
    /// URL is then only a path: `Fetch::post("/rank").sidecar("recommender")`.
    /// The process's `fetch` list must have `sidecar:recommender`.
    pub fn sidecar(mut self, name: &str) -> Fetch {
        self.sidecar = Some(name.into());
        self
    }

    /// One more header. (`host` and those that frame the message are the
    /// host's to set.)
    pub fn header(mut self, name: &str, value: &str) -> Fetch {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// At most 10 MB.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Fetch {
        self.body = body.into();
        self
    }

    /// A JSON body, and the header that says so.
    pub fn json(self, v: &Value) -> Fetch {
        self.header("content-type", "application/json").body(crate::to_json(v))
    }

    /// Its body is written as it goes ([`Open::write`]), in place of
    /// [`body`](Fetch::body), for `open` and `open_async`. Say how long it
    /// will be if you know: some servers (S3) take no body without that, and
    /// one that ends short or runs over then fails.
    pub fn streamed(mut self, length: Option<u64>) -> Fetch {
        self.stream = Some(length);
        self
    }

    /// How long it may take in all, redirects included (30 s if not said, 5
    /// minutes at most, and never past the process's own `timeout_ms`). With
    /// `open`, how long each wait for the server may be: to connect, for the
    /// answer's head, for its next bytes.
    pub fn timeout_ms(mut self, ms: u64) -> Fetch {
        self.timeout_ms = Some(ms);
        self
    }

    /// How long connecting may take, with DNS and TLS, within `timeout_ms`:
    /// so a server that's gone is known soon, and a slow answer has its time.
    pub fn connect_timeout_ms(mut self, ms: u64) -> Fetch {
        self.connect_timeout_ms = Some(ms);
        self
    }

    /// How many redirects to follow (5 if not said, 10 at most). 0: the
    /// redirect is the answer.
    pub fn redirects(mut self, n: u32) -> Fetch {
        self.redirects = Some(n);
        self
    }

    /// Send it, and wait for the answer. In a `cell_async!` handler this
    /// holds up every request on the instance: use [`wait`](Fetch::wait).
    #[cfg(target_arch = "wasm32")]
    pub fn send(self) -> Result<Answer, Error> {
        let msg = self.pack();
        if msg.len() > crate::MAX_BIG {
            return Err(too_large());
        }
        let n = unsafe { crate::host::fetch(msg.as_ptr(), msg.len() as u32) };
        drop(msg);
        let mut out = vec![0u8; n as usize];
        let got = unsafe { crate::host::pg_read(out.as_mut_ptr(), n) } as usize;
        out.truncate(got);
        unpack(out)
    }

    /// Send it, letting the instance's other requests run until the answer
    /// is in. Dropped, it stops and its connection closes. (What went out
    /// before that may still have arrived.)
    pub async fn wait(self) -> Result<Answer, Error> {
        let msg = self.pack();
        if msg.len() > crate::MAX_BIG {
            return Err(too_large());
        }
        match crate::task::ask_fetch(msg).await {
            Ok(out) => unpack(out),
            Err(message) => Err(Error { kind: Kind::Busy, message, sent: false }),
        }
    }

    /// Send it, and have its answer as it comes. In a `cell_async!` handler,
    /// use [`open_async`](Fetch::open_async). An object can't: it holds its
    /// storage while it waits.
    pub fn open(self) -> Open {
        let msg = self.pack();
        Open { h: if msg.len() > crate::MAX_BIG { 0 } else { host::open(&msg) } }
    }

    /// [`open`](Fetch::open), letting the instance's other requests run.
    pub async fn open_async(self) -> crate::task::fetch::Open {
        crate::task::fetch::open(self.pack()).await
    }

    fn pack(&self) -> Vec<u8> {
        let mut v = crate::json!({ "method": self.method, "url": self.url, "headers": self.headers });
        if let Some(n) = &self.sidecar {
            v["sidecar"] = n.as_str().into();
        }
        if let Some(ms) = self.timeout_ms {
            v["timeout_ms"] = ms.into();
        }
        if let Some(ms) = self.connect_timeout_ms {
            v["connect_timeout_ms"] = ms.into();
        }
        if let Some(n) = self.redirects {
            v["redirects"] = n.into();
        }
        if let Some(length) = self.stream {
            v["stream"] = length.map_or(true.into(), Value::from);
        }
        let mut out = crate::to_json(&v).into_bytes();
        out.push(b'\n');
        out.extend_from_slice(&self.body);
        out
    }
}

fn too_large() -> Error {
    Error { kind: Kind::Bad, message: "too large: a body is at most 10 MB".into(), sent: false }
}

/// A fetch at work, its bodies streams. Dropped, it stops, and its
/// connection closes. A client that hangs up stops its request's, too.
#[must_use = "dropped, it stops"]
pub struct Open {
    /// 0: it was refused, and there's none.
    h: u64,
}

impl Open {
    /// More of the request's body. It waits while the server is behind.
    /// `Gone`: the server takes no more of it, and `answer` says how it went.
    pub fn write(&self, bytes: &[u8]) -> Result<(), Gone> {
        if self.h != 0 && bytes.chunks(1 << 20).all(|b| host::write(self.h, b)) { Ok(()) } else { Err(Gone) }
    }

    /// That was all of the request's body. The answer's status and headers,
    /// once they're here; `read` gives its body ([`Answer::body`] is empty).
    pub fn answer(&self) -> Result<Answer, Error> {
        if self.h == 0 {
            return Err(refused());
        }
        host::end(self.h);
        unpack(host::answer(self.h))
    }

    /// The next bytes of the answer's body, up to 64 KB. `None`: that was all
    /// of it. `Gone`: it was cut off, and what came isn't all.
    pub fn read(&self) -> Result<Option<Vec<u8>>, Gone> {
        match host::read(self.h, 64 << 10) {
            Some(b) if b.is_empty() => Ok(None),
            Some(b) => Ok(Some(b)),
            None => Err(Gone),
        }
    }

    /// The rest of the client's body goes to the server as it comes, in place
    /// of [`write`](Open::write), and so does its end: the cell holds none of
    /// it. `answer` is next. `Gone`: the client is, or the server takes no
    /// more, or the process has no `stream_mb`.
    pub fn pipe_body(&self) -> Result<(), Gone> {
        if host::pipe_body(self.h) { Ok(()) } else { Err(Gone) }
    }

    /// Answer the client with `head`'s status and headers, and the rest of
    /// this answer's body as it comes. Return it from the handler: it goes on
    /// when the cell is done, which holds none of it. If it breaks off here,
    /// it does there. (For a process with `stream_mb`.)
    pub fn pipe_answer(self, head: Response) -> Response {
        let _ = crate::stream::start(head);
        host::pipe_answer(self.h);
        unpiped()
    }
}

/// What a client gets only if its answer never began, so nothing was piped.
pub(crate) fn unpiped() -> Response {
    Response::text(500, "an answer is piped only in a process with stream_mb\n")
}

impl Drop for Open {
    fn drop(&mut self) {
        if self.h != 0 {
            host::close(self.h);
        }
    }
}

pub(crate) fn refused() -> Error {
    Error { kind: Kind::Bad, message: "it can't be opened: its body is over 10 MB (write it), its request has 100 open, or it's an object's".into(), sent: false }
}

#[cfg(target_arch = "wasm32")]
mod host {
    use crate::host::*;

    fn taken(n: i32) -> Option<Vec<u8>> {
        let mut b = vec![0; usize::try_from(n).ok()?];
        if n > 0 {
            let got = unsafe { pg_read(b.as_mut_ptr(), n as u32) };
            b.truncate(got as usize);
        }
        Some(b)
    }
    pub fn open(msg: &[u8]) -> u64 {
        unsafe { fetch_open(msg.as_ptr(), msg.len() as u32) }
    }
    pub fn write(h: u64, b: &[u8]) -> bool {
        unsafe { fetch_write(h, b.as_ptr(), b.len() as u32) >= 0 }
    }
    pub fn end(h: u64) {
        unsafe { fetch_end(h) };
    }
    pub fn answer(h: u64) -> Vec<u8> {
        taken(unsafe { fetch_answer(h) }).unwrap_or_default()
    }
    pub fn read(h: u64, cap: u32) -> Option<Vec<u8>> {
        taken(unsafe { fetch_read(h, cap) })
    }
    pub fn close(h: u64) {
        unsafe { fetch_close(h) };
    }
    pub fn pipe_body(h: u64) -> bool {
        unsafe { crate::host::pipe_body(h) >= 0 }
    }
    // (If it can't be, the client's answer breaks off, so nobody need ask.)
    pub fn pipe_answer(h: u64) {
        unsafe { crate::host::pipe_answer(h) };
    }
}

/// Off the host (an app's own tests): it's refused.
#[cfg(not(target_arch = "wasm32"))]
mod host {
    pub fn open(_: &[u8]) -> u64 {
        0
    }
    pub fn write(_: u64, _: &[u8]) -> bool {
        false
    }
    pub fn end(_: u64) {}
    pub fn answer(_: u64) -> Vec<u8> {
        vec![]
    }
    pub fn read(_: u64, _: u32) -> Option<Vec<u8>> {
        None
    }
    pub fn close(_: u64) {}
    pub fn pipe_body(_: u64) -> bool {
        false
    }
    pub fn pipe_answer(_: u64) {}
}

/// What the other end said, whatever its status.
#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    /// Names in lower case, in the order they came.
    pub headers: Vec<(String, String)>,
    /// Where it came from, after any redirects.
    pub url: String,
    pub body: Vec<u8>,
}

impl Answer {
    /// The first header of this name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The body as text (bytes that aren't become `�`).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body as JSON; `null` if it isn't.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// Why there's no answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// The request makes no sense, or is too large.
    Bad,
    /// The host isn't in the process's `fetch` list, or is on a private
    /// network its node's owner doesn't allow; or the node has no such
    /// sidecar for this app.
    Denied,
    /// Too many at once, or a second: try again later.
    Busy,
    Timeout,
    /// No connection, a bad certificate, an answer cut short...
    Failed,
}

#[derive(Clone, Debug)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    /// Some of the request went out, so the other end may have acted on it.
    pub sent: bool,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub(crate) fn unpack(mut out: Vec<u8>) -> Result<Answer, Error> {
    let end = out.iter().position(|&b| b == b'\n');
    let v: Value = serde_json::from_slice(&out[..end.unwrap_or(out.len())]).unwrap_or(Value::Null);
    let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let Some(status) = v["status"].as_u64() else {
        let kind = match v["kind"].as_str() {
            Some("bad") => Kind::Bad,
            Some("denied") => Kind::Denied,
            Some("busy") => Kind::Busy,
            Some("timeout") => Kind::Timeout,
            _ => Kind::Failed,
        };
        // Not told: say it may have.
        return Err(Error { kind, message: text("error"), sent: v["sent"].as_bool().unwrap_or(true) });
    };
    let headers = v["headers"].as_array().into_iter().flatten().filter_map(|h| Some((h[0].as_str()?.to_string(), h[1].as_str()?.to_string()))).collect();
    let url = text("url");
    out.drain(..end.map_or(out.len(), |e| e + 1));
    Ok(Answer { status: status as u16, headers, url, body: out })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_and_its_answers() {
        let f = Fetch::post("https://a.com/x").header("x-k", "a\"b").json(&crate::json!({ "n": 1 })).timeout_ms(5).redirects(0);
        let msg = f.pack();
        let (head, body) = msg.split_at(msg.iter().position(|&b| b == b'\n').unwrap());
        let head: Value = serde_json::from_slice(head).unwrap();
        assert_eq!(head, crate::json!({ "method": "POST", "url": "https://a.com/x", "headers": [["x-k", "a\"b"], ["content-type", "application/json"]], "timeout_ms": 5, "redirects": 0 }));
        assert_eq!(body, b"\n{\"n\":1}");
        let msg = Fetch::get("/x").sidecar("rec").pack();
        assert_eq!(serde_json::from_slice::<Value>(&msg).unwrap(), crate::json!({ "method": "GET", "url": "/x", "sidecar": "rec", "headers": [] }));
        for (length, says) in [(None, crate::json!(true)), (Some(9), crate::json!(9))] {
            let msg = Fetch::new("PUT", "/x").streamed(length).pack();
            assert_eq!(serde_json::from_slice::<Value>(&msg).unwrap()["stream"], says);
        }
        let a = unpack(b"{\"status\":200,\"headers\":[[\"x-a\",\"1\"]],\"url\":\"https://a.com/y\"}\n\n\0\xff".to_vec()).unwrap();
        assert_eq!((a.status, a.header("X-A"), a.url.as_str(), &a.body[..]), (200, Some("1"), "https://a.com/y", &b"\n\0\xff"[..]));
        assert_eq!(a.json(), Value::Null);
        let e = unpack(b"{\"error\":\"no\",\"kind\":\"denied\",\"sent\":false}".to_vec()).unwrap_err();
        assert_eq!((e.kind, e.to_string().as_str(), e.sent), (Kind::Denied, "no", false));
        assert!(unpack(vec![]).unwrap_err().sent, "when in doubt, it may have gone out");
    }
}
