//! Outbound HTTP: a cell asks (`fetch`), the node makes the request, and the
//! cell sleeps until the answer is in, as with Postgres.
//!
//! An app reaches only what its manifest lists (`fetch = ["api.example.com",
//! "*.example.com", "*"]`), and nothing by default. Whatever is listed, an
//! address that isn't on the public internet (this machine, its private
//! network, a cloud's metadata service) is refused, unless the manifest names
//! that network *and* the node's owner allows it (`COMBD_FETCH_ALLOW`). The
//! address is checked after DNS and connected to as checked, so a name can't
//! change in between; and all of it again on every redirect.
//!
//! A sidecar is a service the node's owner runs for apps (`COMBD_SIDECARS`).
//! An app asks for it by name, never by address, and gets one the owner lets
//! it use and its manifest lists (`fetch = ["sidecar:recommender"]`). The
//! name is a field of its own, not part of the URL, so no link that people
//! give an app, and no redirect, can lead to a sidecar.
//!
//! An entry of the list may have a CA of its own (`{ host = "a.internal", ca =
//! "$CA" }`). Then that alone vouches for that host, for that process, and
//! nothing else changes: the address is checked as any other.
//!
//! A request is `{"method"?, "url", "headers"?, "timeout_ms"?,
//! "connect_timeout_ms"?, "redirects"?, "sidecar"?}`, a newline, and the body's bytes. (With `sidecar`, the URL is
//! only a path.) An answer is `{"status", "headers",
//! "url"}`, a newline, and the body's; or `{"error", "kind", "sent"}` alone.
//! `kind`: `bad` (the request makes no sense), `denied`, `busy` (a cap),
//! `timeout`, or `failed`. `sent`: some of it went out, so the other end may
//! have acted on it. Nothing here tries a request twice.
//!
//! A request can be a stream (`Fetcher::stream`): its answer is told as it
//! comes, and with `"stream": true` (or its length, `"stream": 1000`) its body
//! follows as it's written. `timeout_ms` is then for each wait on the server,
//! not for all of it.

use crate::pg::{v4, within};
use crate::stream::{Broken, Chunked, End, Got, Rx, Tx, WINDOW};
use serde_json::{json, Value};
use std::collections::HashMap;
use mio::net::TcpStream;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// A request's body and an answer's, each.
pub const MAX_BODY: usize = 10 << 20;
/// A whole request, as a cell hands it over.
pub const MAX_ASK: usize = MAX_BODY + (64 << 10);
const MAX_HEAD: usize = 64 << 10;
const MAX_HEADERS: usize = 100;
const MAX_URL: usize = 8 << 10;
const MAX_TIMEOUT: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(30);
const REDIRECTS: u64 = 5;
const MAX_REDIRECTS: u64 = 10;
/// Addresses of one name to try.
const MAX_TRIED: usize = 4;

// ---- What an app may reach ----

type Net = (IpAddr, u8);

/// One entry of a manifest's `fetch` list.
#[derive(Clone, Debug, PartialEq)]
pub enum Rule {
    /// `*`: any host on the internet, any port.
    Any,
    /// `example.com`, or with `sub`, `*.example.com` (what's under it, not
    /// itself). On ports 80 and 443, or the one it names.
    Host { name: String, sub: bool, port: Option<u16> },
    /// `10.0.0.5`, `10.0.0.0/8`: any port.
    Net(IpAddr, u8),
    /// `sidecar:recommender`: what the node's owner named so.
    Sidecar(String),
}

/// What a process may reach: its list, and the CA (in PEM) of each entry
/// that has one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
    rules: Vec<Rule>,
    cas: Vec<(Rule, String)>,
}

impl List {
    /// combd's own, for what it asks for an app (`pubsub.rs`).
    pub fn of(rules: &[&str]) -> List {
        List { rules: rules.iter().map(|r| rule(r).expect("a rule")).collect(), cas: vec![] }
    }

    pub fn new(p: &crate::manifest::Process) -> List {
        List { rules: p.fetch.clone(), cas: p.fetch_ca.iter().filter_map(|(r, ca)| Some((r.clone(), ca.as_str()?.into()))).collect() }
    }

    /// Who alone vouches for where `ask` goes, if the app says.
    fn ca(&self, ask: &Ask) -> Option<&str> {
        self.cas.iter().find(|(r, _)| covers(std::slice::from_ref(r), ask)).map(|(_, ca)| ca.as_str())
    }
}

/// A letter first: `sidecar:9000` is a host and its port.
fn sidecar_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase()) && crate::manifest::ident(s)
}

pub fn rule(s: &str) -> Result<Rule, String> {
    if s == "*" {
        return Ok(Rule::Any);
    }
    if let Some((ip, bits)) = net(s) {
        return Ok(Rule::Net(ip, bits));
    }
    if let Some(n) = s.strip_prefix("sidecar:").filter(|n| sidecar_name(n)) {
        return Ok(Rule::Sidecar(n.into()));
    }
    let want = "want a host (api.example.com, *.example.com, or with a port, api.example.com:8443), an address (10.0.0.5, 10.0.0.0/8), a sidecar (sidecar:name), or * for any";
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => (h, Some(port_of(p).ok_or(want)?)),
        None => (s, None),
    };
    let (sub, name) = host.strip_prefix("*.").map_or((false, host), |n| (true, n));
    match host_of(name) {
        Some(Host::Name(name)) => Ok(Rule::Host { name, sub, port }),
        _ => Err(want.into()),
    }
}

/// `10.0.0.0/8`, or one address.
fn net(s: &str) -> Option<Net> {
    let (ip, bits) = s.split_once('/').map_or((s, None), |(i, b)| (i, Some(b)));
    let ip = v4(ip.parse().ok()?);
    let most = if ip.is_ipv4() { 32 } else { 128 };
    let bits = match bits {
        Some(b) => b.parse().ok().filter(|&b| b <= most)?,
        None => most,
    };
    Some((ip, bits))
}

/// On the public internet, as far as an address can say. For IPv6, only what
/// is given out for that (2000::/3), less what stands for something else.
fn public(ip: IpAddr) -> bool {
    match v4(ip) {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_multicast()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && o[1] & 0xc0 == 64) // carriers' NAT, and Alibaba's metadata
                || (o[0] == 198 && o[1] & 0xfe == 18) // benchmarks
                || matches!(o, [192, 0, 0 | 2, _] | [192, 88, 99, _] | [198, 51, 100, _] | [203, 0, 113, _]))
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x200) // Teredo and other special ones
                && !(s[0] == 0x2001 && s[1] == 0xdb8) // documentation
                && s[0] != 0x2002 // 6to4: an IPv4 address in disguise
                && !(s[0] == 0x3fff && s[1] < 0x1000) // documentation
        }
    }
}

/// Where a cloud answers a machine about itself, and gives whoever asks the
/// machine's own rights in that cloud. Nothing that connects where an app
/// says ever goes to one, whatever a list allows: `fetch`, sidecars, and
/// pools (`pg::Egress`) all ask here.
///
/// The addresses are from the clouds' own pages and cloud-init's sources,
/// but for Tencent's and Oracle's older one, which are only widely told.
/// (CloudStack's is the network's router, which no list can have.)
pub fn metadata(ip: IpAddr) -> bool {
    const V4: [[u8; 4]; 9] = [
        [169, 254, 169, 254], // AWS, Google, Azure, Oracle, and most others
        [169, 254, 169, 252], // Google: where a pod's asks for the first end up (GKE)
        [169, 254, 170, 2],   // AWS: a container's (ECS)
        [169, 254, 170, 23],  // AWS: a pod's (EKS)
        [169, 254, 42, 42],   // Scaleway
        [169, 254, 0, 23],    // Tencent
        [100, 100, 100, 200], // Alibaba
        [168, 63, 129, 16],   // Azure's own side of a machine: a public address
        [192, 0, 0, 192],     // Oracle's older one
    ];
    const V6: [Ipv6Addr; 5] = [
        Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254), // AWS
        Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23),  // AWS: a pod's
        Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),  // Google
        Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42),   // Scaleway
        Ipv6Addr::new(0xfd00, 0xa9fe, 0xa9fe, 0, 0, 0, 0, 1), // Akamai
    ];
    match ip {
        IpAddr::V4(a) => V4.contains(&a.octets()),
        // One that ends in an IPv4 address of these is that one: mapped, by
        // NAT64 (each network picks its own prefix), or as Oracle
        // (fd00:c1::a9fe:a9fe) and OpenStack (fe80::a9fe:a9fe) write theirs.
        IpAddr::V6(a) => V6.contains(&a) || V4.contains(&(u128::from(a) as u32).to_be_bytes()),
    }
}

