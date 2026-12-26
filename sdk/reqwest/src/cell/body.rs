use super::{error, BoxError, Error};
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::{combinators::BoxBody, BodyExt};
use std::fmt;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

/// A request's body: all there, or a stream.
pub struct Body(pub(crate) Inner);

pub(crate) enum Inner {
    Whole(Bytes),
    Stream(BoxBody<Bytes, BoxError>),
}

impl Body {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        if let Inner::Whole(b) = &self.0 { Some(b) } else { None }
    }

    #[cfg(feature = "stream")]
    pub fn wrap_stream<S>(stream: S) -> Body
    where
        S: futures_core::stream::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        Body::stream(stream)
    }

    #[cfg(any(feature = "stream", feature = "multipart"))]
    pub(crate) fn stream<S>(stream: S) -> Body
    where
        S: futures_core::stream::TryStream + Send + 'static,
        S::Error: Into<BoxError>,
        Bytes: From<S::Ok>,
    {
        use futures_util::TryStreamExt;
        let frames = stream.map_ok(|b| Frame::data(Bytes::from(b))).map_err(Into::into);
        Body(Inner::Stream(http_body_util::StreamBody::new(sync_wrapper::SyncStream::new(frames)).boxed()))
    }

    pub fn wrap<B>(inner: B) -> Body
    where
        B: HttpBody + Send + Sync + 'static,
        B::Data: Into<Bytes>,
        B::Error: Into<BoxError>,
    {
        Body(Inner::Stream(Wrapped(Box::pin(inner)).boxed()))
    }

    pub(crate) fn try_clone(&self) -> Option<Body> {
        if let Inner::Whole(b) = &self.0 { Some(b.clone().into()) } else { None }
    }

    /// How long it is, if that's known.
    pub(crate) fn length(&self) -> Option<u64> {
        self.size_hint().exact()
    }
}

/// `B`, with its data as `Bytes`.
struct Wrapped<B>(Pin<Box<B>>);

impl<B: HttpBody> HttpBody for Wrapped<B>
where
    B::Data: Into<Bytes>,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let f = ready!(self.0.as_mut().poll_frame(cx));
        Poll::Ready(f.map(|r| r.map(|f| f.map_data(Into::into)).map_err(Into::into)))
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }
}

impl Default for Body {
    fn default() -> Body {
        Bytes::new().into()
    }
}

impl From<Bytes> for Body {
    fn from(b: Bytes) -> Body {
        Body(Inner::Whole(b))
    }
}

impl From<Vec<u8>> for Body {
    fn from(b: Vec<u8>) -> Body {
        Bytes::from(b).into()
    }
}

impl From<&'static [u8]> for Body {
    fn from(b: &'static [u8]) -> Body {
        Bytes::from_static(b).into()
    }
}

impl From<String> for Body {
    fn from(s: String) -> Body {
        Bytes::from(s).into()
    }
}

impl From<&'static str> for Body {
    fn from(s: &'static str) -> Body {
        s.as_bytes().into()
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Body").finish()
    }
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        match &mut self.0 {
            Inner::Whole(b) if b.is_empty() => Poll::Ready(None),
            Inner::Whole(b) => Poll::Ready(Some(Ok(Frame::data(std::mem::take(b))))),
            Inner::Stream(s) => Poll::Ready(ready!(Pin::new(s).poll_frame(cx)).map(|r| r.map_err(error::body))),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            Inner::Whole(b) => SizeHint::with_exact(b.len() as u64),
            Inner::Stream(s) => s.size_hint(),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.0 {
            Inner::Whole(b) => b.is_empty(),
            Inner::Stream(s) => s.is_end_stream(),
        }
    }
}
