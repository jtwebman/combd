use super::body::{Body, Inner as Content};
use super::decode::Takes;
use super::error::{self, Error, Result};
use super::header::{self, HeaderMap, HeaderName, HeaderValue};
use super::redirect::{self, Policy};
use super::response::{From_, Response};
use super::{tls, within, Certificate, Here, Identity, IntoUrl, Method, Proxy, Request, RequestBuilder, StatusCode, Url};
use bytes::Bytes;
use combd_sdk::fetch::{Answer, Fetch};
use combd_sdk::task::fetch::Open;
use http_body_util::BodyExt;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Settings, for requests to have in common. It holds no connections: the
/// node keeps those, for every request of the process.
#[derive(Clone)]
pub struct Client(Arc<Config>);

#[must_use]
#[derive(Debug)]
pub struct ClientBuilder {
    config: Config,
    error: Option<Error>,
    proxies: bool,
    /// What it was asked for that a cell can't do, by who asked.
    cant: Vec<(&'static str, &'static str)>,
}

struct Config {
    headers: HeaderMap,
    timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    redirect: Policy,
    referer: bool,
    https_only: bool,
    takes: Takes,
    #[cfg(feature = "cookies")]
    cookies: Option<Arc<dyn super::cookie::CookieStore>>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut s = f.debug_struct("Config");
        s.field("accepts", &self.takes).field("redirect_policy", &self.redirect).field("referer", &self.referer).field("default_headers", &self.headers);
        s.field("timeout", &self.timeout).field("read_timeout", &self.read_timeout).field("connect_timeout", &self.connect_timeout).field("https_only", &self.https_only).finish()
    }
}

const CA: &str = "in a cell the node checks certificates. For a CA of your own, give the host a `ca` in the `fetch` list in combd.toml";
const TLS: &str = "in a cell the node does TLS, its own way";
const ROUTE: &str = "in a cell the node makes the connections, to the address DNS gives";

impl Default for ClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientBuilder {
    pub fn new() -> Self {
        let headers = HeaderMap::from_iter([(header::ACCEPT, HeaderValue::from_static("*/*"))]);
        let config = Config {
            headers,
            timeout: None,
            read_timeout: None,
            connect_timeout: None,
            redirect: Policy::default(),
            referer: true,
            https_only: false,
            takes: Takes::default(),
            #[cfg(feature = "cookies")]
            cookies: None,
        };
        ClientBuilder { config, error: None, proxies: false, cant: vec![] }
    }