/// Is it an address of this machine? Only then can a socket be bound to it.
pub fn own(ip: IpAddr) -> bool {
    std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// May an app with `rules` ask for this host and port at all?
fn listed(rules: &[Rule], u: &Url) -> bool {
    rules.iter().any(|r| match (r, &u.host) {
        (Rule::Any, _) => true,
        (Rule::Net(n, bits), Host::Ip(ip)) => within(v4(*ip), *n, *bits),
        (Rule::Host { name, sub, port }, Host::Name(h)) => {
            let host = if *sub { h.strip_suffix(name.as_str()).is_some_and(|x| x.len() > 1 && x.ends_with('.')) } else { h == name };
            host && port.map_or(u.port == 80 || u.port == 443, |p| p == u.port)
        }
        _ => false,
    })
}

/// May it connect to this address, which its host turned out to be?
fn open_to(rules: &[Rule], owner: &[Net], ip: IpAddr, port: u16) -> bool {
    let ip = v4(ip);
    let named = rules.iter().any(|r| matches!(r, Rule::Net(n, bits) if within(ip, *n, *bits)));
    if named && owner.iter().any(|&(n, bits)| within(ip, n, bits)) {
        return true;
    }
    // This machine's own public address: a firewall doesn't stand between a
    // machine and itself, so only what it serves everyone.
    public(ip) && (port == 80 || port == 443 || !own(ip))
}

// ---- URLs ----

#[derive(Clone, Debug, PartialEq)]
enum Host {
    /// Lower case, no final dot.
    Name(String),
    Ip(IpAddr),
}

/// An `http` or `https` URL, read strictly: anything two readers could take
/// two ways (a `\`, a user before an `@`, `0x7f.1`) is refused.
#[derive(Clone, Debug, PartialEq)]
struct Url {
    tls: bool,
    host: Host,
    port: u16,
    /// From the `/`, with the query.
    path: String,
}

fn port_of(s: &str) -> Option<u16> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten().filter(|&p| p > 0)
}

fn host_of(s: &str) -> Option<Host> {
    if let Some(v6) = s.strip_prefix('[') {
        return v6.strip_suffix(']')?.parse().ok().map(|a| Host::Ip(IpAddr::V6(a)));
    }
    let name = s.strip_suffix('.').unwrap_or(s).to_ascii_lowercase();
    let label = |l: &str| (1..=63).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if name.len() > 253 || !name.split('.').all(label) {
        return None;
    }
    // A last part that's a number makes it an IPv4 address, in one of many
    // spellings: only the plain one is taken.
    let last = name.rsplit('.').next().unwrap_or("");
    let number = last.bytes().all(|b| b.is_ascii_digit()) || last.strip_prefix("0x").is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    if number {
        return name.parse().ok().map(|a| Host::Ip(IpAddr::V4(a)));
    }
    Some(Host::Name(name))
}

impl Url {
    fn parse(s: &str) -> Result<Url, String> {
        if s.len() > MAX_URL {
            return Err(format!("the URL is over {MAX_URL} bytes"));
        }
        if !s.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
            return Err("the URL has a character that must be escaped (%20)".into());
        }
        let (scheme, rest) = s.split_once("://").ok_or("the URL must start with https:// or http://")?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "https" => true,
            "http" => false,
            _ => return Err("the URL must start with https:// or http://".into()),
        };
        let rest = rest.split('#').next().unwrap_or("");
        let (at, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        if at.contains('@') {
            return Err("a user or password in a URL isn't taken: send an authorization header".into());
        }
        let (host, port) = match at.rsplit_once(':').filter(|(_, p)| !p.ends_with(']')) {
            Some((h, p)) => (h, port_of(p).ok_or("the URL's port isn't one")?),
            None => (at, if tls { 443 } else { 80 }),
        };
        let host = host_of(host).ok_or("the URL's host isn't a name or an address")?;
        let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
        Ok(Url { tls, host, port, path })
    }

    /// Where a redirect from here goes.
    fn join(&self, to: &str) -> Result<Url, String> {
        let base = || format!("{}://{}", if self.tls { "https" } else { "http" }, self.authority());
        let path = self.path.split('?').next().unwrap_or("/");
        // A scheme comes before any `/`, `?`, or `#`.
        let scheme = to.find(':').is_some_and(|i| !to[..i].contains(['/', '?', '#']));
        Url::parse(&if scheme {
            to.to_string()
        } else if to.starts_with("//") {
            format!("{}:{to}", if self.tls { "https" } else { "http" })
        } else if to.starts_with('/') {
            format!("{}{to}", base())
        } else if to.starts_with('?') {
            format!("{}{path}{to}", base())
        } else if to.is_empty() || to.starts_with('#') {
            format!("{}{}", base(), self.path)
        } else {
            format!("{}{}/{to}", base(), path.rsplit_once('/').map_or("", |(d, _)| d))
        })
    }

    fn host_text(&self) -> String {
        match &self.host {
            Host::Name(n) => n.clone(),
            Host::Ip(IpAddr::V6(a)) => format!("[{a}]"),
            Host::Ip(a) => a.to_string(),
        }
    }

    /// `host`, or `host:port` when the port isn't the scheme's own.
    fn authority(&self) -> String {
        let h = self.host_text();
        if self.port == if self.tls { 443 } else { 80 } { h } else { format!("{h}:{}", self.port) }
    }

    fn text(&self) -> String {
        format!("{}://{}{}", if self.tls { "https" } else { "http" }, self.authority(), self.path)
    }

    fn same_origin(&self, o: &Url) -> bool {
        (self.tls, &self.host, self.port) == (o.tls, &o.host, o.port)
    }
}

// ---- A request, as a cell asks ----

#[derive(Debug)]
struct Ask {
    method: String,
    /// The sidecar to ask. `url` is then where that is, which the app isn't
    /// told.
    sidecar: Option<String>,
    url: Url,
    headers: Vec<(String, String)>,
    timeout: Duration,
    /// For each connection it makes: DNS, connecting, and TLS.
    connect: Duration,
    redirects: u64,
    body: Vec<u8>,
    /// Its body is written as it goes: how long it will be, if that's known.
    stream: Option<Option<u64>>,
}

/// Headers that say how the connection or the message is framed are ours.
const OURS: [&str; 10] = ["host", "content-length", "transfer-encoding", "connection", "keep-alive", "upgrade", "te", "trailer", "expect", "proxy-connection"];

/// What a redirect to another origin still gets of the app's headers. Any
/// other may be a key, whatever it's called.
const HARMLESS: [&str; 5] = ["accept", "accept-language", "accept-encoding", "content-type", "user-agent"];

fn token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

