//! WebSockets on a durable object: one object holds many, like a chat room
//! (or a `ws` process's session its one). Its handler gets an event at a
//! time, as requests; [`event`] reads them.
//!
//! ```ignore
//! use combd_sdk::{cell, ws, Request, Response};
//!
//! fn handle(req: Request) -> Response {
//!     match ws::event(&req) {
//!         Some(ws::Event::Open { .. }) => ws::accept(),
//!         Some(ws::Event::Text { socket, text }) => {
//!             let _ = ws::broadcast(text, Some(socket));
//!             ws::done()
//!         }
//!         Some(_) => ws::done(),
//!         None => Response::text(404, "not found"),
//!     }
//! }
//!
//! cell!(handle);
//! ```
//!
//! What a request sends goes out only if it succeeds, and once its writes
//! are safe. The object's sockets are kept in its storage, so they stay
//! open while it's out of memory: list them, don't count them yourself.

use crate::{json, Request, Response};
use std::fmt;

/// One WebSocket, by its id: unique in the fleet, and the same for as long
/// as it's open, so it can be kept in the object's storage. (JavaScript
/// can't hold one as a number: send it as text.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Socket(pub u64);

impl fmt::Display for Socket {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// What happened on a socket.
#[derive(Debug, Clone, PartialEq)]
pub enum Event<'a> {
    /// A handshake: answer with [`accept`] or [`refuse`]. What's sent to
    /// `socket` now arrives once it's accepted. `path` has its query string.
    Open { socket: Socket, path: &'a str },
    Text { socket: Socket, text: &'a str },
    Binary { socket: Socket, bytes: Vec<u8> },
    /// It's gone, by this close code (1006: it broke). It isn't in [`list`].
    Close { socket: Socket, code: u16 },
}

/// The WebSocket event this request is, if it's one. Read it once: a binary
/// message's bytes are copied out of the host, and the next read finds none.
pub fn event<'a>(req: &Request<'a>) -> Option<Event<'a>> {
    if req.kind != "do" {
        return None;
    }
    // `WSOPEN <path> <id>`, and `<event> /<id> <what>` for the rest.
    let id = if req.method == "WSOPEN" { req.body } else { req.path.trim_start_matches('/') };
    let socket = Socket(id.parse().ok()?);
    match req.method {
        "WSOPEN" => Some(Event::Open { socket, path: req.path }),
        "WSMSG" => Some(Event::Text { socket, text: req.body }),
        "WSBIN" => Some(Event::Binary { socket, bytes: host::message(req.body.parse().ok()?) }),
        "WSCLOSE" => Some(Event::Close { socket, code: req.body.parse().unwrap_or(1006) }),
        _ => None,
    }
}

/// Take the socket [`Event::Open`] offers.
pub fn accept() -> Response {
    Response::json(101, &json!({}))
}

/// Don't: the client gets this as a plain HTTP answer (`status` isn't 101).
pub fn refuse(status: u16, why: &str) -> Response {
    Response::text(status, why)
}

/// The answer to any other event. Nobody reads it, but the request
/// succeeded: its writes stay, and what it sent goes out.
pub fn done() -> Response {
    Response::json(200, &json!({}))
}

/// Why a message wasn't queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// This object has no such socket (any more).
    Gone,
    /// It's over 1 MB, or this request has queued 16 MB already.
    TooBig,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            SendError::Gone => "no such socket",
            SendError::TooBig => "too much to send: 1 MB a message, 16 MB a request",
        })
    }
}

impl std::error::Error for SendError {}

fn sent(code: u32) -> Result<(), SendError> {
    match code {
        0 => Ok(()),
        1 => Err(SendError::Gone),
        _ => Err(SendError::TooBig),
    }
}

impl Socket {
    pub fn send(self, text: &str) -> Result<(), SendError> {
        sent(host::send(self.0, text.as_bytes(), false))
    }

    pub fn send_binary(self, bytes: &[u8]) -> Result<(), SendError> {
        sent(host::send(self.0, bytes, true))
    }

    /// Close it, after what's been sent to it: `code` is 1000 (done) or one
    /// of yours, 3000 to 4999 (any other goes as 1000). No
    /// [`Event::Close`] follows. False: no such socket.
    pub fn close(self, code: u16) -> bool {
        host::close(self.0, code)
    }
}

/// The object's open sockets, in no order that means anything; during
/// [`Event::Open`], the new one too.
pub fn list() -> Vec<Socket> {
    host::list().into_iter().map(Socket).collect()
}

/// Send `text` to every socket but `except`: how many it went to.
/// `TooBig`: the 16 MB a request may queue ran out on the way, so some get
/// it and some don't. Panic to send nothing at all (the request fails as a
/// whole), or send less.
pub fn broadcast(text: &str, except: Option<Socket>) -> Result<usize, SendError> {
    to_all(except, |s| s.send(text))
}

