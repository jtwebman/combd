//! Redirects are followed here, one request at a time, so a policy sees each
//! and the node checks each like any other: its host, and its address.

use super::error::{self, Result};
use super::header::{self, HeaderMap, HeaderName, HeaderValue};
use super::{BoxError, StatusCode, Url};
use std::fmt;

pub struct Policy(Kind);

enum Kind {
    Custom(Box<dyn Fn(Attempt) -> Action + Send + Sync + 'static>),
    Limit(usize),
    None,
}

#[derive(Debug)]
pub struct Attempt<'a> {
    status: StatusCode,
    next: &'a Url,
    previous: &'a [Url],
}

#[derive(Debug)]
pub struct Action(Do);

#[derive(Debug)]
enum Do {
    Follow,
    Stop,
    Error(BoxError),
}

impl Policy {
    pub fn limited(max: usize) -> Self {
        Policy(Kind::Limit(max))
    }

    pub fn none() -> Self {
        Policy(Kind::None)
    }

    pub fn custom<T: Fn(Attempt) -> Action + Send + Sync + 'static>(policy: T) -> Self {
        Policy(Kind::Custom(Box::new(policy)))
    }

    pub fn redirect(&self, attempt: Attempt) -> Action {
        match &self.0 {
            Kind::Custom(f) => f(attempt),
            // (The first of `previous` is where it all began.)
            Kind::Limit(max) if attempt.previous.len() > *max => attempt.error("too many redirects"),
            Kind::Limit(_) => attempt.follow(),
            Kind::None => attempt.stop(),
        }
    }

    /// Follow this one? `been`: where it has been, the last of them being
    /// what sent it on.
    pub(crate) fn goes(&self, status: StatusCode, next: &Url, been: &[Url], https_only: bool) -> Result<bool> {
        let last = &been[been.len() - 1];
        match self.redirect(Attempt { status, next, previous: been }).0 {
            Do::Stop => Ok(false),
            Do::Error(e) => Err(error::redirect(e, last.clone())),
            Do::Follow if !matches!(next.scheme(), "http" | "https") => Err(error::bad_scheme(next.clone())),
            Do::Follow if https_only && next.scheme() != "https" => Err(error::redirect(error::bad_scheme(next.clone()), next.clone())),
            // As combd's own `fetch` says.
            Do::Follow if last.scheme() == "https" && next.scheme() != "https" => Err(error::redirect("combd doesn't follow one from https to http", next.clone())),
            Do::Follow => Ok(true),
        }
    }
}

impl Default for Policy {
    fn default() -> Policy {
        Policy::limited(10)
    }
}

impl fmt::Debug for Policy {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.0 {
            Kind::Custom(_) => f.write_str("Policy(Custom)"),
            Kind::Limit(n) => write!(f, "Policy(Limit({n}))"),
            Kind::None => f.write_str("Policy(None)"),
        }
    }
}

impl<'a> Attempt<'a> {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn url(&self) -> &Url {
        self.next
    }

    pub fn previous(&self) -> &[Url] {
        self.previous
    }

    pub fn follow(self) -> Action {
        Action(Do::Follow)
    }

    pub fn stop(self) -> Action {
        Action(Do::Stop)
    }

    pub fn error<E: Into<BoxError>>(self, error: E) -> Action {
        Action(Do::Error(error.into()))
    }
}

/// What another origin still gets of a request's headers, as for combd's own
/// `fetch`: any other may be a key, whatever it's called.
const HARMLESS: [HeaderName; 5] = [header::ACCEPT, header::ACCEPT_LANGUAGE, header::ACCEPT_ENCODING, header::CONTENT_TYPE, header::USER_AGENT];

/// `headers` for `next`, coming from `last`.
pub(crate) fn carry(headers: &mut HeaderMap, next: &Url, last: &Url, referer: bool) {
    if next.origin() != last.origin() {
        let keep: Vec<_> = headers.iter().filter(|(k, _)| HARMLESS.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        headers.clear();
        headers.extend(keep);
    }
    if referer {
        let mut from = super::client::nameless(last);
        from.set_fragment(None);
        if let Ok(v) = HeaderValue::from_str(from.as_str()) {
            headers.insert(header::REFERER, v);
        }
    }
}