    /// An error if the client was to be something a cell can't have: it's
    /// never quietly another client than the one asked for.
    pub fn build(self) -> Result<Client> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if self.proxies {
            return Err(error::builder("proxy: a cell has none, its requests go straight from the node to the server"));
        }
        if let Some((what, why)) = self.cant.first() {
            return Err(error::builder(format!("{what}: {why}")));
        }
        Ok(Client(Arc::new(self.config)))
    }

    fn set(mut self, f: impl FnOnce(&mut Config)) -> Self {
        f(&mut self.config);
        self
    }

    /// `what` was asked for, if `on`, or isn't any more.
    fn cant(mut self, on: bool, what: &'static str, why: &'static str) -> Self {
        self.cant.retain(|(w, _)| *w != what);
        if on {
            self.cant.push((what, why));
        }
        self
    }

    pub fn user_agent<V>(mut self, value: V) -> Self
    where
        V: TryInto<HeaderValue>,
        V::Error: Into<http::Error>,
    {
        match value.try_into() {
            Ok(v) => drop(self.config.headers.insert(header::USER_AGENT, v)),
            Err(e) => self.error = Some(error::builder(e.into())),
        }
        self
    }

    pub fn default_headers(self, headers: HeaderMap) -> Self {
        self.set(|c| c.headers.extend(headers))
    }

    #[cfg(feature = "cookies")]
    pub fn cookie_store(self, enable: bool) -> Self {
        self.set(|c| c.cookies = if enable { Some(Arc::new(super::cookie::Jar::default())) } else { None })
    }

    #[cfg(feature = "cookies")]
    pub fn cookie_provider<C: super::cookie::CookieStore + 'static>(self, store: Arc<C>) -> Self {
        self.set(|c| c.cookies = Some(store))
    }

    #[cfg(feature = "gzip")]
    pub fn gzip(self, enable: bool) -> Self {
        self.set(|c| c.takes.gzip = enable)
    }

    #[cfg(feature = "brotli")]
    pub fn brotli(self, enable: bool) -> Self {
        self.set(|c| c.takes.brotli = enable)
    }

    #[cfg(feature = "deflate")]
    pub fn deflate(self, enable: bool) -> Self {
        self.set(|c| c.takes.deflate = enable)
    }

    /// (A cell never asks for it, so nothing comes in it.)
    #[cfg(feature = "zstd")]
    pub fn zstd(self, _: bool) -> Self {
        self
    }

    pub fn no_gzip(self) -> Self {
        self.set(|c| c.takes.gzip = false)
    }

    pub fn no_brotli(self) -> Self {
        self.set(|c| c.takes.brotli = false)
    }

    pub fn no_deflate(self) -> Self {
        self.set(|c| c.takes.deflate = false)
    }

    pub fn no_zstd(self) -> Self {
        self
    }

    pub fn redirect(self, policy: Policy) -> Self {
        self.set(|c| c.redirect = policy)
    }

    pub fn referer(self, enable: bool) -> Self {
        self.set(|c| c.referer = enable)
    }

    pub fn https_only(self, enabled: bool) -> Self {
        self.set(|c| c.https_only = enabled)
    }

    pub fn timeout(self, timeout: Duration) -> Self {
        self.set(|c| c.timeout = Some(timeout))
    }

    pub fn read_timeout(self, timeout: Duration) -> Self {
        self.set(|c| c.read_timeout = Some(timeout))
    }

    pub fn connect_timeout(self, timeout: Duration) -> Self {
        self.set(|c| c.connect_timeout = Some(timeout))
    }

    pub fn proxy(mut self, _: Proxy) -> Self {
        self.proxies = true;
        self
    }

    pub fn no_proxy(mut self) -> Self {
        self.proxies = false;
        self
    }

    // What the node decides, and won't be told: a client that needs it isn't
    // built.

    /// `true` is an error: a server's certificate is always checked.
    pub fn danger_accept_invalid_certs(self, accept: bool) -> Self {
        self.cant(accept, "danger_accept_invalid_certs", CA)
    }

    /// `true` is an error: a server's certificate is always checked.
    pub fn danger_accept_invalid_hostnames(self, accept: bool) -> Self {
        self.cant(accept, "danger_accept_invalid_hostnames", CA)
    }

    pub fn add_root_certificate(self, _: Certificate) -> Self {
        self.cant(true, "add_root_certificate", CA)
    }

    pub fn tls_built_in_root_certs(self, on: bool) -> Self {
        self.cant(!on, "tls_built_in_root_certs", CA)
    }

    pub fn tls_built_in_webpki_certs(self, on: bool) -> Self {
        self.cant(!on, "tls_built_in_webpki_certs", CA)
    }

    /// (The node has its own.)
    pub fn tls_built_in_native_certs(self, _: bool) -> Self {
        self
    }

    pub fn identity(self, _: Identity) -> Self {
        self.cant(true, "identity", "a cell can't send a client's certificate")
    }

    pub fn tls_sni(self, on: bool) -> Self {
        self.cant(!on, "tls_sni", TLS)
    }

    /// (The node speaks 1.2 and 1.3.)
    pub fn min_tls_version(self, version: tls::Version) -> Self {
        self.cant(version > tls::Version::TLS_1_2, "min_tls_version", TLS)
    }

    pub fn max_tls_version(self, version: tls::Version) -> Self {
        self.cant(version < tls::Version::TLS_1_3, "max_tls_version", TLS)
    }

    pub fn http2_prior_knowledge(self) -> Self {
        self.cant(true, "http2_prior_knowledge", "a cell's requests go over HTTP/1.1")
    }

    pub fn resolve(self, _: &str, _: SocketAddr) -> Self {
        self.cant(true, "resolve", ROUTE)
    }

    pub fn resolve_to_addrs(self, _: &str, _: &[SocketAddr]) -> Self {
        self.cant(true, "resolve_to_addrs", ROUTE)
    }

    pub fn local_address<T: Into<Option<IpAddr>>>(self, addr: T) -> Self {
        let on = addr.into().is_some();
        self.cant(on, "local_address", ROUTE)
    }
}

