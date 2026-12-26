use super::body::Body;
use super::decode::Unpack;
use super::error::{self, Result};
use super::header::HeaderMap;
use super::{within, BoxError, Here, StatusCode, Url, Version};
use bytes::Bytes;
use combd_sdk::task::fetch::Open;
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::{combinators::BoxBody, BodyExt};
use std::fmt;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

pub struct Response {
    res: http::Response<BoxBody<Bytes, BoxError>>,
    url: Box<Url>,
}

/// Where an answer's body comes from, and by when.
pub(crate) struct From_ {
    pub up: Open,
    pub unpack: Unpack,
    pub until: Option<Instant>,
    pub each: Option<Duration>,
}

/// An answer's body as it comes.
struct Coming {
    from: Here<Pin<Box<dyn futures_core::Stream<Item = std::result::Result<Bytes, BoxError>>>>>,
    /// What's still to come, if that's known.
    left: Option<u64>,
}

impl HttpBody for Coming {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<std::result::Result<Frame<Bytes>, BoxError>>> {
        let got = ready!(self.from.0.as_mut().poll_next(cx));
        if let (Some(Ok(b)), Some(left)) = (&got, &mut self.left) {
            *left = left.saturating_sub(b.len() as u64);
        }
        Poll::Ready(got.map(|r| r.map(Frame::data)))
    }

    fn size_hint(&self) -> SizeHint {
        self.left.map_or_else(SizeHint::default, SizeHint::with_exact)
    }
}

/// The next of it; at its end, nothing. (An answer that broke off isn't at
/// its end, and says so.)
async fn next(mut f: From_) -> std::result::Result<Option<(Bytes, From_)>, BoxError> {
    loop {
        let by = [f.until, f.each.and_then(|t| Instant::now().checked_add(t))].into_iter().flatten().min();
        let got = within(by, f.up.read()).await.map_err(error::body)?;
        let b = match got {
            Ok(Some(b)) => f.unpack.next(b)?,
            Ok(None) => {
                let last = f.unpack.end()?;
                f.unpack = Unpack::No;
                if last.is_empty() {
                    return Ok(None);
                }
                last
            }
            Err(_) => return Err("the answer was cut off, or its server took too long over it".into()),
        };
        if !b.is_empty() {
            return Ok(Some((b.into(), f)));
        }
    }
}

impl Response {
    /// `length`: its body's, if that's known.
    pub(crate) fn new(status: StatusCode, headers: HeaderMap, url: Url, from: From_, length: Option<u64>) -> Response {
        let from: Pin<Box<dyn futures_core::Stream<Item = _>>> = Box::pin(futures_util::stream::try_unfold(from, next));
        Response::of(status, headers, url, Coming { from: Here(from), left: length }.boxed())
    }

    pub(crate) fn of(status: StatusCode, headers: HeaderMap, url: Url, body: BoxBody<Bytes, BoxError>) -> Response {
        let mut res = http::Response::new(body);
        (*res.status_mut(), *res.headers_mut()) = (status, headers);
        Response { res, url: Box::new(url) }
    }

    pub fn status(&self) -> StatusCode {
        self.res.status()
    }

    /// (What combd speaks.)
    pub fn version(&self) -> Version {
        self.res.version()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.res.headers()
    }

    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.res.headers_mut()
    }

    pub fn content_length(&self) -> Option<u64> {
        self.res.body().size_hint().exact()
    }

    #[cfg(feature = "cookies")]
    pub fn cookies<'a>(&'a self) -> impl Iterator<Item = super::cookie::Cookie<'a>> + 'a {
        super::cookie::of(self.headers())
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// (A cell isn't told.)
    pub fn remote_addr(&self) -> Option<std::net::SocketAddr> {
        None
    }

    pub fn extensions(&self) -> &http::Extensions {
        self.res.extensions()
    }

    pub fn extensions_mut(&mut self) -> &mut http::Extensions {
        self.res.extensions_mut()
    }

    pub async fn text(self) -> Result<String> {
        #[cfg(feature = "charset")]
        return self.text_with_charset("utf-8").await;
        #[cfg(not(feature = "charset"))]
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }

    #[cfg(feature = "charset")]
    pub async fn text_with_charset(self, default_encoding: &str) -> Result<String> {
        let mime = self.headers().get(super::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()?.parse::<mime::Mime>().ok());
        let name = mime.as_ref().and_then(|m| m.get_param("charset")).map_or(default_encoding, |c| c.as_str());
        let encoding = encoding_rs::Encoding::for_label(name.as_bytes()).unwrap_or(encoding_rs::UTF_8);
        Ok(encoding.decode(&self.bytes().await?).0.into_owned())
    }

    #[cfg(feature = "json")]
    pub async fn json<T: serde::de::DeserializeOwned>(self) -> Result<T> {
        serde_json::from_slice(&self.bytes().await?).map_err(error::decode)
    }

    pub async fn bytes(self) -> Result<Bytes> {
        self.res.into_body().collect().await.map(|b| b.to_bytes()).map_err(error::decode)
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        while let Some(f) = self.res.body_mut().frame().await {
            if let Ok(b) = f.map_err(error::decode)?.into_data() {
                return Ok(Some(b));
            }
        }
        Ok(None)
    }

    #[cfg(feature = "stream")]
    pub fn bytes_stream(self) -> impl futures_core::Stream<Item = Result<Bytes>> {
        http_body_util::BodyDataStream::new(self.res.into_body().map_err(error::decode))
    }

    pub fn error_for_status(self) -> Result<Self> {
        self.error_for_status_ref()?;
        Ok(self)
    }

    pub fn error_for_status_ref(&self) -> Result<&Self> {
        let s = self.status();
        if s.is_client_error() || s.is_server_error() { Err(error::Error::status_code(s, *self.url.clone())) } else { Ok(self) }
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Response").field("url", &self.url().as_str()).field("status", &self.status()).field("headers", self.headers()).finish()
    }
}

impl From<Response> for Body {
    fn from(r: Response) -> Body {
        Body::wrap(r.res.into_body())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ResponseUrl(Url);

/// For an `http::Response` to be made into a [`Response`], with its URL.
pub trait ResponseBuilderExt {
    fn url(self, url: Url) -> Self;
}

impl ResponseBuilderExt for http::response::Builder {
    fn url(self, url: Url) -> Self {
        self.extension(ResponseUrl(url))
    }
}

impl<T: Into<Body>> From<http::Response<T>> for Response {
    fn from(r: http::Response<T>) -> Response {
        let (mut parts, body) = r.into_parts();
        let url = parts.extensions.remove::<ResponseUrl>().map_or_else(|| Url::parse("http://no.url.provided.local").unwrap(), |u| u.0);
        Response { res: http::Response::from_parts(parts, body.into().map_err(Into::into).boxed()), url: Box::new(url) }
    }
}

impl From<Response> for http::Response<Body> {
    fn from(r: Response) -> http::Response<Body> {
        r.res.map(Body::wrap)
    }
}
