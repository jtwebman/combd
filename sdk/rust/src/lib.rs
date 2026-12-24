//! Write a combd app in Rust. A process gets a request and gives back a
//! response; a durable object also has its own SQLite database, which
//! commits with the request (an answer goes out only once its writes are
//! safe).
//!
//! ```ignore
//! use combd_sdk::{cell, sql, Request, Response};
//!
//! fn handle(req: Request) -> Response {
//!     match (req.method, req.path) {
//!         ("POST", "/incr") => {
//!             sql::run("CREATE TABLE IF NOT EXISTS n (v INTEGER)", &[]).unwrap();
//!             sql::run("INSERT INTO n VALUES (1)", &[]).unwrap();
//!             let rows = sql::run("SELECT count(*) FROM n", &[]).unwrap();
//!             Response::json(200, &combd_sdk::json!({ "count": rows[0][0] }))
//!         }
//!         _ => Response::text(404, "not found"),
//!     }
//! }
//!
//! cell!(handle);
//! ```
//!
//! Build it for `wasm32-unknown-unknown` (`combd build` does), and name its
//! processes in `combd.toml`.

pub use serde_json::{json, Value};

pub mod db;
pub mod fetch;
pub mod redis;
pub mod stream;
pub mod task;
pub mod ws;

/// JSON text, written straight into a buffer: `Value::to_string()` goes
/// through `Display` (a `fmt` call and an io adapter per piece), several
/// times slower.
pub fn to_json(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// A request, as the host hands it over: `<kind> <METHOD> <path>[ <body>]`,
/// or from the internet, with its headers:
/// `<kind> <METHOD> <path>\n<name>: <value>\n...\n\n<body>`.
/// `kind` is `api` for a stateless process and `do` for a durable object
/// (then `path` is what's after the object's id in the route). Events come
/// the same way, with their own methods: `ALARM` (an alarm fired), `TICK`,
/// and for WebSockets `WSOPEN`, `WSMSG`, `WSBIN`, `WSCLOSE`, which
/// [`ws::event`] reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Request<'a> {
    pub kind: &'a str,
    pub method: &'a str,
    /// With its query string, if any (`query` reads it).
    pub path: &'a str,
    /// Its headers, a `<name>: <value>` a line: see `header`. Empty for a
    /// `call`, a `send`, and the host's own events.
    pub head: &'a str,
    /// The body as text; empty if it isn't text (UTF-8): see `bytes`.
    pub body: &'a str,
    /// The body as it came, any bytes.
    pub bytes: &'a [u8],
}

impl<'a> Request<'a> {
    pub fn parse(line: &'a (impl AsRef<[u8]> + ?Sized)) -> Request<'a> {
        let mut parts = line.as_ref().splitn(3, |&b| b == b' ');
        let mut next = || parts.next().unwrap_or_default();
        let text = |b| std::str::from_utf8(b).unwrap_or("");
        let (kind, method, rest) = (text(next()), text(next()), next());
        // A path has no space or line break in it: the first says what's next.
        let end = rest.iter().position(|b| matches!(b, b' ' | b'\n')).unwrap_or(rest.len());
        let (path, after) = (text(&rest[..end]), rest.get(end + 1..).unwrap_or(&[]));
        let (head, bytes) = if rest.get(end) == Some(&b'\n') {
            let at = after.windows(2).position(|w| w == b"\n\n").unwrap_or(after.len());
            (text(&after[..at]), after.get(at + 2..).unwrap_or(&[]))
        } else {
            ("", after)
        };
        Request { kind, method, path, head, body: text(bytes), bytes }
    }

    /// Its headers, in the order they came, names in lower case. The host
    /// leaves out those about the connection.
    pub fn headers(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.head.lines().filter_map(|l| l.split_once(':')).map(|(n, v)| (n, v.trim()))
    }

    /// Header `name` (in any case), the first if there are several.
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }

    /// Cookie `name`, as written.
    pub fn cookie(&self, name: &str) -> Option<&'a str> {
        let mut all = self.headers().filter(|(n, _)| *n == "cookie").flat_map(|(_, v)| v.split(';'));
        all.find_map(|c| c.trim().split_once('=').filter(|(n, _)| *n == name).map(|(_, v)| v))
    }

    /// The address the request came from, as the host saw it: no client can
    /// make it up. Behind a proxy it's the proxy's.
    pub fn client_ip(&self) -> Option<&'a str> {
        self.header("combd-client-ip")
    }

    /// For a durable send (`send_durable`): which object it's from and its
    /// number there, the same each time it comes. No client can make it up.
    pub fn message_id(&self) -> Option<(&'a str, u64)> {
        Some((self.header("combd-message-from")?, self.header("combd-message-id")?.parse().ok()?))
    }

    /// The path without its query string.
    pub fn route(&self) -> &'a str {
        self.path.split('?').next().unwrap_or("")
    }

    /// A query parameter (`?name=value`), as written (not decoded).
    pub fn query(&self, name: &str) -> Option<&'a str> {
        let q = self.path.split_once('?')?.1;
        q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))
    }

    /// The body as JSON (`Value::Null` if it isn't).
    pub fn json(&self) -> Value {
        if self.body.is_empty() {
            return Value::Null; // a GET's: no parse error built to say so
        }
        serde_json::from_str(self.body).unwrap_or(Value::Null)
    }
}

/// A response: a status, headers (the host leaves out those that say how the
/// message is framed, which are its own: content-length, connection...), and
/// a body.
///
/// With an `etag`, a client that has it already gets a 304 with no body, from
/// the host. With `accept-ranges: bytes`, one that asks for a part gets it.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(status: u16, body: &str) -> Response {
        Response { status, headers: vec![], body: body.into() }.header("content-type", "text/plain; charset=utf-8")
    }

    pub fn json(status: u16, v: &Value) -> Response {
        Response { status, headers: vec![], body: to_json(v).into() }
    }

    /// Any bytes: an image, a file.
    pub fn bytes(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Response {
        Response { status, headers: vec![], body: body.into() }.header("content-type", content_type)
    }

    pub fn html(body: &str) -> Response {
        Response { status: 200, headers: vec![], body: body.into() }.header("content-type", "text/html; charset=utf-8")
    }

    /// A line break (or another control character) in either is left out: it
    /// would end the header, and what follows would be read as another one.
    pub fn header(mut self, name: &str, value: &str) -> Response {
        let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect();
        self.headers.push((clean(name), clean(value)));
        self
    }

    /// As the host reads it: `<status> <body>`, or with headers,
    /// `<status>\n<name>: <value>...\n\n<body>`.
    pub fn into_answer(self) -> Vec<u8> {
        let mut out = if self.headers.is_empty() {
            format!("{} ", self.status)
        } else {
            let head: String = self.headers.iter().map(|(n, v)| format!("{n}: {v}\n")).collect();
            format!("{}\n{head}\n", self.status)
        }
        .into_bytes();
        out.extend(self.body);
        out
    }
}

/// Generates the exports the host calls (`alloc`, `release`, `handle`)
/// around your function, `fn(Request) -> Response` (any name: they're in a
/// module of their own).
#[macro_export]
macro_rules! cell {
    ($handler:ident) => {
        mod __combd_cell {
            /// Says to the host: bodies as they came, any bytes.
            #[no_mangle]
            pub extern "C" fn combd_bytes() {}

            /// And: requests with their headers.
            #[no_mangle]
            pub extern "C" fn combd_headers() {}

            #[no_mangle]
            pub extern "C" fn alloc(len: u32) -> *mut u8 {
                let mut v = ::std::vec::Vec::<u8>::with_capacity(len as usize);
                let p = v.as_mut_ptr();
                ::std::mem::forget(v);
                p
            }

            /// The host calls this once it has read an answer.
            #[no_mangle]
            pub extern "C" fn release(ptr: *mut u8, len: u32) {
                drop(unsafe { ::std::boxed::Box::from_raw(::std::ptr::slice_from_raw_parts_mut(ptr, len as usize)) });
            }

            /// The answer, as (ptr << 32) | len.
            #[no_mangle]
            pub extern "C" fn handle(ptr: *mut u8, len: u32) -> u64 {
                $crate::report_panics();
                let req = unsafe { ::std::vec::Vec::from_raw_parts(ptr, len as usize, len as usize) };
                let answer = super::$handler($crate::Request::parse(&req)).into_answer();
                let out = ::std::boxed::Box::into_raw(answer.into_boxed_slice());
                ((out as *mut u8 as u64) << 32) | out.len() as u64
            }
        }
    };
}