impl Ask {
    fn parse(mut msg: Vec<u8>) -> Result<Ask, String> {
        let end = msg.iter().position(|&b| b == b'\n').unwrap_or(msg.len());
        // Before it's read: this is on a loop everyone shares.
        if end > MAX_HEAD {
            return Err(format!("the request, without its body, is over {} KB (the body goes after a newline)", MAX_HEAD >> 10));
        }
        let body = if end < msg.len() { msg.split_off(end + 1) } else { vec![] };
        let v: Value = serde_json::from_slice(&msg).map_err(|_| "want JSON, {\"url\", \"method\", \"headers\"}, then a newline and the body")?;
        let method = match v.get("method") {
            None => "GET",
            Some(m) => m.as_str().filter(|m| ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].contains(m)).ok_or("the method isn't one of GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS")?,
        };
        let url = v["url"].as_str().ok_or("no \"url\"")?;
        let sidecar = match v.get("sidecar") {
            None => None,
            Some(n) => Some(n.as_str().filter(|n| sidecar_name(n)).ok_or("sidecar: want a name, like recommender")?.to_string()),
        };
        let url = match sidecar {
            None => Url::parse(url)?,
            // (Its host is put in by `find`.)
            Some(_) if url.starts_with('/') => Url::parse(&format!("http://sidecar{url}"))?,
            Some(_) => return Err("a sidecar's URL is only a path, from its /".into()),
        };
        if body.len() > MAX_BODY {
            return Err(format!("the body is over {} MB", MAX_BODY >> 20));
        }
        let mut headers = vec![];
        for h in v.get("headers").map_or(Ok(&vec![]), |h| h.as_array().ok_or("headers: want a list of [name, value]"))? {
            let (Some(k), Some(x)) = (h[0].as_str(), h[1].as_str()) else { return Err("headers: want a list of [name, value]".into()) };
            let k = k.to_ascii_lowercase();
            // The value is never said: it may be a key.
            if !token(&k) {
                return Err("a header's name has a character it can't".into());
            }
            if x.bytes().any(|b| b != b'\t' && b.is_ascii_control()) {
                return Err(format!("header {k}: its value has a line break or another control character"));
            }
            if OURS.contains(&k.as_str()) {
                return Err(format!("header {k} is combd's to set"));
            }
            headers.push((k, x.trim().to_string()));
        }
        if headers.len() > MAX_HEADERS || headers.iter().map(|(k, x)| k.len() + x.len() + 4).sum::<usize>() > MAX_HEAD / 2 {
            return Err("too many headers, or too long".into());
        }
        let number = |k: &str, or: u64| v.get(k).map_or(Ok(or), |n| n.as_u64().ok_or(format!("{k}: want a whole number")));
        let timeout = Duration::from_millis(number("timeout_ms", TIMEOUT.as_millis() as u64)?).min(MAX_TIMEOUT);
        let connect = Duration::from_millis(number("connect_timeout_ms", u64::MAX)?);
        let stream = match v.get("stream") {
            None => None,
            Some(_) if !body.is_empty() || matches!(method, "GET" | "HEAD") => return Err("stream: a body that's written has none here, and isn't a GET's or a HEAD's".into()),
            Some(Value::Bool(true)) => Some(None),
            Some(n) => Some(Some(n.as_u64().ok_or("stream: want true, or the body's length")?)),
        };
        Ok(Ask { method: method.into(), sidecar, url, headers, timeout, connect, redirects: number("redirects", REDIRECTS)?.min(MAX_REDIRECTS), body, stream })
    }

    /// What errors call the other end.
    fn at(&self) -> String {
        self.sidecar.as_ref().map_or_else(|| self.url.authority(), |n| format!("sidecar {n}"))
    }

    fn head(&self) -> String {
        let mut h = format!("{} {} HTTP/1.1\r\nhost: {}\r\n", self.method, self.url.path, self.url.authority());
        for (k, v) in &self.headers {
            h += &format!("{k}: {v}\r\n");
        }
        if !self.headers.iter().any(|(k, _)| k == "user-agent") {
            h += "user-agent: combd\r\n";
        }
        match self.stream {
            Some(None) => h += "transfer-encoding: chunked\r\n",
            Some(Some(n)) => h += &format!("content-length: {n}\r\n"),
            None if !self.body.is_empty() || matches!(self.method.as_str(), "POST" | "PUT" | "PATCH") => h += &format!("content-length: {}\r\n", self.body.len()),
            None => {}
        }
        h + "\r\n"
    }

    /// Where this answer sends it, if it's a redirect to follow.
    fn leads<'a>(&self, a: &'a Answer) -> Option<&'a str> {
        let follow = self.redirects > 0 && matches!(a.status, 301 | 302 | 303 | 307 | 308);
        a.headers.iter().find(|(k, _)| follow && k == "location").map(|(_, to)| to.as_str())
    }

    /// Become the request a redirect asks for. False: this answer isn't one
    /// to follow, so it's the one to give.
    fn next(&mut self, a: &Answer) -> Result<bool, Failed> {
        let Some(to) = self.leads(a) else { return Ok(false) };
        let to = self.url.join(to).map_err(|e| Failed::new("failed", format!("{} redirects somewhere combd won't go: {e}", self.at())))?;
        // Asked for by name, so that's all it gets. (Where to isn't said:
        // it may be the owner's network.)
        if self.sidecar.is_some() && !self.url.same_origin(&to) {
            return Err(Failed::new("denied", format!("{} redirects to somewhere else", self.at())));
        }
        if self.url.tls && !to.tls {
            return Err(Failed::new("denied", format!("{} redirects from https to http", self.at())));
        }
        // What was written is gone. (A 303 wants none of it. The rest do, or
        // may: the web's own `fetch` says no to all of them.)
        if self.stream.is_some() && a.status != 303 {
            return Err(Failed::new("failed", format!("{} redirects ({}), and a body that was streamed can't be sent again", self.at(), a.status)));
        }
        if a.status == 303 && self.method != "HEAD" || matches!(a.status, 301 | 302) && self.method == "POST" {
            self.method = "GET".into();
            (self.body, self.stream) = (vec![], None);
            self.headers.retain(|(k, _)| !k.starts_with("content-"));
        }
        if !self.url.same_origin(&to) {
            self.headers.retain(|(k, _)| HARMLESS.contains(&k.as_str()));
        }
        self.url = to;
        Ok(true)
    }
}

#[derive(Debug, Default)]
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Debug)]
struct Failed {
    kind: &'static str,
    why: String,
    sent: bool,
}

impl Failed {
    fn new(kind: &'static str, why: impl Into<String>) -> Failed {
        Failed { kind, why: why.into(), sent: false }
    }

    fn pack(self) -> Vec<u8> {
        json!({ "error": self.why, "kind": self.kind, "sent": self.sent }).to_string().into_bytes()
    }
}

// ---- Caps ----

#[derive(Clone, Debug)]
pub struct Limits {
    /// Requests on their way at once: one app's, and the node's.
    pub per_app: usize,
    pub per_node: usize,
    /// Requests a second an app may start (it may save up two seconds'). 0: any.
    pub rate: u32,
    /// Bytes of bodies held at once, all apps together. One may have half.
    pub bytes: usize,
    /// HTTPS only by post-quantum key exchange (`COMBD_TLS_PQ=fetch`).
    pub pq: bool,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { per_app: 64, per_node: 256, rate: 100, bytes: 64 << 20, pq: false }
    }
}

struct Use {
    running: usize,
    bytes: usize,
    /// Requests it may start now, as of `at`.
    saved: f64,
    at: Instant,
}

#[derive(Default)]
struct Used {
    running: usize,
    bytes: usize,
    apps: HashMap<String, Use>,
}

/// A service the node's owner lets apps use.
struct Sidecar {
    url: Url,
    /// `org/app`, `org/*`, or `*`.
    apps: Vec<String>,
}

/// `http://127.0.0.1:9000 acme/shop acme/blog`
fn sidecar(s: &str) -> Result<Sidecar, String> {
    let mut words = s.split_whitespace();
    let url = Url::parse(words.next().unwrap_or(""))?;
    if url.path != "/" {
        return Err("its address can't have a path".into());
    }
    let apps: Vec<String> = words.map(String::from).collect();
    let part = |p: &str| !p.is_empty() && !p.contains(['*', '/', ',']);
    if apps.is_empty() || !apps.iter().all(|a| a == "*" || a.split_once('/').is_some_and(|(o, a)| part(o) && (a == "*" || part(a)))) {
        return Err("after its address, want the apps that may use it (org/app, org/*, or * for all), with spaces between".into());
    }
    Ok(Sidecar { url, apps })
}

pub struct Fetcher {
    /// What the node's owner allows beyond the public internet.
    owner: Vec<Net>,
    sidecars: HashMap<String, Sidecar>,
    limits: Limits,
    used: Mutex<Used>,
    tls: Arc<rustls::ClientConfig>,
    kept: Mutex<Vec<Kept>>,
}

