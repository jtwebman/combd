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

use crate::Value;

/// A request, put together, then sent with `send` or `wait`.
#[derive(Clone, Debug)]
#[must_use = "it isn't sent until `send` or `wait`"]
pub struct Fetch {
    method: String,
    url: String,
    sidecar: Option<String>,
    headers: Vec<(String, String)>,
    timeout_ms: Option<u64>,
    redirects: Option<u32>,
    body: Vec<u8>,
}

impl Fetch {
    pub fn new(method: &str, url: &str) -> Fetch {
        Fetch { method: method.into(), url: url.into(), sidecar: None, headers: vec![], timeout_ms: None, redirects: None, body: vec![] }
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

    /// How long it may take in all, redirects included (30 s if not said, 5
    /// minutes at most, and never past the process's own `timeout_ms`).
    pub fn timeout_ms(mut self, ms: u64) -> Fetch {
        self.timeout_ms = Some(ms);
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
        if msg.len() > MAX_ASK {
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
        if msg.len() > MAX_ASK {
            return Err(too_large());
        }
        match crate::task::ask_fetch(msg).await {
            Ok(out) => unpack(out),
            Err(message) => Err(Error { kind: Kind::Busy, message, sent: false }),
        }
    }

    fn pack(&self) -> Vec<u8> {
        let mut v = crate::json!({ "method": self.method, "url": self.url, "headers": self.headers });
        if let Some(n) = &self.sidecar {
            v["sidecar"] = n.as_str().into();
        }
        if let Some(ms) = self.timeout_ms {
            v["timeout_ms"] = ms.into();
        }
        if let Some(n) = self.redirects {
            v["redirects"] = n.into();
        }
        let mut out = crate::to_json(&v).into_bytes();
        out.push(b'\n');
        out.extend_from_slice(&self.body);
        out
    }
}

/// The host's own limit. Over it, it would crash the cell.
const MAX_ASK: usize = (10 << 20) + (64 << 10);

fn too_large() -> Error {
    Error { kind: Kind::Bad, message: "too large: a body is at most 10 MB".into(), sent: false }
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

fn unpack(mut out: Vec<u8>) -> Result<Answer, Error> {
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
        let a = unpack(b"{\"status\":200,\"headers\":[[\"x-a\",\"1\"]],\"url\":\"https://a.com/y\"}\n\n\0\xff".to_vec()).unwrap();
        assert_eq!((a.status, a.header("X-A"), a.url.as_str(), &a.body[..]), (200, Some("1"), "https://a.com/y", &b"\n\0\xff"[..]));
        assert_eq!(a.json(), Value::Null);
        let e = unpack(b"{\"error\":\"no\",\"kind\":\"denied\",\"sent\":false}".to_vec()).unwrap_err();
        assert_eq!((e.kind, e.to_string().as_str(), e.sent), (Kind::Denied, "no", false));
        assert!(unpack(vec![]).unwrap_err().sent, "when in doubt, it may have gone out");
    }
}