/// What tunes a connection. The node keeps those, so these change nothing.
macro_rules! tuning {
    ($($name:ident($($arg:ty),*))*) => {
        impl ClientBuilder {
            $(pub fn $name(self, $(_: $arg),*) -> Self {
                self
            })*
        }
    };
}
tuning! {
    use_rustls_tls() use_native_tls() http1_only() http1_title_case_headers()
    connection_verbose(bool) tcp_nodelay(bool) pool_max_idle_per_host(usize)
    hickory_dns(bool) trust_dns(bool) no_hickory_dns() no_trust_dns()
    pool_idle_timeout(impl Into<Option<Duration>>) tcp_keepalive(impl Into<Option<Duration>>)
    tcp_keepalive_interval(impl Into<Option<Duration>>) tcp_keepalive_retries(impl Into<Option<u32>>)
    tcp_user_timeout(impl Into<Option<Duration>>)
    http1_ignore_invalid_headers_in_responses(bool) http1_allow_spaces_after_header_name_in_responses(bool)
    http1_allow_obsolete_multiline_headers_in_responses(bool)
    http2_initial_stream_window_size(impl Into<Option<u32>>) http2_initial_connection_window_size(impl Into<Option<u32>>)
    http2_adaptive_window(bool) http2_max_frame_size(impl Into<Option<u32>>) http2_max_header_list_size(u32)
    http2_keep_alive_interval(impl Into<Option<Duration>>) http2_keep_alive_timeout(Duration) http2_keep_alive_while_idle(bool)
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_tuple("Client").field(&self.0).finish()
    }
}

impl Client {
    pub fn new() -> Client {
        ClientBuilder::new().build().expect("Client::new()")
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    pub fn get<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn put<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::PUT, url)
    }

    pub fn patch<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::PATCH, url)
    }

    pub fn delete<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::DELETE, url)
    }

    pub fn head<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }

    pub fn request<U: IntoUrl>(&self, method: Method, url: U) -> RequestBuilder {
        RequestBuilder::new(self.clone(), url.into_url().map(|url| Request::new(method, url)))
    }

    pub fn execute(&self, request: Request) -> impl Future<Output = Result<Response>> {
        self.clone().run(Ok(request))
    }

    pub(crate) fn run(self, request: Result<Request>) -> impl Future<Output = Result<Response>> {
        let all: Pin<Box<dyn Future<Output = Result<Response>>>> = Box::pin(async move {
            let (r, now) = (request?, Instant::now());
            // (A time past what the clock can say is no limit.)
            let until = r.timeout.or(self.0.timeout).and_then(|t| now.checked_add(t));
            let head_by = [until, self.0.read_timeout.and_then(|t| now.checked_add(t))].into_iter().flatten().min();
            let url = r.url.clone();
            match within(head_by, self.0.follow(r, until)).await {
                Ok(r) => r.map_err(|e| e.or_url(&url)),
                Err(late) => Err(error::request(late).with_url(url)),
            }
        });
        Here(all)
    }
}

/// An answer's head, and what has the rest of it.
struct Hop {
    status: StatusCode,
    headers: HeaderMap,
    up: Open,
    /// It came whole, as an object's do.
    whole: Option<Bytes>,
}