/// How long a connection waits for its next request: less than most servers
/// do, so it's seldom they who close it, just as a request goes out.
const KEPT_IDLE: Duration = Duration::from_secs(4);
/// And how old it may get: what DNS says now is asked this often.
const KEPT_FOR: Duration = Duration::from_secs(60);
const KEPT_PER_APP: usize = 8;
const KEPT_PER_NODE: usize = 128;

/// A connection between requests. Only the same app takes it up, by the very
/// same list: so another process's never does, nor the next deploy's. What a
/// list says of a place (whether it may be reached, the CA that vouches for
/// it) can't have changed since it was made, then.
struct Kept {
    app: String,
    list: Weak<List>,
    /// A sidecar by its name, which isn't the address it's at.
    to: (bool, Host, u16, Option<String>),
    c: Conn,
    until: Instant,
}

impl Kept {
    fn to(ask: &Ask) -> (bool, Host, u16, Option<String>) {
        (ask.url.tls, ask.url.host.clone(), ask.url.port, ask.sidecar.clone())
    }
}

/// A request's place among those running, and the bytes it holds. Given back
/// when the last of what works for it ends (a DNS lookup can't be stopped).
struct Slot {
    f: Arc<Fetcher>,
    app: String,
    bytes: Mutex<usize>,
}

impl Slot {
    /// `n` more bytes to hold.
    fn hold(&self, n: usize) -> Result<(), Failed> {
        let mut u = self.f.used.lock().unwrap();
        let most = self.f.limits.bytes;
        let (all, mine) = (u.bytes + n, u.apps.get(&self.app).map_or(0, |a| a.bytes) + n);
        if all > most || mine > most / 2 {
            return Err(Failed::new("busy", "too many bytes on their way at once: try again"));
        }
        u.bytes = all;
        if let Some(a) = u.apps.get_mut(&self.app) {
            a.bytes = mine;
        }
        *self.bytes.lock().unwrap() += n;
        Ok(())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let n = *self.bytes.lock().unwrap();
        let mut u = self.f.used.lock().unwrap();
        u.running -= 1;
        u.bytes -= n;
        if let Some(a) = u.apps.get_mut(&self.app) {
            a.running -= 1;
            a.bytes -= n;
        }
    }
}

impl Fetcher {
    pub fn from_env() -> Fetcher {
        let n = |k: &str, or: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
        let d = Limits::default();
        let limits = Limits { per_app: n("COMBD_FETCH_PER_APP", d.per_app), per_node: n("COMBD_FETCH_MAX", d.per_node), rate: n("COMBD_FETCH_RATE", d.rate as usize) as u32, bytes: n("COMBD_FETCH_MB", d.bytes >> 20) << 20, pq: crate::tls::pq().fetch };
        let v = |k: &str| std::env::var(k).unwrap_or_default();
        Fetcher::new(&v("COMBD_FETCH_ALLOW"), limits).sidecars(&v("COMBD_SIDECARS"))
    }

    /// `list`: `<name>=<address> <app>...`, with `;` between. A bad one is
    /// left out, with a warning that doesn't repeat it (someone may have put
    /// a password there).
    pub fn sidecars(mut self, list: &str) -> Fetcher {
        for (i, s) in list.split(';').enumerate().filter(|(_, s)| !s.trim().is_empty()) {
            let got = match s.split_once('=').map(|(n, rest)| (n.trim(), rest)) {
                Some((n, _)) if self.sidecars.contains_key(n) => Err("its name is taken".into()),
                Some((n, rest)) if sidecar_name(n) => sidecar(rest).map(|s| (n.to_string(), s)),
                _ => Err("want name=address, the name in lower case".into()),
            };
            match got {
                Ok((n, s)) => {
                    self.sidecars.insert(n, s);
                }
                Err(e) => eprintln!("combd     COMBD_SIDECARS: number {} is left out: {e}", i + 1),
            }
        }
        self
    }

    /// Where the sidecar it asks for is, if it's there for `app`.
    fn find(&self, app: &str, ask: &mut Ask) -> Result<(), Failed> {
        let Some(n) = &ask.sidecar else { return Ok(()) };
        let may = |s: &&Sidecar| s.apps.iter().any(|a| a.strip_suffix('*').map_or(a == app, |org| app.starts_with(org)));
        // One answer for "none" and "not yours": other apps' aren't its business.
        let s = self.sidecars.get(n).filter(may).ok_or_else(|| Failed::new("denied", format!("this node has no sidecar {n} for {app}: its owner says which there are, in COMBD_SIDECARS")))?;
        ask.url = Url { path: std::mem::take(&mut ask.url.path), ..s.url.clone() };
        Ok(())
    }

    /// `allow`: networks, with commas between. A bad one is left out (so it
    /// allows less, never more), with a warning.
    pub fn new(allow: &str, limits: Limits) -> Fetcher {
        let owner = allow
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .filter_map(|n| {
                let got = net(n);
                if got.is_none() {
                    eprintln!("combd     COMBD_FETCH_ALLOW: {n} isn't a network (like 10.0.0.0/8), left out");
                }
                got
            })
            .collect();
        let tls = if limits.pq { Arc::new(crate::tls::client(true).with_root_certificates(crate::s3::roots()).with_no_client_auth()) } else { crate::s3::tls_config() };
        Fetcher { owner, sidecars: HashMap::new(), limits, used: Mutex::default(), tls, kept: Mutex::default() }
    }

    fn slot(self: &Arc<Self>, app: &str) -> Result<Slot, Failed> {
        let l = &self.limits;
        let mut u = self.used.lock().unwrap();
        if u.running >= l.per_node {
            return Err(Failed::new("busy", "the node has too many requests on their way: try again"));
        }
        let (now, most) = (Instant::now(), l.rate as f64 * 2.0);
        let a = u.apps.entry(app.to_string()).or_insert(Use { running: 0, bytes: 0, saved: most, at: now });
        a.saved = (a.saved + (now - a.at).as_secs_f64() * l.rate as f64).min(most);
        a.at = now;
        if a.running >= l.per_app {
            return Err(Failed::new("busy", format!("the app has {} requests on their way, the most it may: try again", l.per_app)));
        }
        if l.rate > 0 {
            if a.saved < 1.0 {
                return Err(Failed::new("busy", format!("the app starts over {} requests a second: try again", l.rate)));
            }
            a.saved -= 1.0;
        }
        a.running += 1;
        u.running += 1;
        Ok(Slot { f: self.clone(), app: app.to_string(), bytes: Mutex::new(0) })
    }

    /// A connection kept for just this, if there is one: silent, as one is
    /// whose last answer is over. (One the server closed isn't.)
    fn take(&self, w: &Wire, app: &str, list: &Arc<List>, ask: &Ask) -> Option<Conn> {
        self.sweep();
        let to = Kept::to(ask);
        loop {
            let mut c = {
                let mut all = self.kept.lock().unwrap();
                let at = all.iter().rposition(|k| k.app == app && k.to == to && std::ptr::eq(k.list.as_ptr(), Arc::as_ptr(list)))?;
                all.remove(at).c
            };
            let silent = matches!(c.read(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock);
            if silent && w.poll.registry().register(&mut c.s, SOCKET, BOTH).is_ok() {
                c.went = false;
                return Some(c);
            }
        }
    }

    /// Keep `c` for the next that goes where `ask` did, for `idle` at most.
    fn keep(&self, w: &Wire, app: &str, list: &Arc<List>, ask: &Ask, mut c: Conn, idle: Duration) {
        let until = (Instant::now() + idle.min(KEPT_IDLE)).min(c.made + KEPT_FOR);
        if w.poll.registry().deregister(&mut c.s).is_err() {
            return;
        }
        let mut all = self.kept.lock().unwrap();
        // Past the most, the oldest goes: the app's, or the node's.
        if all.iter().filter(|k| k.app == app).count() >= KEPT_PER_APP {
            let at = all.iter().position(|k| k.app == app).unwrap();
            all.remove(at);
        }
        if all.len() >= KEPT_PER_NODE {
            all.remove(0);
        }
        all.push(Kept { app: app.into(), list: Arc::downgrade(list), to: Kept::to(ask), c, until });
    }

    /// Close those whose time is up, or whose list a deploy replaced.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.kept.lock().unwrap().retain(|k| k.until > now && k.list.strong_count() > 0);
    }

