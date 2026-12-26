use super::{BoxError, StatusCode, Url};
use combd_sdk::fetch;
use std::error::Error as StdError;
use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

/// As reqwest's: what went wrong, for which URL, and under it (`source`) what
/// combd said.
pub struct Error(Box<Inner>);

struct Inner {
    kind: Kind,
    source: Option<BoxError>,
    url: Option<Url>,
}

#[derive(Debug)]
pub(crate) enum Kind {
    Builder,
    Request,
    Redirect,
    Status(StatusCode),
    Body,
    Decode,
}

impl Error {
    pub(crate) fn new(kind: Kind, source: impl Into<BoxError>) -> Error {
        Error(Box::new(Inner { kind, source: Some(source.into()), url: None }))
    }

    pub(crate) fn status_code(status: StatusCode, url: Url) -> Error {
        Error(Box::new(Inner { kind: Kind::Status(status), source: None, url: Some(url) }))
    }

    pub(crate) fn or_url(self, url: &Url) -> Error {
        if self.0.url.is_some() { self } else { self.with_url(url.clone()) }
    }

    pub fn url(&self) -> Option<&Url> {
        self.0.url.as_ref()
    }

    pub fn url_mut(&mut self) -> Option<&mut Url> {
        self.0.url.as_mut()
    }

    pub fn with_url(mut self, url: Url) -> Self {
        self.0.url = Some(url);
        self
    }

    pub fn without_url(mut self) -> Self {
        self.0.url = None;
        self
    }

    pub fn is_builder(&self) -> bool {
        matches!(self.0.kind, Kind::Builder)
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.0.kind, Kind::Redirect)
    }

    pub fn is_status(&self) -> bool {
        matches!(self.0.kind, Kind::Status(_))
    }

    pub fn is_timeout(&self) -> bool {
        self.under().any(|e| e.is::<TimedOut>() || e.downcast_ref::<fetch::Error>().is_some_and(|e| e.kind == fetch::Kind::Timeout))
    }

    pub fn is_request(&self) -> bool {
        matches!(self.0.kind, Kind::Request)
    }

    /// None of the request went out: there was no connection, or combd didn't
    /// make one (the host isn't in the `fetch` list, or a limit was reached).
    pub fn is_connect(&self) -> bool {
        self.under().any(|e| e.downcast_ref::<fetch::Error>().is_some_and(|e| !e.sent && e.kind != fetch::Kind::Bad))
    }

    pub fn is_body(&self) -> bool {
        matches!(self.0.kind, Kind::Body)
    }

    pub fn is_decode(&self) -> bool {
        matches!(self.0.kind, Kind::Decode)
    }

    pub fn is_upgrade(&self) -> bool {
        false
    }

    pub fn status(&self) -> Option<StatusCode> {
        if let Kind::Status(s) = self.0.kind { Some(s) } else { None }
    }

    /// All that's under it.
    fn under(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        std::iter::successors(self.source(), |e: &&(dyn StdError + 'static)| (**e).source())
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut b = f.debug_struct("reqwest::Error");
        b.field("kind", &self.0.kind);
        if let Some(url) = &self.0.url {
            b.field("url", &url.as_str());
        }
        if let Some(source) = &self.0.source {
            b.field("source", source);
        }
        b.finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.0.kind {
            Kind::Builder => f.write_str("builder error")?,
            Kind::Request => f.write_str("error sending request")?,
            Kind::Body => f.write_str("request or response body error")?,
            Kind::Decode => f.write_str("error decoding response body")?,
            Kind::Redirect => f.write_str("error following redirect")?,
            Kind::Status(s) => write!(f, "HTTP status {} error ({s})", if s.is_client_error() { "client" } else { "server" })?,
        }
        match &self.0.url {
            Some(url) => write!(f, " for url ({url})"),
            None => Ok(()),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.source.as_ref().map(|e| &**e as _)
    }
}

pub(crate) fn builder(e: impl Into<BoxError>) -> Error {
    Error::new(Kind::Builder, e)
}

pub(crate) fn request(e: impl Into<BoxError>) -> Error {
    Error::new(Kind::Request, e)
}

pub(crate) fn body(e: impl Into<BoxError>) -> Error {
    Error::new(Kind::Body, e)
}

pub(crate) fn decode(e: impl Into<BoxError>) -> Error {
    Error::new(Kind::Decode, e)
}

pub(crate) fn redirect(e: impl Into<BoxError>, url: Url) -> Error {
    Error::new(Kind::Redirect, e).with_url(url)
}

pub(crate) fn bad_scheme(url: Url) -> Error {
    builder("URL scheme is not allowed").with_url(url)
}

#[derive(Debug)]
pub(crate) struct TimedOut;

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("operation timed out")
    }
}

impl StdError for TimedOut {}
