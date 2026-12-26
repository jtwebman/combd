//! Cookies, with the same crates under them as reqwest has.

use super::header::{HeaderMap, HeaderValue, SET_COOKIE};
use super::Url;
use std::fmt;
use std::sync::RwLock;
use std::time::SystemTime;

pub trait CookieStore: Send + Sync {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url);
    fn cookies(&self, url: &Url) -> Option<HeaderValue>;
}

pub struct Cookie<'a>(::cookie::Cookie<'a>);

/// (It's the instance's: another node's requests, or a new instance's, start
/// with none.)
#[derive(Debug, Default)]
pub struct Jar(RwLock<cookie_store::CookieStore>);

pub(crate) fn of(headers: &HeaderMap) -> impl Iterator<Item = Cookie<'_>> {
    headers.get_all(SET_COOKIE).iter().filter_map(parse).map(Cookie)
}

fn parse(v: &HeaderValue) -> Option<::cookie::Cookie<'_>> {
    ::cookie::Cookie::parse(std::str::from_utf8(v.as_bytes()).ok()?).ok()
}

impl Cookie<'_> {
    pub fn name(&self) -> &str {
        self.0.name()
    }

    pub fn value(&self) -> &str {
        self.0.value()
    }

    pub fn http_only(&self) -> bool {
        self.0.http_only().unwrap_or(false)
    }

    pub fn secure(&self) -> bool {
        self.0.secure().unwrap_or(false)
    }

    pub fn same_site_lax(&self) -> bool {
        self.0.same_site() == Some(::cookie::SameSite::Lax)
    }

    pub fn same_site_strict(&self) -> bool {
        self.0.same_site() == Some(::cookie::SameSite::Strict)
    }

    pub fn path(&self) -> Option<&str> {
        self.0.path()
    }

    pub fn domain(&self) -> Option<&str> {
        self.0.domain()
    }

    pub fn max_age(&self) -> Option<std::time::Duration> {
        self.0.max_age().and_then(|d| d.try_into().ok())
    }

    pub fn expires(&self) -> Option<SystemTime> {
        if let Some(::cookie::Expiration::DateTime(at)) = self.0.expires() { Some(at.into()) } else { None }
    }
}

impl fmt::Debug for Cookie<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Jar {
    pub fn add_cookie_str(&self, cookie: &str, url: &Url) {
        let c = ::cookie::Cookie::parse(cookie).ok().map(|c| c.into_owned());
        self.0.write().unwrap().store_response_cookies(c.into_iter(), url);
    }
}

impl CookieStore for Jar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let all = cookie_headers.filter_map(parse).map(|c| c.into_owned());
        self.0.write().unwrap().store_response_cookies(all, url);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let all: Vec<_> = self.0.read().unwrap().get_request_values(url).map(|(k, v)| format!("{k}={v}")).collect();
        if all.is_empty() { None } else { HeaderValue::from_str(&all.join("; ")).ok() }
    }
}