    /// Make the request `msg` for `app`, which may reach what `list` says, in
    /// `most` at the longest. `done` gets the answer, on another thread or
    /// (refused at once: `None`) this one. A request that's stopped gives none.
    // ponytail: a thread for each, 512 KB of stack; one loop for all when a
    // node needs more than `per_node` at once.
    #[must_use = "dropped, the request stops"]
    pub fn start(self: &Arc<Self>, app: &str, list: Arc<List>, msg: Vec<u8>, most: Duration, done: Box<dyn FnOnce(Vec<u8>) + Send>) -> Option<Held> {
        let (ask, slot, wire) = match self.ready(app, &list, msg, most, false) {
            Ok(r) => r,
            Err(e) => {
                done(e.pack());
                return None;
            }
        };
        // `done` is for one thread or the other: a lock's only for the types.
        let done = Mutex::new(Some(done));
        Some(work(wire, slot, list, ask, None, move |got| {
            if let Some(done) = done.lock().unwrap().take() {
                done(got.unwrap_or_else(Failed::pack));
            }
        }))
    }

    /// The same, as a stream: `say` hears the answer's head, its bytes as
    /// they come (no more than `Held::more` makes room for), and its end;
    /// and of the request's body, when there's room for more. A request that
    /// fails says so as its head, or, with that said, by its end.
    #[must_use = "dropped, the request stops"]
    pub fn stream(self: &Arc<Self>, app: &str, list: Arc<List>, msg: Vec<u8>, most: Duration, say: impl Fn(Said) + Send + Sync + 'static) -> Option<Held> {
        match self.ready(app, &list, msg, most, true) {
            Ok((ask, slot, wire)) => {
                let live = Arc::new(Live { say: Box::new(say), began: AtomicBool::new(false) });
                let theirs = live.clone();
                Some(work(wire, slot, list, ask, Some(live), move |got| theirs.end(got.err())))
            }
            Err(e) => {
                say(Said::Head(e.pack()));
                say(Said::End(End::Cut));
                None
            }
        }
    }

    /// What `msg` asks for, if `app` may have it, with its place.
    fn ready(self: &Arc<Self>, app: &str, list: &List, msg: Vec<u8>, most: Duration, live: bool) -> Result<(Ask, Slot, Wire), Failed> {
        let mut ask = Ask::parse(msg).map_err(|e| Failed::new("bad", e))?;
        if ask.stream.is_some() && !live {
            return Err(Failed::new("bad", "stream: this one is sent whole"));
        }
        allowed(list, &ask)?;
        self.find(app, &mut ask)?;
        let slot = self.slot(app)?;
        slot.hold(ask.body.len() + if live { 2 * WINDOW } else { 0 })?;
        let limit = ask.timeout.min(most);
        let wire = Wire::new(limit).map_err(|_| Failed::new("busy", "the node has no room for it: try again"))?;
        Ok((ask, slot, wire))
    }
}

/// A request on its thread, and what holds it. `done` hears how it went,
/// unless it was stopped.
fn work(mut wire: Wire, slot: Slot, list: Arc<List>, ask: Ask, live: Option<Arc<Live>>, done: impl Fn(Result<Vec<u8>, Failed>) + Send + Sync + 'static) -> Held {
    let held = Held(wire.door.clone());
    // Shared, for when there's no thread to be had.
    let done = Arc::new(done);
    let theirs = done.clone();
    let run = move || {
        let slot = Arc::new(slot);
        let got = run(&mut wire, &slot, &list, ask, live.as_deref());
        // Its place is free by the time the answer's there.
        drop(slot);
        if !wire.door.gone.load(Relaxed) {
            theirs(got);
        }
    };
    if std::thread::Builder::new().name("fetch".into()).stack_size(512 << 10).spawn(run).is_err() {
        done(Err(Failed::new("busy", "the node has no thread for it: try again")));
    }
    held
}

/// What a stream's request says as it goes.
#[derive(Debug, PartialEq)]
pub enum Said {
    /// The answer's status and headers, as a whole answer has them; or why
    /// there's none, and its end follows.
    Head(Vec<u8>),
    Bytes(Vec<u8>),
    /// Once, last of all.
    End(End),
    /// This much more of the request's body may come.
    Room(usize),
}

/// Who hears it.
struct Live {
    say: Box<dyn Fn(Said) + Send + Sync>,
    /// The head has been said.
    began: AtomicBool,
}

impl Live {
    fn end(&self, failed: Option<Failed>) {
        let end = if failed.is_some() { End::Cut } else { End::Whole };
        if let Some(f) = failed.filter(|_| !self.began.load(Relaxed)) {
            (self.say)(Said::Head(f.pack()));
        }
        (self.say)(Said::End(end));
    }
}

fn covers(rules: &[Rule], ask: &Ask) -> bool {
    ask.sidecar.as_ref().map_or_else(|| listed(rules, &ask.url), |n| rules.contains(&Rule::Sidecar(n.clone())))
}

fn allowed(list: &List, ask: &Ask) -> Result<(), Failed> {
    if covers(&list.rules, ask) {
        return Ok(());
    }
    Err(Failed::new("denied", format!("{} isn't in the process's `fetch` list", ask.at())))
}

// ---- Making it ----

/// What reaches a request's thread from outside.
struct Door {
    gone: AtomicBool,
    waker: mio::Waker,
    /// A stream's: what has come of the request's body, and how much of the
    /// answer's may go.
    body: Mutex<Rx>,
    room: Mutex<Tx>,
}

/// A request at work. Dropped, it stops: its connection closes, and its place
/// is free. (One that's done doesn't mind.)
pub struct Held(Arc<Door>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.gone.store(true, Relaxed);
        let _ = self.0.waker.wake();
    }
}

impl Held {
    /// More of the request's body.
    pub fn came(&self, b: &[u8]) -> Result<(), Broken> {
        self.tell(self.0.body.lock().unwrap().came(b))
    }

    /// The request's body is over.
    pub fn ended(&self, end: End) -> Result<(), Broken> {
        self.tell(self.0.body.lock().unwrap().ended(end))
    }

    /// `n` bytes of the answer were read.
    pub fn more(&self, n: usize) -> Result<(), Broken> {
        self.tell(self.0.room.lock().unwrap().more(n))
    }

    fn tell(&self, r: Result<(), Broken>) -> Result<(), Broken> {
        let _ = self.0.waker.wake();
        r
    }
}

const SOCKET: mio::Token = mio::Token(0);
const DOOR: mio::Token = mio::Token(1);
const BOTH: mio::Interest = mio::Interest::READABLE.add(mio::Interest::WRITABLE);

/// What a request's thread sleeps on: its socket, which never blocks, and
/// `Door`. Nothing here waits past `until`, or for a request that's gone.
struct Wire {
    poll: mio::Poll,
    events: mio::Events,
    door: Arc<Door>,
    /// How long it has: in all, or a stream for each wait on the server.
    limit: Duration,
    until: Instant,
}

impl Wire {
    fn new(limit: Duration) -> std::io::Result<Wire> {
        let poll = mio::Poll::new()?;
        let waker = mio::Waker::new(poll.registry(), DOOR)?;
        let door = Arc::new(Door { gone: AtomicBool::new(false), waker, body: Mutex::default(), room: Mutex::default() });
        Ok(Wire { poll, events: mio::Events::with_capacity(4), door, limit, until: Instant::now() + limit })
    }