#[cfg(target_arch = "wasm32")]
mod host {
    #[link(wasm_import_module = "combd")]
    extern "C" {
        pub fn sql(ptr: *const u8, len: u32) -> u32;
        pub fn sql_read(ptr: *mut u8);
        pub fn now_ms() -> i64;
        pub fn alarm_set(at_ms: i64);
        pub fn alarm_get() -> i64;
        pub fn tick_every(ms: u64);
        pub fn call(ptr: *const u8, len: u32) -> u32;
        pub fn fetch(ptr: *const u8, len: u32) -> u32;
        pub fn send(ptr: *const u8, len: u32) -> u32;
        pub fn send_durable(ptr: *const u8, len: u32) -> i64;
        pub fn unsend(id: u64) -> u32;
        pub fn object_id(ptr: *mut u8, cap: u32) -> u32;
        pub fn pg_read(ptr: *mut u8, cap: u32) -> u32;
        pub fn pg_query(handle: u64, ptr: *const u8, len: u32) -> u32;
        pub fn body_read(cap: u32) -> i32;
        pub fn answer_start(ptr: *const u8, len: u32) -> i32;
        pub fn answer_write(ptr: *const u8, len: u32) -> i32;
    }
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    extern "C" {
        pub fn environ_sizes_get(count: *mut u32, size: *mut u32) -> u32;
        pub fn environ_get(ptrs: *mut *mut u8, buf: *mut u8) -> u32;
        pub fn fd_write(fd: u32, iovs: *const [u32; 2], n: u32, written: *mut u32) -> u32;
    }
}

/// A panic's message goes to stderr, which combd puts in its log beside
/// the trap ("trapped: unreachable (panicked at src/lib.rs:12: ...)"):
/// with `panic = "abort"` a cell otherwise dies without a word. `cell!`
/// calls it; once is enough.
pub fn report_panics() {
    #[cfg(target_arch = "wasm32")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            std::panic::set_hook(Box::new(|info| {
                let msg = format!("{info}\n");
                let iov = [msg.as_ptr() as u32, msg.len() as u32];
                let mut written = 0u32;
                unsafe { host::fd_write(2, &iov, 1, &mut written) };
            }))
        });
    }
}

/// The object's own SQLite database (durable objects only). Each request
/// is one transaction: its writes commit together, or not at all.
pub mod sql {
    use super::Value;

