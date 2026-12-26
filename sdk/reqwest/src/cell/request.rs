use super::body::Body;
use super::client::Client;
use super::error::{self, Error, Result};
use super::header::{self, HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use super::{Method, Response, Url, Version};
use http::Extensions;
use percent_encoding::percent_decode_str;
use serde::Serialize;
use std::fmt;
use std::future::Future;
use std::time::Duration;

pub trait IntoUrl: sealed::IntoUrl {}

impl IntoUrl for Url {}
impl IntoUrl for String {}
impl IntoUrl for &str {}
impl IntoUrl for &String {}

mod sealed {
    use super::*;

    pub trait IntoUrl {
        fn into_url(self) -> Result<Url>;
        fn as_str(&self) -> &str;
    }

    impl IntoUrl for Url {
        fn into_url(self) -> Result<Url> {
            if self.has_host() { Ok(self) } else { Err(error::bad_scheme(self)) }
        }
        fn as_str(&self) -> &str {
            self.as_ref()
        }
    }

    impl IntoUrl for &str {
        fn into_url(self) -> Result<Url> {
            Url::parse(self).map_err(error::builder)?.into_url()
        }
        fn as_str(&self) -> &str {
            self
        }
    }

    impl IntoUrl for String {
        fn into_url(self) -> Result<Url> {
            (&*self).into_url()
        }
        fn as_str(&self) -> &str {
            self
        }
    }

    impl IntoUrl for &String {
        fn into_url(self) -> Result<Url> {
            (&**self).into_url()
        }
        fn as_str(&self) -> &str {
            self
        }
    }
}

pub struct Request {
    pub(crate) method: Method,
    pub(crate) url: Url,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Option<Body>,
    pub(crate) timeout: Option<Duration>,
    version: Version,
    extensions: Extensions,
}

impl Request {
    pub fn new(method: Method, url: Url) -> Self {
        Request { method, url, headers: HeaderMap::new(), body: None, timeout: None, version: Version::default(), extensions: Extensions::new() }
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn method_mut(&mut self) -> &mut Method {
        &mut self.method
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn url_mut(&mut self) -> &mut Url {
        &mut self.url
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    pub fn body(&self) -> Option<&Body> {
        self.body.as_ref()
    }

    pub fn body_mut(&mut self) -> &mut Option<Body> {
        &mut self.body
    }

    pub fn timeout(&self) -> Option<&Duration> {
        self.timeout.as_ref()
    }

    pub fn timeout_mut(&mut self) -> &mut Option<Duration> {
        &mut self.timeout
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn version_mut(&mut self) -> &mut Version {
        &mut self.version
    }

    /// None if its body is a stream.
    pub fn try_clone(&self) -> Option<Request> {
        let body = match &self.body {
            Some(b) => Some(b.try_clone()?),
            None => None,
        };
        Some(Request { method: self.method.clone(), url: self.url.clone(), headers: self.headers.clone(), body, timeout: self.timeout, version: self.version, extensions: self.extensions.clone() })
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Request").field("method", &self.method).field("url", &self.url).field("headers", &self.headers).finish()
    }
}

impl<T: Into<Body>> TryFrom<http::Request<T>> for Request {
    type Error = Error;

    fn try_from(req: http::Request<T>) -> Result<Self> {
        let (p, body) = req.into_parts();
        let url = Url::parse(&p.uri.to_string()).map_err(error::builder)?;
        Ok(Request { method: p.method, url, headers: p.headers, body: Some(body.into()), timeout: None, version: p.version, extensions: p.extensions })
    }
}

impl TryFrom<Request> for http::Request<Body> {
    type Error = Error;

    fn try_from(r: Request) -> Result<Self> {
        let mut req = http::Request::builder().version(r.version).method(r.method).uri(r.url.as_str()).body(r.body.unwrap_or_default()).map_err(error::builder)?;
        (*req.headers_mut(), *req.extensions_mut()) = (r.headers, r.extensions);
        Ok(req)
    }
}

#[must_use = "RequestBuilder does nothing until you 'send' it"]
pub struct RequestBuilder {
    client: Client,
    request: Result<Request>,
}

impl RequestBuilder {
    pub(crate) fn new(client: Client, mut request: Result<Request>) -> RequestBuilder {
        let auth = request.as_mut().ok().and_then(|r| authority(&mut r.url));
        let b = RequestBuilder { client, request };
        match auth {
            Some((user, password)) => b.basic_auth(user, password),
            None => b,
        }
    }

    pub fn from_parts(client: Client, request: Request) -> RequestBuilder {
        RequestBuilder { client, request: Ok(request) }
    }

    /// Do `f` to it, unless it's no good already.
    fn with(mut self, f: impl FnOnce(&mut Request) -> Result<()>) -> RequestBuilder {
        if let Ok(r) = &mut self.request {
            if let Err(e) = f(r) {
                self.request = Err(e);
            }
        }
        self
    }

    pub fn header<K, V>(self, key: K, value: V) -> RequestBuilder
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.with(|r| {
            let key = HeaderName::try_from(key).map_err(|e| error::builder(e.into()))?;
            r.headers.append(key, HeaderValue::try_from(value).map_err(|e| error::builder(e.into()))?);
            Ok(())
        })
    }

    fn secret(self, value: String) -> RequestBuilder {
        self.with(|r| {
            let mut v = HeaderValue::from_str(&value).map_err(|e| error::builder(http::Error::from(e)))?;
            v.set_sensitive(true);
            r.headers.append(header::AUTHORIZATION, v);
            Ok(())
        })
    }

    /// These take the place of any it has by the same names.
    pub fn headers(self, headers: HeaderMap) -> RequestBuilder {
        self.with(|r| {
            r.headers.extend(headers);
            Ok(())
        })
    }

    pub fn basic_auth<U: fmt::Display, P: fmt::Display>(self, username: U, password: Option<P>) -> RequestBuilder {
        use base64::Engine;
        let password = password.map(|p| p.to_string()).unwrap_or_default();
        self.secret(format!("Basic {}", base64::prelude::BASE64_STANDARD.encode(format!("{username}:{password}"))))
    }

    pub fn bearer_auth<T: fmt::Display>(self, token: T) -> RequestBuilder {
        self.secret(format!("Bearer {token}"))
    }

    pub fn body<T: Into<Body>>(self, body: T) -> RequestBuilder {
        self.with(|r| {
            r.body = Some(body.into());
            Ok(())
        })
    }

    pub fn timeout(self, timeout: Duration) -> RequestBuilder {
        self.with(|r| {
            r.timeout = Some(timeout);
            Ok(())
        })
    }

    #[cfg(feature = "multipart")]
    pub fn multipart(self, form: super::multipart::Form) -> RequestBuilder {
        let b = self.header(CONTENT_TYPE, format!("multipart/form-data; boundary={}", form.boundary()));
        let b = match form.length() {
            Some(n) => b.header(header::CONTENT_LENGTH, n),
            None => b,
        };
        b.body(form.into_body())
    }

    pub fn query<T: Serialize + ?Sized>(self, query: &T) -> RequestBuilder {
        self.with(|r| {
            let done = query.serialize(serde_urlencoded::Serializer::new(&mut r.url.query_pairs_mut())).map(|_| ());
            if r.url.query() == Some("") {
                r.url.set_query(None);
            }
            done.map_err(error::builder)
        })
    }

    pub fn version(self, version: Version) -> RequestBuilder {
        self.with(|r| {
            r.version = version;
            Ok(())
        })
    }

    pub fn form<T: Serialize + ?Sized>(self, form: &T) -> RequestBuilder {
        self.with(|r| {
            let body = serde_urlencoded::to_string(form).map_err(error::builder)?;
            r.headers.entry(CONTENT_TYPE).or_insert(HeaderValue::from_static("application/x-www-form-urlencoded"));
            r.body = Some(body.into());
            Ok(())
        })
    }

    #[cfg(feature = "json")]
    pub fn json<T: Serialize + ?Sized>(self, json: &T) -> RequestBuilder {
        self.with(|r| {
            let body = serde_json::to_vec(json).map_err(error::builder)?;
            r.headers.entry(CONTENT_TYPE).or_insert(HeaderValue::from_static("application/json"));
            r.body = Some(body.into());
            Ok(())
        })
    }

    pub fn build(self) -> Result<Request> {
        self.request
    }

    pub fn build_split(self) -> (Client, Result<Request>) {
        (self.client, self.request)
    }

    pub fn send(self) -> impl Future<Output = Result<Response>> {
        self.client.run(self.request)
    }

    pub fn try_clone(&self) -> Option<RequestBuilder> {
        let request = self.request.as_ref().ok()?.try_clone()?;
        Some(RequestBuilder { client: self.client.clone(), request: Ok(request) })
    }
}

/// The real one has these on wasm, for browsers, and other crates call them
/// there. A node isn't a browser, so they change nothing.
macro_rules! browsers {
    ($($name:ident)*) => {
        impl RequestBuilder {
            $(pub fn $name(self) -> RequestBuilder {
                self
            })*
        }
    };
}
browsers! {
    fetch_mode_no_cors fetch_credentials_same_origin fetch_credentials_include fetch_credentials_omit
    fetch_cache_default fetch_cache_no_store fetch_cache_reload fetch_cache_no_cache fetch_cache_force_cache fetch_cache_only_if_cached
}

impl fmt::Debug for RequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.request {
            Ok(r) => f.debug_struct("RequestBuilder").field("method", &r.method).field("url", &r.url).field("headers", &r.headers).finish(),
            Err(e) => f.debug_struct("RequestBuilder").field("error", e).finish(),
        }
    }
}

/// The user and password in `url`, taken out of it.
fn authority(url: &mut Url) -> Option<(String, Option<String>)> {
    let text = |s: &str| percent_decode_str(s).decode_utf8().ok().map(String::from);
    let (user, password) = (text(url.username())?, url.password().and_then(text));
    if user.is_empty() && password.is_none() {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some((user, password))
}