    /// How long it still has.
    fn left(&self) -> std::io::Result<Duration> {
        if self.door.gone.load(Relaxed) {
            return Err(std::io::Error::other("stopped"));
        }
        let d = self.until.saturating_duration_since(Instant::now());
        if d.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(d) }
    }

    /// Until something may have changed, for `most` at the longest. (What the
    /// socket has to say is said once: try both ways before the next wait.)
    fn wait(&mut self, most: Duration) -> std::io::Result<()> {
        // (An hour: more milliseconds than an i32 has are none to epoll.)
        let left = self.left()?.min(most).min(Duration::from_secs(3600));
        match self.poll.poll(&mut self.events, Some(left)) {
            Err(e) if e.kind() != ErrorKind::Interrupted => Err(e),
            _ => self.left().map(|_| ()),
        }
    }

    /// Connect to `a`, for `most` at the longest.
    fn connect(&mut self, a: SocketAddr, most: Duration) -> std::io::Result<TcpStream> {
        let started = Instant::now();
        let mut s = TcpStream::connect(a)?;
        self.poll.registry().register(&mut s, SOCKET, BOTH)?;
        loop {
            if let Some(e) = s.take_error()? {
                return Err(e);
            }
            if s.peer_addr().is_ok() {
                return Ok(s);
            }
            let left = most.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            self.wait(left)?;
        }
    }
}

fn run(w: &mut Wire, slot: &Arc<Slot>, list: &Arc<List>, mut ask: Ask, live: Option<&Live>) -> Result<Vec<u8>, Failed> {
    let mut sent = false;
    for _ in 0..=ask.redirects {
        if live.is_some() {
            w.until = Instant::now() + w.limit;
        }
        let a = once(w, slot, list, &ask, live).map_err(|e| Failed { sent: sent || e.sent, ..e })?;
        sent = true;
        if !ask.next(&a).map_err(|e| Failed { sent, ..e })? {
            return Ok(pack(&ask, a));
        }
        allowed(list, &ask).map_err(|e| Failed { sent, why: format!("a redirect: {}", e.why), ..e })?;
    }
    Err(Failed { sent, ..Failed::new("failed", "too many redirects") })
}

fn pack(ask: &Ask, mut a: Answer) -> Vec<u8> {
    let mut url = ask.url.text();
    if let Some(n) = &ask.sidecar {
        url = format!("sidecar:{n}{}", ask.url.path);
        // Many servers write their whole address here. The app gets a path,
        // which it can ask the sidecar for.
        for (_, to) in a.headers.iter_mut().filter(|(k, _)| k == "location") {
            if let Some(u) = ask.url.join(to).ok().filter(|u| u.same_origin(&ask.url)) {
                *to = u.path;
            }
        }
    }
    let mut out = json!({ "status": a.status, "headers": a.headers, "url": url }).to_string().into_bytes();
    out.push(b'\n');
    out.extend_from_slice(&a.body);
    out
}

/// Where the URL's host is, each address checked. DNS has no time limit of
/// its own, so it's asked on a thread that can be left behind; that one keeps
/// its slot, so they can't pile up. A sidecar's address is the owner's word:
/// it's not checked, but for a cloud's metadata service.
fn addresses(w: &mut Wire, slot: &Arc<Slot>, rules: &[Rule], ask: &Ask) -> Result<Vec<SocketAddr>, Failed> {
    let (u, at) = (&ask.url, ask.at());
    let all: Vec<IpAddr> = match &u.host {
        Host::Ip(ip) => vec![*ip],
        Host::Name(n) => {
            let (tx, rx) = std::sync::mpsc::channel();
            let (name, slot, door) = (n.clone(), slot.clone(), w.door.clone());
            let look = move || {
                let got = (name.as_str(), 0).to_socket_addrs().map(|a| a.map(|a| a.ip()).collect::<Vec<_>>());
                let _ = tx.send(got);
                drop(slot);
                let _ = door.waker.wake();
            };
            if std::thread::Builder::new().name("fetch-dns".into()).stack_size(512 << 10).spawn(look).is_err() {
                return Err(Failed::new("busy", "the node has no thread for it: try again"));
            }
            loop {
                match rx.try_recv() {
                    Ok(Ok(a)) => break a,
                    Ok(Err(_)) => return Err(Failed::new("failed", format!("{at}: no such host, or DNS didn't answer"))),
                    Err(_) => w.wait(Duration::MAX).map_err(|_| Failed::new("timeout", format!("{at}: DNS took too long")))?,
                }
            }
        }
    };
    let mut ok: Vec<SocketAddr> = all.iter().filter(|&&ip| !metadata(ip) && (ask.sidecar.is_some() || open_to(rules, &slot.f.owner, ip, u.port))).map(|&ip| (v4(ip), u.port).into()).collect();
    ok.dedup();
    ok.truncate(MAX_TRIED);
    if ok.is_empty() {
        // Which address isn't said: a name's private address is news.
        return Err(Failed::new("denied", format!("{at} isn't on the public internet: its network must be in the `fetch` list, and in the node's COMBD_FETCH_ALLOW. (A cloud's metadata service is never open.)")));
    }
    Ok(ok)
}

/// A connection to a server. It never blocks: what can't be done now is
/// `WouldBlock`.
struct Conn {
    s: TcpStream,
    tls: Option<Box<rustls::ClientConnection>>,
    /// Some of a request went out on it: of this one, if it's been kept.
    went: bool,
    made: Instant,
}

impl Conn {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let Some(t) = &mut self.tls else { return self.s.read(b) };
        loop {
            // (An end without TLS's goodbye is an error here, not a 0.)
            match t.reader().read(b) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                r => return r,
            }
            t.read_tls(&mut self.s)?;
            t.process_new_packets().map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
        }
    }

    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.flush()?;
        let Some(t) = &mut self.tls else {
            let n = self.s.write(b)?;
            self.went |= n > 0;
            return Ok(n);
        };
        let n = t.writer().write(b)?;
        match self.flush() {
            Err(e) if e.kind() != ErrorKind::WouldBlock => Err(e),
            _ => Ok(n),
        }
    }

    /// Everything TLS has for the socket.
    fn flush(&mut self) -> std::io::Result<()> {
        while let Some(t) = self.tls.as_mut().filter(|t| t.wants_write()) {
            self.went |= t.write_tls(&mut self.s)? > 0;
        }
        Ok(())
    }
}