    /// Run one statement, `?` for each of `params`; the rows it returns.
    pub fn run(q: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, String> {
        rows(&raw(&statement(None, q, params)))
    }

    /// Bytes, as a parameter: kept as a blob.
    pub fn blob(b: &[u8]) -> Value {
        super::json!({ "b64": crate::redis::base64(b) })
    }

    /// A blob from a row. `None`: it's something else.
    pub fn bytes(v: &Value) -> Option<Vec<u8>> {
        v["b64"].as_str().map(crate::redis::unbase64)
    }

    /// An answer's rows, or its error (with its SQLSTATE first, if it has
    /// one: Postgres's do, SQLite's don't).
    pub(crate) fn rows(out: &[u8]) -> Result<Vec<Vec<Value>>, String> {
        let mut v: Value = serde_json::from_slice(out).map_err(|e| e.to_string())?;
        if let Some(e) = v.get("error") {
            let e = e.as_str().unwrap_or("sql error");
            return Err(v["code"].as_str().map_or(e.to_string(), |c| format!("{c} {e}")));
        }
        // Moved out, not copied.
        let rows = match v.get_mut("rows").map(Value::take) {
            Some(Value::Array(rows)) => rows,
            _ => return Ok(vec![]),
        };
        Ok(rows.into_iter().map(|row| if let Value::Array(r) = row { r } else { vec![] }).collect())
    }

    /// `{"db"?, "q", "p"}`, written out as it goes (no `Value` built first:
    /// that copies every parameter).
    pub(crate) fn statement(db: Option<&str>, q: &str, params: &[Value]) -> String {
        let s = |x: &str| serde_json::to_string(x).unwrap_or_default();
        let p = serde_json::to_string(params).unwrap_or_default();
        match db {
            Some(db) => format!("{{\"db\":{},\"q\":{},\"p\":{p}}}", s(db), s(q)),
            None => format!("{{\"q\":{},\"p\":{p}}}", s(q)),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn raw(req: &str) -> Vec<u8> {
        let n = unsafe { super::host::sql(req.as_ptr(), req.len() as u32) } as usize;
        let mut out = vec![0u8; n];
        unsafe { super::host::sql_read(out.as_mut_ptr()) };
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn raw(_: &str) -> Vec<u8> {
        unreachable!("combd-sdk calls the host: build for wasm32-unknown-unknown")
    }
}

/// Postgres, through a pool the host runs (`[pool.<name>]` in combd.toml,
/// with this process among its `callers`). The cell waits, paused, while
/// the statement runs; it never holds a socket or a password.
pub mod pg {
    use super::Value;

    /// One statement on a pooled connection of pool `db`, `$1`, `$2`... for
    /// `params`; the rows it returns. An error starts with its SQLSTATE
    /// (`23505 duplicate key value...`). Each statement is its own
    /// transaction. The connection isn't reset after it, as with most pools:
    /// what it changes in the session (a `SET`, a session advisory lock, a
    /// temp table) stays for whichever statement uses that connection next.
    /// Undo it yourself, or keep it to one request.
    pub fn query(db: &str, q: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, String> {
        super::sql::rows(&raw(&super::sql::statement(Some(db), q, params)))
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn raw(req: &str) -> Vec<u8> {
        let n = unsafe { super::host::pg_query(0, req.as_ptr(), req.len() as u32) } as usize;
        let mut out = vec![0u8; n];
        let got = unsafe { super::host::pg_read(out.as_mut_ptr(), n as u32) } as usize;
        out.truncate(got);
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn raw(_: &str) -> Vec<u8> {
        unreachable!("combd-sdk calls the host: build for wasm32-unknown-unknown")
    }
}

/// An object's alarm: one at a time, in ms since the epoch. It commits with
/// the request, and fires as a request with the method `ALARM`.
pub mod alarm {
    #[cfg(target_arch = "wasm32")]
    pub fn set(at_ms: i64) {
        unsafe { super::host::alarm_set(at_ms) }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn clear() {
        unsafe { super::host::alarm_set(0) }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn get() -> Option<i64> {
        Some(unsafe { super::host::alarm_get() }).filter(|&t| t >= 0)
    }
}

/// An object's beat: a request with the method `TICK` every `ms` (10 ms to
/// 60 s; 0 stops it). It's in memory only: a crash, or a move to another
/// node, stops it until the object asks again. For work that must happen,
/// use [`alarm`].
#[cfg(target_arch = "wasm32")]
pub fn tick_every(ms: u64) {
    unsafe { host::tick_every(ms) }
}

/// The wall clock, in ms since the epoch (as coarse as the host's clock).
#[cfg(target_arch = "wasm32")]
pub fn now_ms() -> i64 {
    unsafe { host::now_ms() }
}

/// Ask another process, and wait for its answer: `{"to": "<process>",
/// "id": "<object id, for a durable one>", "method", "path", "body"}` in,
/// `{"status", "body"}` back. Only processes whose `callers` include this
/// one answer.
#[cfg(target_arch = "wasm32")]
pub fn call(msg: &Value) -> Value {
    let m = to_json(msg);
    let n = unsafe { host::call(m.as_ptr(), m.len() as u32) } as usize;
    let mut out = vec![0u8; n];
    let got = unsafe { host::pg_read(out.as_mut_ptr(), n as u32) } as usize;
    out.truncate(got);
    serde_json::from_slice(&out).unwrap_or(Value::Null)
}

/// Tell another process, without waiting: it goes out only if this request
/// succeeds. False: too much queued already.
#[cfg(target_arch = "wasm32")]
pub fn send(msg: &Value) -> bool {
    let m = to_json(msg);
    unsafe { host::send(m.as_ptr(), m.len() as u32) == 1 }
}

/// Tell another process, for certain: an object's only. The message is kept
/// with this request's writes (a request that fails sends nothing), and sent
/// until it's answered with a 2xx, across crashes and restarts. As `send`'s,
/// with two settings more: `"delay_ms"`, to go later, and `"max_retries"`
/// (20, about an hour). After those, this object gets an `UNSENT` request,
/// its body the message with the last `"status"` and `"error"`.
///
/// With `"self": true` for `"to"`, it comes to this object: a timer, of which
/// it can have many. `unsend` takes one back.
///
/// A receiving object does each message once; a worker may see one twice,
/// and tells by `Request::message_id`. Its id is the result; `None`: 10,000
/// are waiting already.
#[cfg(target_arch = "wasm32")]
pub fn send_durable(msg: &Value) -> Option<u64> {
    let m = to_json(msg);
    match unsafe { host::send_durable(m.as_ptr(), m.len() as u32) } {
        0 => None,
        id => Some(id as u64),
    }
}

/// This object's own id, as its callers and its route's `:id` have it.
/// `None`: this isn't an object.
#[cfg(target_arch = "wasm32")]
pub fn object_id() -> Option<String> {
    let mut b = [0u8; 256];
    let mut n = unsafe { host::object_id(b.as_mut_ptr(), b.len() as u32) } as usize;
    let mut id = b[..n.min(b.len())].to_vec();
    if n > id.len() {
        id.resize(n, 0);
        n = unsafe { host::object_id(id.as_mut_ptr(), n as u32) } as usize;
    }
    (n > 0).then(|| String::from_utf8(id).unwrap_or_default())
}

/// Take back a `send_durable` that hasn't gone yet, as one with a
/// `"delay_ms"`. `false`: too late, it has. An object's only.
#[cfg(target_arch = "wasm32")]
pub fn unsend(id: u64) -> bool {
    unsafe { host::unsend(id) == 1 }
}

/// An environment variable: the app's vars and secrets (`combd.toml`,
/// `combd vars`, `combd secret`), and `COMBD_PROCESS`, which process this is.
#[cfg(target_arch = "wasm32")]
pub fn env(name: &str) -> Option<String> {
    let (mut n, mut size) = (0u32, 0u32);
    unsafe { host::environ_sizes_get(&mut n, &mut size) };
    let mut ptrs = vec![core::ptr::null_mut::<u8>(); n as usize];
    let mut buf = vec![0u8; size as usize];
    unsafe { host::environ_get(ptrs.as_mut_ptr(), buf.as_mut_ptr()) };
    let want = format!("{name}=");
    buf.split(|&b| b == 0).filter_map(|e| core::str::from_utf8(e).ok()).find_map(|e| e.strip_prefix(want.as_str()).map(String::from))
}

/// Queues (`module = "combd:queue"`).
pub mod queue {
    use serde_json::{json, Value};

    /// These messages, for `queue`: give it to `call`, `task::call`, `send`,
    /// or `send_durable`. Its consumer gets each as a `body`.
    pub fn put(queue: &str, messages: &[Value]) -> Value {
        let all: Vec<Value> = messages.iter().map(|m| json!({ "body": m })).collect();
        json!({ "to": queue, "method": "POST", "path": "/", "body": json!({ "messages": all }).to_string() })
    }
}

/// Topics (`module = "combd:topic"`): messages for `call`, `task::call`,
/// `send`, or `send_durable`. `id` is the channel.
pub mod topic {
    use serde_json::{json, Value};

    /// Say these to everyone who has joined.
    pub fn publish(topic: &str, id: &str, messages: &[Value]) -> Value {
        let mut m = crate::queue::put(topic, messages);
        m["id"] = id.into();
        m
    }

    /// Have object `object` of process `process` get what's published from
    /// now on, as `TOPIC` requests. (Its own: `object_id`.)
    pub fn join(topic: &str, id: &str, process: &str, object: &str) -> Value {
        subscriber("PUT", topic, id, process, object)
    }

    pub fn leave(topic: &str, id: &str, process: &str, object: &str) -> Value {
        subscriber("DELETE", topic, id, process, object)
    }

    fn subscriber(method: &str, topic: &str, id: &str, process: &str, object: &str) -> Value {
        json!({ "to": topic, "id": id, "method": method, "path": "/subscribers", "body": json!({ "to": process, "id": object }).to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_answers_read_as_the_host_writes_them() {
        let r = Request::parse("do POST /incr?by=2 {\"a\":1}");
        assert_eq!((r.kind, r.method, r.route(), r.query("by")), ("do", "POST", "/incr", Some("2")));
        assert_eq!(r.json()["a"], 1);
        assert_eq!(Request::parse("api GET /").body, "");
        assert_eq!(Response::json(200, &json!({ "n": 1 })).into_answer(), b"200 {\"n\":1}");
        assert_eq!(Response::json(302, &json!(0)).header("location", "/a\r\nset-cookie: b").into_answer(), b"302\nlocation: /aset-cookie: b\n\n0", "one header stays one");
        assert_eq!(Response::html("<p>hi</p>").into_answer(), b"200\ncontent-type: text/html; charset=utf-8\n\n<p>hi</p>");
        // Bodies that aren't text, either way.
        let r = Request::parse(b"do PUT /f \xff \0");
        assert_eq!((r.path, r.body, r.bytes), ("/f", "", &b"\xff \0"[..]));
        assert_eq!(Response::bytes(200, "image/png", [0xff, 0]).into_answer(), b"200\ncontent-type: image/png\n\n\xff\0");
    }

    #[test]
    fn requests_have_headers_or_dont() {
        let r = Request::parse(b"api POST /x?y=1\ncombd-client-ip: 1.2.3.4\ncookie: a=b; sid=x=y\nx: \ncookie: c=d\n\n\n\n\xff");
        assert_eq!((r.path, r.query("y"), r.bytes), ("/x?y=1", Some("1"), &b"\n\n\xff"[..]));
        assert_eq!((r.header("Cookie"), r.header("X"), r.header("y"), r.client_ip()), (Some("a=b; sid=x=y"), Some(""), None, Some("1.2.3.4")));
        assert_eq!((r.cookie("sid"), r.cookie("c"), r.cookie("s"), r.headers().count()), (Some("x=y"), Some("d"), None, 4));
        // A body that looks like some isn't.
        let r = Request::parse("api POST / \ncookie: a=b\n\n");
        assert_eq!((r.head, r.cookie("a"), r.body), ("", None, "\ncookie: a=b\n\n"));
        let open = Request::parse("do WSOPEN /ws\ncookie: a=b\n\n7");
        assert!(matches!(ws::event(&open), Some(ws::Event::Open { path: "/ws", .. })));
        assert_eq!((open.cookie("a"), open.body), (Some("b"), "7"));
    }

    #[test]
    fn answers_read_as_rows_or_errors() {
        assert_eq!(sql::rows(br#"{"rows":[[1,"a"]],"changes":0}"#), Ok(vec![vec![json!(1), json!("a")]]));
        assert_eq!(sql::rows(br#"{"error":"duplicate key","code":"23505"}"#), Err("23505 duplicate key".into()));
        assert_eq!(sql::rows(br#"{"error":"no such table: t"}"#), Err("no such table: t".into()));
        let st = sql::statement(Some("main"), "SELECT \"x\" WHERE a = $1", &[json!(1), json!("a\nb"), json!(null)]);
        assert_eq!(serde_json::from_str::<Value>(&st).unwrap(), json!({ "db": "main", "q": "SELECT \"x\" WHERE a = $1", "p": [1, "a\nb", null] }));
        assert_eq!(serde_json::from_str::<Value>(&sql::statement(None, "q", &[])).unwrap(), json!({ "q": "q", "p": [] }));
        assert_eq!(Request::parse("api GET /").json(), Value::Null);
    }
}