/// [`broadcast`], for bytes.
pub fn broadcast_binary(bytes: &[u8], except: Option<Socket>) -> Result<usize, SendError> {
    to_all(except, |s| s.send_binary(bytes))
}

fn to_all(except: Option<Socket>, send: impl Fn(Socket) -> Result<(), SendError>) -> Result<usize, SendError> {
    let mut n = 0;
    for s in list().into_iter().filter(|s| Some(*s) != except) {
        send(s)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(target_arch = "wasm32")]
mod host {
    #[link(wasm_import_module = "combd")]
    extern "C" {
        fn ws_send(id: u64, ptr: *const u8, len: u32) -> u32;
        fn ws_send_binary(id: u64, ptr: *const u8, len: u32) -> u32;
        fn ws_close(id: u64, code: u32) -> u32;
        fn ws_list(ptr: *mut u64, cap: u32) -> u32;
        fn ws_msg(ptr: *mut u8);
    }

    pub fn send(id: u64, msg: &[u8], binary: bool) -> u32 {
        let f = if binary { ws_send_binary } else { ws_send };
        unsafe { f(id, msg.as_ptr(), msg.len() as u32) }
    }
    pub fn close(id: u64, code: u16) -> bool {
        unsafe { ws_close(id, code as u32) == 0 }
    }
    /// (It doesn't change while a request runs: ask how many, then for them.)
    pub fn list() -> Vec<u64> {
        let mut ids = Vec::new();
        let n = unsafe { ws_list(ids.as_mut_ptr(), 0) };
        ids.resize(n as usize, 0);
        unsafe { ws_list(ids.as_mut_ptr(), n) };
        ids
    }
    /// This event's bytes: `len` of them, as the event says.
    pub fn message(len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        unsafe { ws_msg(out.as_mut_ptr()) };
        out
    }
}

#[cfg(all(not(target_arch = "wasm32"), not(test)))]
mod host {
    fn none() -> ! {
        unreachable!("combd-sdk calls the host: build for wasm32-unknown-unknown")
    }
    pub fn send(_: u64, _: &[u8], _: bool) -> u32 {
        none()
    }
    pub fn close(_: u64, _: u16) -> bool {
        none()
    }
    pub fn list() -> Vec<u64> {
        none()
    }
    pub fn message(_: usize) -> Vec<u8> {
        none()
    }
}

/// A host for the tests, with sockets 1 to 3; it takes 10 bytes in all.
#[cfg(test)]
mod host {
    use std::cell::RefCell;

    thread_local!(pub static OUT: RefCell<Vec<(u64, Vec<u8>)>> = const { RefCell::new(vec![]) });

    pub fn send(id: u64, msg: &[u8], _: bool) -> u32 {
        if !list().contains(&id) {
            return 1;
        }
        OUT.with(|o| {
            let mut o = o.borrow_mut();
            if o.iter().map(|m| m.1.len()).sum::<usize>() + msg.len() > 10 {
                return 2;
            }
            o.push((id, msg.into()));
            0
        })
    }
    pub fn close(id: u64, _: u16) -> bool {
        list().contains(&id)
    }
    pub fn list() -> Vec<u64> {
        vec![1, 2, 3]
    }
    pub fn message(len: usize) -> Vec<u8> {
        vec![7; len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_read_as_the_host_writes_them() {
        let read = |line: &'static str| event(&Request::parse(line));
        let socket = Socket(7);
        assert_eq!(read("do WSOPEN /ws?name=ann 7"), Some(Event::Open { socket, path: "/ws?name=ann" }));
        assert_eq!(read("do WSOPEN  7"), Some(Event::Open { socket, path: "" }));
        assert_eq!(read("do WSMSG /7 hi  there "), Some(Event::Text { socket, text: "hi  there " }));
        assert_eq!(read("do WSMSG /7 "), Some(Event::Text { socket, text: "" }));
        assert_eq!(read("do WSBIN /7 3"), Some(Event::Binary { socket, bytes: vec![7; 3] }));
        assert_eq!(read("do WSCLOSE /7 1001"), Some(Event::Close { socket, code: 1001 }));
        for other in ["do GET /7", "do TICK / 1", "api WSMSG /7 hi", "do WSMSG /x hi"] {
            assert_eq!(read(other), None, "{other}");
        }
        assert_eq!(accept().into_answer(), b"101 {}");
        assert!(refuse(403, "no").into_answer().starts_with(b"403\n"));
    }

    #[test]
    fn a_broadcast_leaves_one_out_and_says_when_it_ran_out() {
        assert_eq!(broadcast("hi", Some(Socket(2))), Ok(2));
        assert_eq!(host::OUT.with(|o| o.take()), [(1, b"hi".to_vec()), (3, b"hi".to_vec())]);
        assert_eq!(broadcast_binary(&[0; 3], None), Ok(3));
        assert_eq!(broadcast("hi", None), Err(SendError::TooBig));
        assert_eq!((Socket(9).send("hi"), Socket(9).close(1000)), (Err(SendError::Gone), false));
    }
}