impl Config {
    /// Ask, and ask again where a redirect says, as the policy has it.
    async fn follow(&self, r: Request, until: Option<Instant>) -> Result<Response> {
        let Request { mut method, mut url, mut headers, body, .. } = r;
        let mut body = Some(body.unwrap_or_default());
        for (k, v) in &self.headers {
            if let header::Entry::Vacant(e) = headers.entry(k) {
                e.insert(v.clone());
            }
        }
        if let (Some(v), header::Entry::Vacant(e)) = (self.takes.header(), headers.entry(header::ACCEPT_ENCODING)) {
            e.insert(v);
        }
        if !matches!(url.scheme(), "http" | "https") || self.https_only && url.scheme() != "https" {
            return Err(error::bad_scheme(url));
        }
        let mut been = vec![];
        loop {
            let again = body.as_ref().and_then(Body::try_clone);
            let mut hop = self.ask(&method, &url, &headers, body.take().unwrap_or_default()).await?;
            #[cfg(feature = "cookies")]
            if let Some(store) = &self.cookies {
                let mut all = hop.headers.get_all(header::SET_COOKIE).iter().peekable();
                if all.peek().is_some() {
                    store.set_cookies(&mut all, &url);
                }
            }
            let s = hop.status.as_u16();
            // What it asks for next. (Any other answer is the answer, and so
            // is one that wants a body again that was a stream.)
            let next = match s {
                303 => Some((if method == Method::HEAD { Method::HEAD } else { Method::GET }, Some(Body::default()))),
                301 | 302 if method == Method::POST => Some((Method::GET, Some(Body::default()))),
                301 | 302 | 307 | 308 => Some((method.clone(), again)),
                _ => None,
            };
            let to = hop.headers.get(header::LOCATION).and_then(|l| url.join(std::str::from_utf8(l.as_bytes()).ok()?).ok());
            if let (Some((m, Some(b))), Some(to)) = (next, to) {
                been.push(url.clone());
                if self.redirect.goes(hop.status, &to, &been, self.https_only)? {
                    if s == 303 || m != method {
                        for k in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_ENCODING, header::TRANSFER_ENCODING] {
                            headers.remove(k);
                        }
                    }
                    redirect::carry(&mut headers, &to, &url, self.referer);
                    (method, url, body) = (m, to, Some(b));
                    continue;
                }
            }
            if let Some(b) = hop.whole {
                let mut unpack = self.takes.unpack(&mut hop.headers);
                let mut all = unpack.next(b.into()).map_err(error::decode)?;
                all.extend(unpack.end().map_err(error::decode)?);
                return Ok(Response::of(hop.status, hop.headers, url, Body::from(all).map_err(Into::into).boxed()));
            }
            let said = hop.headers.get(header::CONTENT_LENGTH).and_then(|n| n.to_str().ok()?.parse().ok());
            let none = method == Method::HEAD || matches!(s, 204 | 304);
            let unpack = if none { super::decode::Unpack::No } else { self.takes.unpack(&mut hop.headers) };
            let length = if none { Some(0) } else { said.filter(|_| unpack.is_none()) };
            return Ok(Response::new(hop.status, hop.headers, url, From_ { up: hop.up, unpack, until, each: self.read_timeout }, length));
        }
    }

    /// One request, as combd's own `fetch` makes it.
    async fn ask(&self, method: &Method, url: &Url, headers: &HeaderMap, body: Body) -> Result<Hop> {
        #[cfg_attr(not(feature = "cookies"), allow(unused_mut))]
        let mut cookie: Option<HeaderValue> = None;
        #[cfg(feature = "cookies")]
        if let Some(store) = self.cookies.as_ref().filter(|_| !headers.contains_key(header::COOKIE)) {
            cookie = store.cookies(url);
        }
        // As long as it may be, for each wait on the server: the times the
        // app set are kept here.
        const LONGEST: u64 = 300_000;
        let mut f = Fetch::new(method.as_str(), nameless(url).as_str()).redirects(0).timeout_ms(LONGEST);
        if let Some(t) = self.connect_timeout {
            f = f.connect_timeout_ms(t.as_micros().div_ceil(1000).min(LONGEST as u128) as u64);
        }
        let mut length = None;
        for (k, v) in headers.iter().chain(cookie.as_ref().map(|c| (&header::COOKIE, c))) {
            let text = std::str::from_utf8(v.as_bytes()).map_err(|_| error::request(format!("header {k}: in a cell its value has to be UTF-8")))?;
            match ours(k, text, url)? {
                Frame::No => f = f.header(k.as_str(), text),
                Frame::Length(n) => length = Some(n),
                Frame::Drop => {}
            }
        }
        let wrong = |n: u64| length.is_some_and(|l| l != n);
        let (whole, mut rest) = match body.0 {
            Content::Whole(b) if wrong(b.len() as u64) => return Err(error::request("its content-length isn't its body's")),
            // combd takes 10 MB at once, with its head. A longer one goes as a
            // stream.
            Content::Whole(b) if b.len() > 9 << 20 => {
                f = f.streamed(Some(b.len() as u64));
                (None, Some(Body::from(b)))
            }
            Content::Whole(b) => (Some(b), None),
            Content::Stream(_) if matches!(*method, Method::GET | Method::HEAD) => return Err(error::request("in a cell a GET or a HEAD can't have a stream for a body")),
            Content::Stream(s) => {
                let b = Body(Content::Stream(s));
                f = f.streamed(length.or(b.length()));
                (None, Some(b))
            }
        };
        let f = || whole.as_ref().filter(|b| !b.is_empty()).map_or_else(|| f.clone(), |b| f.clone().body(b.to_vec()));
        let up = f().open_async().await;
        // (An object can't have a stream, nor can a request with a hundred.
        // One that's whole both ways will do.)
        if up.refused() && rest.is_none() {
            let mut a = f().wait().await.map_err(error::request)?;
            let whole = Some(std::mem::take(&mut a.body).into());
            let (status, headers) = head(a)?;
            return Ok(Hop { status, headers, up, whole });
        }
        while let Some(got) = match &mut rest {
            Some(b) => b.frame().await,
            None => None,
        } {
            // (Dropped, `up` breaks off, so the server knows it isn't whole.)
            let Ok(b) = got.map_err(error::request)?.into_data() else { continue };
            if up.write(&b).await.is_err() {
                break; // it takes no more: `answer` says why
            }
        }
        let (status, headers) = head(up.answer().await.map_err(error::request)?)?;
        Ok(Hop { status, headers, up, whole: None })
    }
}