/// A new connection to where `ask` goes, its address checked, and its
/// handshake done: none of the request has gone out.
fn open(w: &mut Wire, slot: &Arc<Slot>, list: &List, ask: &Ask) -> Result<Conn, Failed> {
    let at = ask.at();
    let fail = |what: &str, e: &std::io::Error| match e.kind() {
        ErrorKind::TimedOut => Failed::new("timeout", format!("{at}: {what} took too long")),
        // (TLS's own words have the names a certificate is for.)
        _ if what == "TLS" && ask.sidecar.is_some() => Failed::new("failed", format!("{at}: TLS failed: is its certificate one the node (or the `ca` in the `fetch` list) trusts?")),
        _ => Failed::new("failed", format!("{at}: {what}: {e}")),
    };
    // One for each connection, so nothing is resumed from another's.
    let tls = match list.ca(ask) {
        None => slot.f.tls.clone(),
        Some(_) if !ask.url.tls => return Err(Failed::new("denied", format!("{at} has a `ca` in the `fetch` list, so only https goes there"))),
        Some(pem) => crate::tls::trusting(pem, slot.f.limits.pq).map_err(|e| Failed::new("failed", format!("{at}: its `ca`: {e}")))?,
    };
    let mut last = None;
    let mut s = None;
    for a in addresses(w, slot, &list.rules, ask)? {
        // One address that says nothing leaves time for the next.
        match w.connect(a, Duration::from_secs(5)) {
            Ok(c) => {
                s = Some(c);
                break;
            }
            Err(e) => last = Some(e),
        }
        if w.left().is_err() {
            break;
        }
    }
    let Some(mut s) = s else { return Err(fail("connecting", &last.unwrap_or(ErrorKind::TimedOut.into()))) };
    let _ = s.set_nodelay(true);
    if !ask.url.tls {
        return Ok(Conn { s, tls: None, went: false, made: Instant::now() });
    }
    let name = match &ask.url.host {
        Host::Name(n) => rustls::pki_types::ServerName::try_from(n.clone()).map_err(|_| Failed::new("bad", format!("{at}: no certificate could be for it")))?,
        Host::Ip(ip) => rustls::pki_types::ServerName::from(*ip),
    };
    let mut t = rustls::ClientConnection::new(tls, name).map_err(|e| Failed::new("failed", format!("{at}: TLS: {e}")))?;
    let mut shake = || -> std::io::Result<()> {
        let wait = |r: std::io::Result<usize>| match r {
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
            r => r.map(Some),
        };
        loop {
            while t.wants_write() && wait(t.write_tls(&mut s))?.is_some() {}
            if !t.is_handshaking() {
                return Ok(());
            }
            match wait(t.read_tls(&mut s))? {
                None => w.wait(Duration::MAX)?,
                Some(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Some(_) => {
                    if let Err(e) = t.process_new_packets() {
                        // Tell the server why, if it will hear it.
                        let _ = t.write_tls(&mut s);
                        return Err(std::io::Error::new(ErrorKind::InvalidData, e));
                    }
                }
            }
        }
    };
    shake().map_err(|e| fail("TLS", &e))?;
    Ok(Conn { s, tls: Some(Box::new(t)), went: false, made: Instant::now() })
}

/// One request and its answer, on a connection that was kept or a new one. A
/// redirect to follow is only its head.
fn once(w: &mut Wire, slot: &Arc<Slot>, list: &Arc<List>, ask: &Ask, live: Option<&Live>) -> Result<Answer, Failed> {
    let mut old = slot.f.take(w, &slot.app, list, ask);
    loop {
        let kept = old.is_some();
        let mut c = match old.take() {
            Some(c) => c,
            None => {
                let until = w.until;
                w.until = until.min(Instant::now().checked_add(ask.connect).unwrap_or(until));
                let c = open(w, slot, list, ask);
                w.until = until;
                c?
            }
        };
        match exchange(w, slot, ask, live, &mut c) {
            Ok((a, idle)) => {
                if let Some(idle) = idle {
                    slot.f.keep(w, &slot.app, list, ask, c, idle);
                }
                return Ok(a);
            }
            // The server had closed it. Once a byte has gone out it may have
            // been read, and nothing is ever sent twice.
            Err(_) if kept && !c.went && w.left().is_ok() => {}
            Err(e) => return Err(Failed { sent: c.went, ..e }),
        }
    }
}

/// The most of a streamed body in one piece, either way.
const PIECE: usize = 64 << 10;

/// Also: how long the connection may be kept, if it may. Only one where both
/// ends know that this is over: anything else, and the next request on it
/// could get what's left of this answer.
fn exchange(w: &mut Wire, slot: &Slot, ask: &Ask, live: Option<&Live>, c: &mut Conn) -> Result<(Answer, Option<Duration>), Failed> {
    let at = ask.at();
    let fail = |what: &str, e: &std::io::Error| match e.kind() {
        ErrorKind::TimedOut => Failed::new("timeout", format!("{at}: {what} took too long")),
        _ => Failed::new("failed", format!("{at}: {what}: {e}")),
    };
    let said = |b: Bad| Failed::new("failed", format!("{at}: {}", b.0));
    // Going out: `head`, then `body`, and how much of both has. `more`: the
    // rest is still being written, and how much of it is due, if it said.
    let (mut head, mut body, mut gone) = (ask.head().into_bytes(), &ask.body[..], 0);
    let mut more = ask.stream;
    // Why the rest of the request can't go. A server may answer before it has
    // read it all (413), and hang up: hear it out before that's the failure.
    let mut stuck = None;
    let mut r = Reader::new(ask.method == "HEAD");
    let (mut answer, mut part) = (None, [0u8; 16 << 10]);
    let (mut closed, mut ours) = (false, false);
    // How it closed, if not cleanly.
    let mut lost = None;
    // The answer began before the request was all out: such a server may
    // take the rest of it or not, so nobody knows where the next begins.
    let mut early = false;
    let mut asked = false;
    loop {
        let mut moved = false;
        if stuck.is_some() {
            (head, body, gone, more) = (vec![], &[], 0, None);
        }
        // What's written for a body that isn't wanted goes nowhere: else who
        // writes it waits, and never reads the answer.
        while let (Some(live), None) = (live, more) {
            let Got::Bytes(_, told) = w.door.body.lock().unwrap().read(PIECE) else { break };
            (live.say)(Said::Room(told));
        }
        // (`went`: what's taken from here couldn't be sent again.)
        if let (Some(due), true) = (&mut more, c.went && gone == head.len() + body.len()) {
            let got = w.door.body.lock().unwrap().read(PIECE);
            let piece = match got {
                Got::Wait => None,
                Got::Bytes(b, told) => {
                    if let (Some(live), true) = (live, told > 0) {
                        (live.say)(Said::Room(told));
                    }
                    match due {
                        None => Some([format!("{:x}\r\n", b.len()).as_bytes(), &b, b"\r\n"].concat()),
                        // Past its length, it would be the next request.
                        Some(n) => {
                            *n = n.checked_sub(b.len() as u64).ok_or_else(|| Failed::new("bad", "more of a body than the length it was said to have"))?;
                            Some(b)
                        }
                    }
                }
                // Never the last chunk after a body that was cut off: the
                // connection breaks off instead.
                Got::End(End::Cut) => return Err(Failed::new("failed", "the request's body was cut off, so it wasn't sent whole")),
                Got::End(End::Whole) if due.is_some_and(|n| n > 0) => return Err(Failed::new("bad", "less of a body than the length it was said to have")),
                Got::End(End::Whole) => more.take().map(|due| if due.is_none() { b"0\r\n\r\n".to_vec() } else { vec![] }),
            };
            if let Some(b) = piece {
                (head, body, gone, moved) = (b, &[], 0, true);
            }
        }
        while gone < head.len() + body.len() && stuck.is_none() {
            match c.write(head.get(gone..).filter(|h| !h.is_empty()).unwrap_or_else(|| &body[gone - head.len()..])) {
                Ok(n) => (gone, moved) = (gone + n, true),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => stuck = Some(e),
            }
        }
        let went = c.went;
        let flushed = c.flush();
        moved |= c.went != went;
        if let Err(e) = flushed {
            if e.kind() != ErrorKind::WouldBlock {
                stuck.get_or_insert(e);
            }
        }
        if let (Some(e), false) = (&stuck, c.went) {
            return Err(fail("sending", e));
        }
        // (A slow reader of a stream holds up the reading here, and TCP the
        // server. And nothing answers what hasn't been asked.)
        if c.went && !closed && (live.is_none() || r.buf.len() < part.len() || answer.is_none()) {
            match c.read(&mut part) {
                Ok(0) => (closed, moved) = (true, true),
                Ok(n) => {
                    r.buf.extend_from_slice(&part[..n]);
                    moved = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => moved = true,
                // (What came before it, and there was no room for yet, may be
                // all of the answer.)
                Err(e) if answer.is_some() && !r.buf.is_empty() => (closed, lost, moved) = (true, Some(e), true),
                Err(e) => return Err(stuck.map_or_else(|| fail("its answer", &e), |e| fail("sending", &e))),
            }
        }
        if answer.is_none() {
            answer = r.head().map_err(said)?;
            if let Some(a) = &answer {
                early = more.is_some() || stuck.is_some() || gone < head.len() + body.len();
                if ask.leads(a).is_some() {
                    // Its body isn't wanted, so not waited for.
                    r.body(&mut vec![], 0).map_err(said)?;
                    let idle = r.idle().filter(|_| !early && !closed);
                    return Ok((answer.unwrap(), idle));
                }
                if let Some(live) = live {
                    live.began.store(true, Relaxed);
                    (live.say)(Said::Head(pack(ask, Answer { status: a.status, headers: a.headers.clone(), body: vec![] })));
                }
            }
        }
        let mut full = false;
        match (&mut answer, live) {
            (Some(_), Some(live)) => {
                let mut b = vec![];
                let mut room = w.door.room.lock().unwrap();
                r.body(&mut b, room.room().min(PIECE)).map_err(said)?;
                room.take(b.len());
                full = room.room() == 0;
                drop(room);
                if !b.is_empty() {
                    moved = true;
                    (live.say)(Said::Bytes(b));
                }
            }
            (Some(a), None) => {
                let too_big = || Failed::new("failed", format!("{at}: its answer is over {} MB", MAX_BODY >> 20));
                if r.length().is_some_and(|n| n > MAX_BODY as u64) {
                    return Err(too_big());
                }
                let was = a.body.len();
                // One byte of room past the most: enough to see it's too big.
                r.body(&mut a.body, MAX_BODY + 1 - was).map_err(said)?;
                slot.hold(a.body.len() - was)?;
                if a.body.len() > MAX_BODY {
                    return Err(too_big());
                }
            }
            (None, _) => {}
        }
        // (With no room left, some may wait in `buf` still.)
        if closed && (answer.is_none() || r.buf.is_empty()) {
            if let (Some(e), false) = (&lost, r.done()) {
                return Err(stuck.as_ref().map_or_else(|| fail("its answer", e), |e| fail("sending", e)));
            }
            r.eof().map_err(|b| stuck.as_ref().map_or_else(|| said(b), |e| fail("sending", e)))?;
        }
        if r.done() {
            let idle = r.idle().filter(|_| !early && !closed && stuck.is_none());
            return Ok((answer.unwrap(), idle));
        }
        if live.is_some() {
            // Waiting for the cell, for more of the body or for room, isn't
            // the server's time.
            // (Unless it takes no more of the request either.)
            let was = std::mem::replace(&mut ours, (full || more.is_some()) && stuck.is_none() && gone == head.len() + body.len());
            if ours {
                w.until = Instant::now() + Duration::from_secs(1 << 30);
            } else if was || moved && (answer.is_some() || !std::mem::replace(&mut asked, more.is_none() && gone == head.len() + body.len())) {
                // (Once all is sent, an answer's head has this long in all:
                // else a server could send one header a minute, or `100`s,
                // for good.)
                w.until = Instant::now() + w.limit;
            }
        }
        if !moved {
            w.wait(Duration::MAX).map_err(|e| fail(if gone < head.len() + body.len() { "sending" } else { "its answer" }, &e))?;
        } else {
            w.left().map_err(|e| fail("its answer", &e))?;
        }
    }
}

/// What makes an answer no good.
#[derive(Debug)]
struct Bad(String);

impl From<&str> for Bad {
    fn from(s: &str) -> Bad {
        Bad(s.into())
    }
}

/// An answer as it comes: bytes in at `buf`, then its head and its body out.
struct Reader {
    /// To a HEAD, which has no body whatever its headers say.
    to_head: bool,
    buf: Vec<u8>,
    left: Left,
    /// How long the server lets its connection wait after this, if it does.
    idle: Option<Duration>,
}

/// What's still to come.
enum Left {
    Head,
    Bytes(u64),
    Chunked(Chunked),
    /// A body with no length: it ends as the connection does.
    Open,
    Nothing,
}

impl Reader {
    fn new(to_head: bool) -> Reader {
        Reader { to_head, buf: vec![], left: Left::Head, idle: None }
    }

    /// Its status and headers, once they're all here.
    fn head(&mut self) -> Result<Option<Answer>, Bad> {
        // Any `100 Continue`s go by first.
        let (status, headers, new) = loop {
            let mut hs = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut r = httparse::Response::new(&mut hs);
            match r.parse(&self.buf) {
                Ok(httparse::Status::Partial) if self.buf.len() <= MAX_HEAD => return Ok(None),
                Ok(httparse::Status::Partial) => return Err("its headers are too long".into()),
                Err(httparse::Error::TooManyHeaders) => return Err("it has too many headers".into()),
                Err(_) => return Err("it didn't answer in HTTP".into()),
                Ok(httparse::Status::Complete(at)) => {
                    let (status, new) = (r.code.unwrap_or(0), r.version == Some(1));
                    let hs: Vec<(String, String)> = r.headers.iter().map(|h| (h.name.to_ascii_lowercase(), String::from_utf8_lossy(h.value).trim().to_string())).collect();
                    self.buf.drain(..at);
                    match status {
                        101 => return Err("it switched protocols, unasked".into()),
                        100..=199 => {}
                        200..=999 => break (status, hs, new),
                        _ => return Err("it didn't answer in HTTP".into()),
                    }
                }
            }
        };
        let all = |k: &str| headers.iter().filter(|(n, _)| n == k).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        let (te, cl) = (all("transfer-encoding"), all("content-length"));
        self.left = if self.to_head || status == 204 || status == 304 {
            Left::Nothing
        } else if !te.is_empty() {
            if te.len() != 1 || !te[0].eq_ignore_ascii_case("chunked") {
                return Err("it answered in a transfer-encoding that wasn't asked for".into());
            }
            Left::Chunked(Chunked::default())
        } else {
            // Lengths that differ, or that aren't one: no telling where it ends.
            match cl.first() {
                None => Left::Open,
                Some(&n) if cl.iter().all(|&m| m == n) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => Left::Bytes(n.parse().unwrap_or(u64::MAX)),
                Some(_) => return Err("its content-length makes no sense".into()),
            }
        };
        // Kept only if there's one way to read where it ends, which any
        // server must have meant. (One may send a body with a HEAD's answer,
        // or with a 204 or 304 that has a length: it would come later.)
        let words = |k: &str| all(k).into_iter().flat_map(|v| v.split(',')).map(|w| w.trim().to_ascii_lowercase()).collect::<Vec<_>>();
        let none = matches!(self.left, Left::Nothing);
        let plain = !self.to_head && !(none && (!te.is_empty() || cl.iter().any(|&n| n != "0"))) && te.len() + cl.len() <= 1 && !matches!(self.left, Left::Open);
        if new && plain && !words("connection").iter().any(|w| w == "close") {
            // Its last second isn't used: a request takes time to get there.
            let says = words("keep-alive").iter().find_map(|w| w.strip_prefix("timeout=")?.trim().parse::<u64>().ok());
            self.idle = Some(says.map_or(KEPT_IDLE, |s| Duration::from_secs(s.saturating_sub(1)))).filter(|d| !d.is_zero());
        }
        Ok(Some(Answer { status, headers, body: vec![] }))
    }

    /// How long the connection may be kept, now that this is over.
    fn idle(&self) -> Option<Duration> {
        self.idle.filter(|_| self.done() && self.buf.is_empty())
    }

    /// How much more there is, if it says so.
    fn length(&self) -> Option<u64> {
        if let Left::Bytes(n) = self.left { Some(n) } else { None }
    }

    /// The next of its body, `room` bytes at most, onto `out`.
    fn body(&mut self, out: &mut Vec<u8>, room: usize) -> Result<(), Bad> {
        match &mut self.left {
            Left::Chunked(c) => {
                let used = c.feed(&self.buf, out, room).map_err(|e| Bad::from(e.0))?;
                self.buf.drain(..used);
                if c.done() {
                    self.left = Left::Nothing;
                }
            }
            Left::Bytes(n) => {
                let k = self.buf.len().min(room).min(usize::try_from(*n).unwrap_or(usize::MAX));
                out.extend(self.buf.drain(..k));
                *n -= k as u64;
                if *n == 0 {
                    self.left = Left::Nothing;
                }
            }
            Left::Open => out.extend(self.buf.drain(..room.min(self.buf.len()))),
            Left::Head | Left::Nothing => {}
        }
        Ok(())
    }

    /// It has all been read.
    fn done(&self) -> bool {
        matches!(self.left, Left::Nothing)
    }

    /// The connection closed: that's an end only for a body with no length.
    fn eof(&mut self) -> Result<(), Bad> {
        match self.left {
            Left::Open if self.buf.is_empty() => self.left = Left::Nothing,
            Left::Nothing | Left::Open => {}
            _ => return Err("the connection closed before the answer's end".into()),
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/fetch.rs"]
pub mod tests;
