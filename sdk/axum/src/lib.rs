//! Serves an axum `Router` from a combd cell:
//!
//! ```ignore
//! fn app() -> axum::Router {
//!     axum::Router::new().route("/", axum::routing::get(|| async { "hello" }))
//! }
//!
//! combd_axum::serve!(app());
//! ```
//!
//! The router is called with each request, as `axum::serve` would, and its
//! answer goes out as it's made. (See ../README.md.)

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::Router;
#[doc(hidden)]
pub use combd_sdk;
use combd_sdk::task::{self, stream};
use combd_sdk::{Request, Response};
use http_body::{Frame, SizeHint};
use std::future::{poll_fn, Future};
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::pin::{pin, Pin};
use std::task::{ready, Context, Poll};
use tower_service::Service;

/// Serve this router: an expression that makes one, which may `.await`. It
/// runs once for each instance, before its first request.
///
/// It's only for a cell. Built for anything else, this is nothing, so a
/// `main` beside it can serve the same router with `axum::serve`.
#[macro_export]
macro_rules! serve {
    ($app:expr) => {
        #[cfg(target_family = "wasm")]
        mod __combd_axum {
            #[allow(unused_imports)]
            use super::*;

            static APP: $crate::App = $crate::App::new();

            async fn __combd_axum_serve(req: $crate::combd_sdk::Request<'_>) -> $crate::combd_sdk::Response {
                APP.answer(async { $app }, req).await
            }

            $crate::combd_sdk::cell_async!(__combd_axum_serve);
        }
    };
}

/// An instance's router, once it's made.
#[doc(hidden)]
pub struct App(tokio::sync::OnceCell<Router>);

impl App {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> App {
        App(tokio::sync::OnceCell::const_new())
    }

    pub async fn answer(&self, make: impl Future<Output = Router>, req: Request<'_>) -> Response {
        // (Others wait while the first makes it. If that one's request ends
        // halfway, the next starts over.)
        let app = self.0.get_or_init(|| make).await;
        answer(app.clone(), req).await
    }
}

/// An answer that's all here goes out whole up to this many bytes, and
/// combd does its ETags and ranges.
const WHOLE: usize = 1 << 20;
/// An answer that streams goes in pieces of about this many.
const PIECE: usize = 64 << 10;
/// The most a request without streams may be answered. (The host's own
/// limit is 16 MB, its headers too.)
const MAX: usize = 15 << 20;

/// What `router` answers. For code of your own around it, in a
/// `cell_async!` handler: [`serve!`] does this.
pub async fn answer(mut router: Router, req: Request<'_>) -> Response {
    let (Ok(method), Ok(uri)) = (Method::from_bytes(req.method.as_bytes()), req.path.parse::<Uri>()) else {
        return Response::text(400, "");
    };
    let mut to = axum::http::Request::new(Body::empty());
    (*to.method_mut(), *to.uri_mut()) = (method, uri);
    for (n, v) in req.headers() {
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(n.as_bytes()), HeaderValue::from_bytes(v.as_bytes())) {
            to.headers_mut().append(n, v);
        }
    }
    if let Some(ip) = req.client_ip().and_then(|ip| ip.parse::<IpAddr>().ok()) {
        to.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip, 0)));
    }
    *to.body_mut() = if req.bytes.is_empty() {
        Body::new(Upload { req: task::request(), size: req.header("content-length").and_then(|n| n.parse().ok()), next: None, done: false })
    } else {
        Body::from(req.bytes.to_vec())
    };

    // (A router is always ready.)
    let Ok(answer) = Service::call(&mut router, to).await;
    let (head, body) = answer.into_parts();
    let headers = head.headers.iter().map(|(n, v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
    let mut head = Response { status: head.status.as_u16(), headers, body: vec![] };
    let mut body = pin!(body);

    let mut now = vec![];
    let mut next = gather(&mut body, &mut now, WHOLE).await;
    if !matches!(next, Next::End) && !stream::any().await {
        while matches!(next, Next::Later) && now.len() <= MAX {
            next = more(&mut body, &mut now, MAX).await;
        }
        match next {
            Next::End => {}
            Next::Failed(e) => return failed(&format!("an answer's body failed: {e}")),
            Next::Later => return failed("an answer is over 15 MB, and this process has no stream_mb"),
        }
    }
    head.body = now;
    if matches!(next, Next::End) {
        return head;
    }
    let mut out = stream::start(head).await;
    loop {
        match next {
            Next::End => return out.done(),
            Next::Failed(e) => {
                eprintln!("an answer was cut off, as its body failed: {e}");
                break;
            }
            Next::Later => {}
        }
        let mut now = vec![];
        next = more(&mut body, &mut now, PIECE).await;
        if !now.is_empty() && out.write(&now).await.is_err() {
            break; // the client is gone
        }
    }
    // Not `done`: the connection breaks off, so it never looks whole.
    drop(out);
    Response::text(500, "")
}

enum Next {
    /// There may be more.
    Later,
    End,
    Failed(axum::Error),
}

/// What's here of `body` already, up to about `max` bytes. (A body of small
/// pieces isn't sent a piece at a time.)
async fn gather(body: &mut Pin<&mut Body>, now: &mut Vec<u8>, max: usize) -> Next {
    poll_fn(|cx| {
        while now.len() <= max {
            match body.as_mut().poll_frame(cx) {
                Poll::Ready(Some(Ok(f))) => now.extend(f.into_data().unwrap_or_default()),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Next::Failed(e)),
                Poll::Ready(None) => return Poll::Ready(Next::End),
                Poll::Pending => break,
            }
        }
        Poll::Ready(Next::Later)
    })
    .await
}

/// The same, once there's something.
async fn more(body: &mut Pin<&mut Body>, now: &mut Vec<u8>, max: usize) -> Next {
    match poll_fn(|cx| body.as_mut().poll_frame(cx)).await {
        Some(Ok(f)) => now.extend(f.into_data().unwrap_or_default()),
        Some(Err(e)) => return Next::Failed(e),
        None => return Next::End,
    }
    gather(body, now, max).await
}

fn failed(why: &str) -> Response {
    eprintln!("{why}");
    Response::text(StatusCode::INTERNAL_SERVER_ERROR.as_u16(), "")
}

type Read = Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, Error>> + Send>>;

/// A request's body, read as it's asked for. (One that came whole isn't
/// this, but for one of no bytes.)
struct Upload {
    req: u64,
    /// What its `content-length` says is left.
    size: Option<u64>,
    next: Option<Read>,
    done: bool,
}

async fn read() -> Result<Option<Vec<u8>>, Error> {
    match stream::read().await {
        Ok(b) => Ok(b),
        // There's no stream: it came whole, and is empty.
        Err(_) if !stream::any().await => Ok(None),
        Err(_) => Err(Error::new(ErrorKind::UnexpectedEof, "the request's body was cut off")),
    }
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        if self.done {
            return Poll::Ready(None);
        }
        // A task reads its own request's body, so in another's task this
        // would be someone else's upload.
        if task::request() != self.req {
            self.done = true;
            return Poll::Ready(Some(Err(Error::other("a request's body can't be read by another request's task"))));
        }
        let got = ready!(self.next.get_or_insert_with(|| Box::pin(read())).as_mut().poll(cx));
        self.next = None;
        Poll::Ready(match got {
            Ok(Some(b)) => {
                self.size = self.size.map(|n| n.saturating_sub(b.len() as u64));
                Some(Ok(Frame::data(b.into())))
            }
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        })
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }

    fn size_hint(&self) -> SizeHint {
        self.size.map(SizeHint::with_exact).unwrap_or_default()
    }
}