/// `url` without a name and password, which stay here. (One in a `Location`
/// isn't sent, as with reqwest. One in the app's own URL is a header by now.)
pub(crate) fn nameless(url: &Url) -> Url {
    let mut url = url.clone();
    // (Neither fails for http and https.)
    let _ = (url.set_username(""), url.set_password(None));
    url
}

/// What becomes of a header that says how a message is framed, which is the
/// node's to do.
enum Frame {
    /// It isn't one.
    No,
    /// It says no more than the node will.
    Drop,
    Length(u64),
}

fn ours(k: &HeaderName, v: &str, url: &Url) -> Result<Frame> {
    Ok(match k.as_str() {
        "content-length" => Frame::Length(v.parse().map_err(|_| error::request("its content-length isn't a number"))?),
        "host" => {
            let port = url.port().map_or(String::new(), |p| format!(":{p}"));
            let its = format!("{}{port}", url.host_str().unwrap_or(""));
            if !v.eq_ignore_ascii_case(&its) {
                return Err(error::request("in a cell the host header is the URL's host, and can't be another"));
            }
            Frame::Drop
        }
        "upgrade" => return Err(error::request("in a cell a connection can't be upgraded")),
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "te" | "trailer" | "expect" => Frame::Drop,
        _ => Frame::No,
    })
}

fn head(a: Answer) -> Result<(StatusCode, HeaderMap)> {
    let mut headers = HeaderMap::with_capacity(a.headers.len());
    for (k, v) in &a.headers {
        let k = HeaderName::from_bytes(k.as_bytes()).map_err(error::request)?;
        headers.append(k, HeaderValue::from_bytes(v.as_bytes()).map_err(error::request)?);
    }
    Ok((StatusCode::from_u16(a.status).map_err(error::request)?, headers))
}
