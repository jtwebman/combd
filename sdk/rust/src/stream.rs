//! Bodies as streams, for an `http` process with `stream_mb` in its
//! manifest: the request's body as it arrives (`Request::body` is empty),
//! and an answer that goes out as it's written. Any bytes, either way.
//!
//! ```ignore
//! use combd_sdk::{cell, stream, Request, Response};
//!
//! /// Sends back what it's sent.
//! fn handle(_req: Request) -> Response {
//!     let mut answer = stream::start(Response::text(200, ""));
//!     while let Ok(Some(bytes)) = stream::read() {
//!         if answer.write(&bytes).is_err() {
//!             break;
//!         }
//!     }
//!     answer.done()
//! }
//!
//! cell!(handle);
//! ```
//!
//! Each call waits, and the cell costs no CPU meanwhile. A `cell_async!`
//! handler has [`crate::task::stream`], which lets its other requests run.

use crate::Response;

/// The client is gone, or sent less than it said it would: whatever has come
/// so far isn't all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gone;

/// The most one `read` gives.
const READ: usize = 64 << 10;
/// The most the host takes at once.
#[cfg(target_arch = "wasm32")]
const WRITE: usize = 1 << 20;

/// The next bytes of the request's body, up to 64 KB. `None`: that was all
/// of it.
pub fn read() -> Result<Option<Vec<u8>>, Gone> {
    match host_read(READ) {
        Ok(b) if b.is_empty() => Ok(None),
        r => r.map(Some),
    }
}

/// All of the body, if it's at most `max` bytes. `None`: it's longer.
pub fn read_all(max: usize) -> Result<Option<Vec<u8>>, Gone> {
    let mut all = vec![];
    while let Some(b) = read()? {
        if all.len() + b.len() > max {
            return Ok(None);
        }
        all.extend_from_slice(&b);
    }
    Ok(Some(all))
}

/// Send `head`'s status and headers now (and its body, if it has one); the
/// rest is written as it's ready.
pub fn start(head: Response) -> Answer {
    let (body, head) = (head.body.clone(), Response { body: vec![], ..head });
    let mut a = Answer { gone: !host_start(&head.into_answer()) };
    let _ = a.write(&body);
    a
}

/// An answer that has begun.
#[must_use = "return `done()` from the handler"]
pub struct Answer {
    gone: bool,
}

impl Answer {
    /// More of the body. It waits while the client is behind.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Gone> {
        if !self.gone && !bytes.is_empty() {
            self.gone = !host_write(bytes);
        }
        if self.gone { Err(Gone) } else { Ok(()) }
    }

    /// That's all of it: return this from the handler. (To break off
    /// instead, so the client knows it isn't whole, panic.)
    pub fn done(self) -> Response {
        Response { status: 200, headers: vec![], body: vec![] }
    }
}

#[cfg(target_arch = "wasm32")]
fn host_read(cap: usize) -> Result<Vec<u8>, Gone> {
    let n = unsafe { crate::host::body_read(cap as u32) };
    let mut b = vec![0; usize::try_from(n).map_err(|_| Gone)?];
    if n > 0 {
        let got = unsafe { crate::host::pg_read(b.as_mut_ptr(), b.len() as u32) };
        b.truncate(got as usize);
    }
    Ok(b)
}

#[cfg(target_arch = "wasm32")]
fn host_start(head: &[u8]) -> bool {
    unsafe { crate::host::answer_start(head.as_ptr(), head.len() as u32) >= 0 }
}

#[cfg(target_arch = "wasm32")]
fn host_write(b: &[u8]) -> bool {
    b.chunks(WRITE).all(|b| unsafe { crate::host::answer_write(b.as_ptr(), b.len() as u32) >= 0 })
}

/// Off the host (an app's own tests): no body, and no client.
#[cfg(not(target_arch = "wasm32"))]
fn host_read(_: usize) -> Result<Vec<u8>, Gone> {
    Ok(vec![])
}
#[cfg(not(target_arch = "wasm32"))]
fn host_start(_: &[u8]) -> bool {
    false
}
#[cfg(not(target_arch = "wasm32"))]
fn host_write(_: &[u8]) -> bool {
    false
}
