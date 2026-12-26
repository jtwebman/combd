use super::error::Result;
use super::header::{HeaderMap, HeaderValue};
use super::{IntoUrl, Url};

/// A cell has none: a client that's given one isn't built, as its requests
/// would go another way than the app says.
#[derive(Clone, Debug)]
pub struct Proxy(());

#[derive(Clone, Debug, Default)]
pub struct NoProxy(());

impl NoProxy {
    pub fn from_env() -> Option<NoProxy> {
        None
    }
    pub fn from_string(_: &str) -> Option<NoProxy> {
        Some(NoProxy(()))
    }
}

impl Proxy {
    pub fn http<U: IntoUrl>(url: U) -> Result<Proxy> {
        url.into_url().map(|_| Proxy(()))
    }
    pub fn https<U: IntoUrl>(url: U) -> Result<Proxy> {
        Proxy::http(url)
    }
    pub fn all<U: IntoUrl>(url: U) -> Result<Proxy> {
        Proxy::http(url)
    }
    pub fn custom<F: Fn(&Url) -> Option<U> + Send + Sync + 'static, U: IntoUrl>(_: F) -> Proxy {
        Proxy(())
    }
    pub fn basic_auth(self, _: &str, _: &str) -> Proxy {
        self
    }
    pub fn custom_http_auth(self, _: HeaderValue) -> Proxy {
        self
    }
    pub fn headers(self, _: HeaderMap) -> Proxy {
        self
    }
    pub fn no_proxy(self, _: Option<NoProxy>) -> Proxy {
        self
    }
}
