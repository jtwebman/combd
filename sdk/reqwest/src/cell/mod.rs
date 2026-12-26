use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

pub use http::{header, Method, StatusCode, Version};
pub use url::Url;

mod body;
mod client;
#[cfg(feature = "cookies")]
pub mod cookie;
mod decode;
mod error;
#[cfg(feature = "multipart")]
pub mod multipart;
mod proxy;
pub mod redirect;
mod request;
mod response;
pub mod tls;

pub use body::Body;
pub use client::{Client, ClientBuilder};
pub use error::{Error, Result};
pub use proxy::{NoProxy, Proxy};
pub use request::{IntoUrl, Request, RequestBuilder};
pub use response::{Response, ResponseBuilderExt};
pub use tls::{Certificate, Identity};

/// A `GET` on a client of its own.
pub async fn get<T: IntoUrl>(url: T) -> Result<Response> {
    Client::builder().build()?.get(url).send().await
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What stays in this cell. reqwest's futures and answers are `Send`, and code
/// written for it counts on that.
struct Here<T: ?Sized>(T);

// SAFETY: a cell has one thread, so nothing is ever on another.
unsafe impl<T: ?Sized> Send for Here<T> {}
unsafe impl<T: ?Sized> Sync for Here<T> {}

impl<T: Future + Unpin> Future for Here<T> {
    type Output = T::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

/// `work`, if it's done by `until`.
async fn within<F: Future>(until: Option<Instant>, work: F) -> std::result::Result<F::Output, error::TimedOut> {
    let (mut work, mut late) = (std::pin::pin!(work), None);
    // The work first: much is ready at once, and needs no timer.
    std::future::poll_fn(|cx| match (work.as_mut().poll(cx), until) {
        (Poll::Ready(v), _) => Poll::Ready(Ok(v)),
        (Poll::Pending, None) => Poll::Pending,
        (Poll::Pending, Some(until)) => {
            let left = || until.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000).min(u64::MAX as u128) as u64;
            let late = late.get_or_insert_with(|| Box::pin(combd_sdk::task::sleep(left())));
            late.as_mut().poll(cx).map(|()| Err(error::TimedOut))
        }
    })
    .await
}
