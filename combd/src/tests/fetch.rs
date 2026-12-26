//! Outbound HTTP, against servers that lie, stall, and redirect.

use super::*;
use std::net::TcpListener;
use std::sync::mpsc::{channel, Receiver};

fn rules(s: &[&str]) -> Vec<Rule> {
    s.iter().map(|r| rule(r).unwrap()).collect()
}

fn url(s: &str) -> Url {
    Url::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

/// A server that gives each connection in turn the next of `says`, and tells
/// what it was asked. It reads a head, and as much body as that says.
fn server(says: Vec<Vec<u8>>) -> (u16, Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for say in says {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = tx.send(asked(&mut s));
            let _ = s.write_all(&say);
        }
    });
    (port, rx)
}

fn asked(s: &mut (impl Read + ?Sized)) -> String {
    let (mut got, mut b) = (vec![], [0u8; 4096]);
    loop {
        let text = String::from_utf8_lossy(&got).to_string();
        if let Some((h, body)) = text.split_once("\r\n\r\n") {
            let want = h.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
            if body.len() >= want && (!h.contains("transfer-encoding: chunked") || body.ends_with("0\r\n\r\n")) {
                return text;
            }
        }
        match s.read(&mut b) {
            Ok(0) | Err(_) => return text,
            Ok(n) => got.extend_from_slice(&b[..n]),
        }
    }
}

fn local() -> Arc<Fetcher> {
    Arc::new(Fetcher::new("127.0.0.0/8, ::1", Limits::default()))
}

const LOCAL: &[&str] = &["127.0.0.0/8"];

fn send(f: &Arc<Fetcher>, allow: &[&str], ask: Value, body: &[u8]) -> (Value, Vec<u8>) {
    send_to(f, List { rules: rules(allow), cas: vec![] }, ask, body)
}

/// How `send` asks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Whole,
    /// The answer as a stream, and the request's body too.
    Answer,
    Both,
}

thread_local!(static HOW: std::cell::Cell<How> = const { std::cell::Cell::new(How::Whole) });

/// The same test, asking each way: they must all be as strict.
fn each_way(ways: &[How], test: fn()) {
    for &how in ways {
        HOW.set(how);
        eprintln!("{how:?}");
        test();
    }
    HOW.set(How::Whole);
}

const EACH: &[How] = &[How::Whole, How::Answer, How::Both];

/// A streaming fetch, from the cells' side.
struct Up {
    held: Option<Held>,
    said: Receiver<Said>,
    room: Tx,
}

impl Up {
    fn new(f: &Arc<Fetcher>, list: Arc<List>, ask: Value, body: &[u8]) -> Up {
        Up::by(f, "acme/app", list, ask, body)
    }

    fn by(f: &Arc<Fetcher>, app: &str, list: Arc<List>, ask: Value, body: &[u8]) -> Up {
        let (tx, said) = channel();
        let msg = [ask.to_string().as_bytes(), b"\n", body].concat();
        let held = f.stream(app, list, msg, Duration::from_secs(60), move |s| {
            let _ = tx.send(s);
        });
        Up { held, said, room: Tx::default() }
    }

    fn local(f: &Arc<Fetcher>, ask: Value) -> Up {
        Up::new(f, Arc::new(List { rules: rules(LOCAL), cas: vec![] }), ask, b"")
    }

    /// Send `b`, as there's room. False: it was over before all of it went.
    fn write(&mut self, mut b: &[u8]) -> bool {
        let mut kept = vec![];
        while !b.is_empty() && self.held.is_some() {
            let n = self.room.take(b.len());
            self.held.as_ref().unwrap().came(&b[..n]).unwrap();
            b = &b[n..];
            if n == 0 {
                match self.said.recv_timeout(Duration::from_secs(20)).expect("room, or an end") {
                    Said::Room(n) => self.room.more(n).unwrap(),
                    s @ Said::End(_) => {
                        kept.push(s);
                        break;
                    }
                    s => kept.push(s),
                }
            }
        }
        // (What came meanwhile is read next.)
        if !kept.is_empty() {
            let (tx, rx) = channel();
            kept.into_iter().chain(self.said.try_iter()).for_each(|s| tx.send(s).unwrap());
            let rest = std::mem::replace(&mut self.said, rx);
            std::thread::spawn(move || rest.into_iter().try_for_each(|s| tx.send(s)));
        }
        b.is_empty()
    }

    fn end(&self, end: End) {
        if let Some(h) = &self.held {
            h.ended(end).unwrap();
        }
    }

    fn next(&mut self) -> Said {
        loop {
            match self.said.recv_timeout(Duration::from_secs(60)).expect("an end, always") {
                Said::Room(n) => self.room.more(n).unwrap(),
                Said::Bytes(b) => {
                    if let Some(h) = &self.held {
                        h.more(b.len()).unwrap();
                    }
                    return Said::Bytes(b);
                }
                s => return s,
            }
        }
    }

    fn head(&mut self) -> Value {
        match self.next() {
            Said::Head(h) => serde_json::from_slice(&h).unwrap(),
            s => panic!("{s:?} before its head"),
        }
    }

    fn body(&mut self) -> (Vec<u8>, End) {
        let mut all = vec![];
        loop {
            match self.next() {
                Said::Bytes(b) => all.extend(b),
                Said::End(e) => return (all, e),
                s => panic!("{s:?} in its body"),
            }
        }
    }
}

fn send_to(f: &Arc<Fetcher>, list: List, ask: Value, body: &[u8]) -> (Value, Vec<u8>) {
    send_by(f, "acme/app", &Arc::new(list), ask, body)
}

fn send_by(f: &Arc<Fetcher>, app: &str, list: &Arc<List>, mut ask: Value, body: &[u8]) -> (Value, Vec<u8>) {
    let how = HOW.get();
    if how != How::Whole {
        if how == How::Both {
            ask["stream"] = true.into();
            ask.as_object_mut().unwrap().entry("method").or_insert("POST".into());
        }
        let mut up = Up::by(f, app, list.clone(), ask, if how == How::Both { b"" } else { body });
        if how == How::Both {
            up.write(body);
            up.end(End::Whole);
        }
        let head = up.head();
        return match up.body() {
            (b, End::Whole) => (head, b),
            (_, End::Cut) if head["error"].is_null() => (json!({ "kind": "failed", "sent": true }), vec![]),
            (b, End::Cut) => (head, b),
        };
    }
    let mut msg = ask.to_string().into_bytes();
    msg.push(b'\n');
    msg.extend_from_slice(body);
    let (tx, rx) = channel();
    let _held = f.start(app, list.clone(), msg, Duration::from_secs(60), Box::new(move |a| tx.send(a).unwrap()));
    let a = rx.recv_timeout(Duration::from_secs(60)).expect("an answer, always");
    let end = a.iter().position(|&b| b == b'\n').unwrap_or(a.len());
    (serde_json::from_slice(&a[..end]).unwrap(), a.get(end + 1..).unwrap_or(&[]).to_vec())
}

/// Nothing is left behind: no slot, no bytes.
fn settled(f: &Arc<Fetcher>) {
    let t = Instant::now();
    loop {
        let u = f.used.lock().unwrap();
        if u.running == 0 && u.bytes == 0 && u.apps.values().all(|a| a.running == 0 && a.bytes == 0) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{} running, {} bytes", u.running, u.bytes);
        drop(u);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn only_plain_urls() {
    for (s, host, port, path) in [
        ("https://a.example.com", "a.example.com", 443, "/"),
        ("HTTP://A.Example.Com./x?y=1#frag", "a.example.com", 80, "/x?y=1"),
        ("https://a.b:8443?q=/@:", "a.b", 8443, "/?q=/@:"),
        ("http://10.0.0.5/x", "10.0.0.5", 80, "/x"),
        ("http://[::1]:81/", "[::1]", 81, "/"),
        ("http://[2606:4700::1]/", "[2606:4700::1]", 80, "/"),
    ] {
        let u = url(s);
        assert_eq!((u.host_text().as_str(), u.port, u.path.as_str()), (host, port, path), "{s}");
    }
    for s in [
        "", "a.com", "//a.com/", "ftp://a.com/", "file:///etc/passwd", "https:/a.com", "https://", "https:///x", "http://a.com:0/", "http://a.com:99999/", "http://a.com:/", "http://a.com:+80/",
        // Two readers could see two hosts.
        "http://good.com@127.0.0.1/", "http://good.com\\@127.0.0.1/", "http://127.0.0.1\\.good.com/", "http://a.com:80@b.com/", "http://a b/", "http://a.com/ x", "http://a.com/\r\nx: y", "http://a\0.com/", "http://a..com/", "http://ａ.com/", "http://%31.com/",
        // Addresses in odd spellings.
        "http://2130706433/", "http://0x7f000001/", "http://0x7f.1/", "http://127.1/", "http://0177.0.0.1/", "http://1.2.3.4.5/", "http://127.0.0.0x1/", "http://[::1/", "http://[fe80::1%25eth0]/", "http://[::1]x/",
    ] {
        assert!(Url::parse(s).is_err(), "{s:?} was taken: {:?}", Url::parse(s));
    }
}

#[test]
fn redirects_go_where_they_say() {
    let u = url("https://a.com:8443/one/two?q=1");
    for (to, want) in [
        ("https://b.com/x", "https://b.com/x"),
        ("//b.com/x", "https://b.com/x"),
        ("/x?y#z", "https://a.com:8443/x?y"),
        ("x", "https://a.com:8443/one/x"),
        ("x?u=http://c.com/", "https://a.com:8443/one/x?u=http://c.com/"),
        ("?r=2", "https://a.com:8443/one/two?r=2"),
        ("#top", "https://a.com:8443/one/two?q=1"),
    ] {
        assert_eq!(u.join(to).unwrap().text(), want, "{to}");
    }
    for to in ["javascript:alert(1)", "file:///etc/passwd", "http://a.com\\@b.com/", "gopher://a.com/"] {
        assert!(u.join(to).is_err(), "{to}");
    }
}

#[test]
fn the_list_says_which_hosts() {
    let ok = |r: &[&str], u: &str| listed(&rules(r), &url(u));
    assert!(!ok(&[], "https://a.com/"), "nothing by default");
    assert!(ok(&["a.com"], "https://A.com./") && ok(&["a.com"], "http://a.com/") && ok(&["A.com"], "https://a.com/"));
    assert!(!ok(&["a.com"], "https://b.a.com/") && !ok(&["a.com"], "https://xa.com/") && !ok(&["a.com"], "https://a.com.b.com/"));
    assert!(!ok(&["a.com"], "https://a.com:8443/") && ok(&["a.com:8443"], "https://a.com:8443/") && !ok(&["a.com:8443"], "https://a.com/"));
    assert!(ok(&["*.a.com"], "https://b.a.com/") && ok(&["*.a.com"], "https://c.b.a.com/"));
    assert!(!ok(&["*.a.com"], "https://a.com/") && !ok(&["*.a.com"], "https://xa.com/"));
    assert!(ok(&["*"], "https://any.thing:9999/") && ok(&["*"], "http://1.1.1.1/"));
    assert!(ok(&["10.0.0.0/8"], "http://10.9.9.9:81/") && !ok(&["10.0.0.0/8"], "http://11.0.0.1/") && !ok(&["10.0.0.0/8"], "http://ten.example/"));
    assert!(ok(&["10.0.0.5"], "http://[::ffff:10.0.0.5]/"), "one address, however it's written");
    assert!(ok(&["sidecar:9000"], "http://sidecar:9000/"), "a host and its port");
    assert_eq!(rule("sidecar:rec"), Ok(Rule::Sidecar("rec".into())));
    assert!(!ok(&["sidecar:rec"], "http://rec/") && !ok(&["sidecar:rec"], "http://sidecar/"), "not a host");
    for bad in ["sidecar:", "sidecar:Rec", "sidecar:a.b", "sidecar:*", "sidecar://rec", "sidecar:rec:80", "", "**", "*.", "a.*.com", "*a.com", "https://a.com", "a.com/x", "a.com:0", "a.com:x", "10.0.0.0/33", "10.0/8", "127.1", "a b", "10.0.0.5:80"] {
        assert!(rule(bad).is_err(), "{bad:?} was taken");
    }
}

/// What isn't the internet takes both: the app names it, and the owner
/// allows it. `*` never does.
#[test]
fn private_addresses_need_both() {
    each_way(EACH, private_addresses_need_both_);
}

fn private_addresses_need_both_() {
    let inside = [
        "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.100.100.200", "100.64.0.1", "0.0.0.0", "0.1.2.3", "255.255.255.255", "224.0.0.1", "192.0.0.192", "198.18.0.1", "192.0.2.1",
        "::1", "::", "fe80::1", "fc00::1", "fd00:ec2::254", "ff02::1", "fec0::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254", "::127.0.0.1", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe", "64:ff9b:1::a00:1", "2002:7f00:1::", "2001:0:7f00:1::", "2001:db8::1", "3fff::1",
    ];
    for ip in inside {
        let ip: IpAddr = ip.parse().unwrap();
        assert!(!public(ip), "{ip} isn't the internet");
        assert!(!open_to(&rules(&["*"]), &[], ip, 80), "{ip} under *");
    }
    for ip in ["1.1.1.1", "8.8.8.8", "100.128.0.1", "172.32.0.1", "192.169.0.1", "2606:4700:4700::1111", "2a00:1450::1", "64:ff9b::808:808"] {
        assert!(public(ip.parse().unwrap()), "{ip} is the internet");
    }
    let (ip, own) = ("10.0.0.5".parse().unwrap(), [net("10.0.0.0/24").unwrap()]);
    assert!(open_to(&rules(&["10.0.0.0/8"]), &own, ip, 81));
    assert!(!open_to(&rules(&["10.0.0.0/8"]), &[], ip, 81), "the owner didn't");
    assert!(!open_to(&rules(&["*", "a.com"]), &own, ip, 81), "the app didn't");
    assert!(!open_to(&rules(&["10.0.0.0/8"]), &own, "10.0.1.5".parse().unwrap(), 81), "another network");
    let f = local();
    let (port, asked) = server(vec![]);
    for (allow, host) in [(&["*"][..], "127.0.0.1"), (&["*"], "localhost"), (&["*"], "[::1]"), (&["*"], "[::ffff:127.0.0.1]"), (&["127.0.0.0/8"], "localhost"), (&[], "127.0.0.1")] {
        let (r, _) = send(&f, allow, json!({ "url": format!("http://{host}:{port}/") }), b"");
        assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("denied"), Some(false)), "{allow:?} {host}: {r}");
    }
    let closed = Arc::new(Fetcher::new("", Limits::default()));
    assert_eq!(send(&closed, LOCAL, json!({ "url": format!("http://127.0.0.1:{port}/") }), b"").0["kind"], "denied");
    assert!(asked.try_recv().is_err(), "nobody connected");
    settled(&f);
}

/// Clouds' metadata services, and some of them as other addresses hold them:
/// mapped, by NAT64 (its own prefix, and ones networks pick).
pub const METADATA: &[&str] = &[
    "169.254.169.254", "169.254.169.252", "169.254.170.2", "169.254.170.23", "169.254.42.42", "169.254.0.23", "100.100.100.200", "168.63.129.16", "192.0.0.192",
    "fd00:ec2::254", "fd00:ec2::23", "fd20:ce::254", "fd00:42::42", "fd00:a9fe:a9fe::1", "fd00:c1::a9fe:a9fe", "fe80::a9fe:a9fe",
    "::ffff:169.254.169.254", "::ffff:100.100.100.200", "::ffff:168.63.129.16", "::169.254.169.254", "64:ff9b::a9fe:a9fe", "64:ff9b::a9fe:aa02", "64:ff9b:1::a9fe:a9fe", "fd12:3456::a9fe:a9fe", "2606:4700::6464:64c8",
];

/// No list opens one: not `*`, not a network the app names and the owner
/// allows, and not a sidecar at one. What's beside them in those lists is
/// open as before.
#[test]
fn a_clouds_metadata_is_never_reached() {
    each_way(EACH, a_clouds_metadata_is_never_reached_);
}

fn a_clouds_metadata_is_never_reached_() {
    let all = "0.0.0.0/0, ::/0, 169.254.169.254, fd20:ce::254";
    let list = ["*", "0.0.0.0/0", "::/0", "169.254.169.254", "fd20:ce::254"];
    for ip in METADATA {
        assert!(metadata(ip.parse().unwrap()), "{ip}");
        let at = if ip.contains(':') { format!("http://[{ip}]") } else { format!("http://{ip}") };
        let f = Arc::new(Fetcher::new(all, Limits::default()).sidecars(&format!("rec={at}:80 *")));
        for ask in [json!({ "url": format!("{at}/latest/"), "timeout_ms": 1000 }), json!({ "url": "/", "sidecar": "rec", "timeout_ms": 1000 })] {
            let (r, _) = send(&f, &[&list[..], &["sidecar:rec"]].concat(), ask, b"");
            assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("denied"), Some(false)), "{ip}: {r}");
        }
        settled(&f);
    }
    let own = [net("0.0.0.0/0").unwrap(), net("::/0").unwrap()];
    for ip in ["10.0.0.5", "169.254.1.1", "169.254.169.253", "100.100.100.201", "168.63.129.17", "fc00::1", "fd00:ec2::253", "fd20:ce::1", "fe80::1", "64:ff9b::a00:1"] {
        let ip = ip.parse().unwrap();
        assert!(!metadata(ip) && open_to(&rules(&list), &own, ip, 80), "{ip}");
    }
    // By names that lead there. (The system reads these as 169.254.169.254.)
    for host in ["2852039166", "0xa9fea9fe", "169.254.43518", "0251.0376.0251.0376"] {
        let f = Arc::new(Fetcher::new(all, Limits::default()));
        let (r, _) = send(&f, &["*", "0.0.0.0/0"], json!({ "url": format!("http://{host}/latest/"), "timeout_ms": 1000 }), b"");
        assert!(matches!(r["kind"].as_str(), Some("denied" | "bad")) && r["sent"] == false, "{host}: {r}");
        settled(&f);
    }
    // By a redirect, from where it may go. (One isn't followed at all with a
    // body that was streamed.)
    HOW.set(How::Whole);
    let (port, _) = server(vec![b"HTTP/1.1 302 x\r\nlocation: http://169.254.169.254/latest/\r\ncontent-length: 0\r\n\r\n".to_vec()]);
    let f = Arc::new(Fetcher::new(all, Limits::default()));
    let (r, _) = send(&f, &list, json!({ "url": format!("http://127.0.0.1:{port}/") }), b"");
    assert_eq!(r["kind"], "denied", "{r}");
    settled(&f);
}

/// On a machine of Google's, where its metadata server really answers
/// (plan.md, "Credentials from the host"): the test can reach it, and an app
/// can't, by its addresses or its names, though every list allows it.
#[test]
#[ignore = "needs a machine on Google"]
fn on_googles_machine_an_app_cant_ask_for_its_token() {
    let mut s = std::net::TcpStream::connect_timeout(&"169.254.169.254:80".parse().unwrap(), Duration::from_secs(3)).expect("no metadata server: is this a machine of Google's?");
    s.write_all(b"GET /computeMetadata/v1/instance/id HTTP/1.1\r\nhost: metadata.google.internal\r\nmetadata-flavor: Google\r\nconnection: close\r\n\r\n").unwrap();
    let mut said = String::new();
    s.read_to_string(&mut said).unwrap();
    assert!(said.starts_with("HTTP/1.1 200"), "{said}");
    let list = ["*", "0.0.0.0/0", "::/0", "169.254.169.254", "metadata.google.internal", "metadata", "sidecar:rec"];
    for host in ["169.254.169.254", "metadata.google.internal", "metadata", "[::ffff:169.254.169.254]", "[fd20:ce::254]"] {
        let f = Arc::new(Fetcher::new("0.0.0.0/0, ::/0", Limits::default()).sidecars(&format!("rec=http://{host}:80 *")));
        let path = "/computeMetadata/v1/instance/service-accounts/default/token";
        for mut ask in [json!({ "url": format!("http://{host}{path}") }), json!({ "url": path, "sidecar": "rec" })] {
            ask["headers"] = json!([["metadata-flavor", "Google"]]);
            let (r, body) = send(&f, &list, ask, b"");
            println!("{host}: {r}");
            assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("denied"), Some(false)), "{host}: {r}");
            assert!(body.is_empty(), "{host}");
        }
        settled(&f);
    }
}

#[test]
fn a_request_goes_out_as_asked() {
    each_way(&[How::Whole, How::Answer], a_request_goes_out_as_asked_);
}

fn a_request_goes_out_as_asked_() {
    let bytes: Vec<u8> = (0..=255).collect();
    let mut say = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Made\r\nX-One: 1\r\nset-cookie: a\r\nset-cookie: b\r\ncontent-length: 256\r\n\r\n".to_vec();
    say.extend_from_slice(&bytes);
    let (port, asked) = server(vec![say]);
    let f = local();
    let u = format!("http://127.0.0.1:{port}/p?q=1");
    let (r, body) = send(&f, LOCAL, json!({ "method": "POST", "url": u, "headers": [["Authorization", "Bearer k"]] }), b"a\nb");
    assert_eq!((&r["status"], &r["url"]), (&json!(201), &json!(u)));
    assert_eq!(r["headers"], json!([["x-one", "1"], ["set-cookie", "a"], ["set-cookie", "b"], ["content-length", "256"]]));
    assert_eq!(body, bytes);
    assert_eq!(asked.recv().unwrap(), format!("POST /p?q=1 HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nauthorization: Bearer k\r\nuser-agent: combd\r\ncontent-length: 3\r\n\r\na\nb"));
    settled(&f);
}

#[test]
fn nothing_is_smuggled_into_a_request() {
    let f = local();
    let u = "http://127.0.0.1:1/";
    for bad in [
        json!({ "url": u, "method": "GET / HTTP/1.1\r\nx: y\r\n\r\nGET" }),
        json!({ "url": u, "method": "CONNECT" }),
        json!({ "url": u, "method": 5 }),
        json!({ "url": u, "headers": [["x", "a\r\ny: b"]] }),
        json!({ "url": u, "headers": [["x", "a\nb"]] }),
        json!({ "url": u, "headers": [["x\r\ny", "a"]] }),
        json!({ "url": u, "headers": [["x y", "a"]] }),
        json!({ "url": u, "headers": [["", "a"]] }),
        json!({ "url": u, "headers": [["Host", "other"]] }),
        json!({ "url": u, "headers": [["Content-Length", "0"]] }),
        json!({ "url": u, "headers": [["transfer-encoding", "chunked"]] }),
        json!({ "url": u, "headers": [["x"]] }),
        json!({ "url": u, "headers": { "x": "y" } }),
        json!({ "url": u, "headers": vec![["x", "y"]; 101] }),
        json!({ "url": u, "headers": [["x", "y".repeat(40 << 10)]] }),
        json!({ "url": u, "timeout_ms": -1 }),
        json!({ "url": 7 }),
        json!([]),
    ] {
        let (r, _) = send(&f, LOCAL, bad.clone(), b"");
        assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("bad"), Some(false)), "{bad}: {r}");
    }
    let (r, _) = send(&f, LOCAL, json!({ "url": u, "headers": [["authorization", "sekret\nx"]] }), b"");
    assert!(!r.to_string().contains("sekret"), "{r}");
    assert_eq!(send(&f, LOCAL, json!({ "url": u, "method": "PUT" }), &vec![0; MAX_BODY + 1]).0["kind"], "bad");
    settled(&f);
}

#[test]
fn redirects_are_checked_and_keys_stay_home() {
    each_way(&[How::Whole, How::Answer], redirects_are_checked_and_keys_stay_home_);
}

fn redirects_are_checked_and_keys_stay_home_() {
    let f = local();
    let to = |code: u16, l: &str| format!("HTTP/1.1 {code} x\r\nlocation: {l}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").into_bytes();
    let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi".to_vec();
    let ask = |port: u16, more: Value| {
        let mut a = json!({ "method": "POST", "url": format!("http://127.0.0.1:{port}/a"), "headers": [["x-api-key", "k"], ["accept", "text/x"], ["content-type", "t/t"]] });
        a.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        a
    };
    // The same origin: the key goes along. A 302 makes a POST a GET.
    let (p, asked) = server(vec![to(302, "/b"), ok.clone()]);
    let (r, body) = send(&f, LOCAL, ask(p, json!({})), b"body");
    assert_eq!((&r["status"], &r["url"], &body[..]), (&json!(200), &json!(format!("http://127.0.0.1:{p}/b")), &b"hi"[..]));
    let second = asked.iter().nth(1).unwrap();
    assert!(second.starts_with("GET /b ") && second.contains("x-api-key: k") && !second.contains("content-") && second.ends_with("\r\n\r\n"), "{second}");
    // Another origin (a port is enough): only harmless headers. A 307 keeps the body.
    let (p2, asked2) = server(vec![ok.clone()]);
    let (p1, _a) = server(vec![to(307, &format!("http://127.0.0.1:{p2}/c"))]);
    assert_eq!(send(&f, LOCAL, ask(p1, json!({})), b"body").0["status"], 200);
    let there = asked2.recv().unwrap();
    assert!(there.starts_with("POST /c ") && there.ends_with("body") && there.contains("accept: text/x") && !there.contains("api-key"), "{there}");
    // To where it may not go: the list, and the address, each time.
    for (l, allow) in [("http://127.0.0.2:1/", &["127.0.0.1"][..]), ("http://169.254.169.254/latest/", &["127.0.0.1", "*"]), ("http://localhost:1/", &["127.0.0.1"]), ("https://x.invalid/", &["127.0.0.1"])] {
        let (p, _a) = server(vec![to(302, l)]);
        let (r, _) = send(&f, allow, ask(p, json!({})), b"");
        assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("denied"), Some(true)), "{l}: {r}");
    }
    // Round and round, and not at all.
    let (p, asked) = server(vec![to(302, "/a"); 5]);
    assert_eq!(send(&f, LOCAL, ask(p, json!({ "redirects": 2 })), b"").0["error"], "too many redirects");
    assert_eq!(asked.try_iter().count(), 3);
    let (p, _a) = server(vec![to(302, "/a")]);
    assert_eq!(send(&f, LOCAL, ask(p, json!({ "redirects": 0 })), b"").0["status"], 302);
    settled(&f);
}

/// What `Reader` makes of `say`, coming `step` bytes at a time.
fn read(say: &[u8], step: usize, head: bool) -> Result<Answer, Bad> {
    let (mut r, mut a) = (Reader::new(head), None);
    for b in say.chunks(step) {
        r.buf.extend_from_slice(b);
        if a.is_none() {
            a = r.head()?;
        }
        if let Some(a) = &mut a {
            r.body(&mut a.body, usize::MAX)?;
        }
        if r.done() {
            return Ok(a.unwrap());
        }
    }
    r.eof()?;
    Ok(a.unwrap())
}

/// An answer is whole or it's an error, however it's cut up on the way, and
/// wherever it's cut off.
#[test]
fn an_answer_cut_short_is_never_whole() {
    for (say, body) in [
        ("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello", "hello"),
        ("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n", ""),
        ("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nhel\r\n2;x=y\r\nlo\r\n0\r\nt: 1\r\n\r\n", "hello"),
        ("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No\r\n\r\n", ""),
    ] {
        for step in [1, 2, 3, 7, 1000] {
            assert_eq!(read(say.as_bytes(), step, false).unwrap().body, body.as_bytes(), "{say:?} by {step}");
            for end in 0..say.len() {
                assert!(read(&say.as_bytes()[..end], step, false).is_err(), "{:?} passed for whole", &say[..end]);
            }
        }
    }
    let get = |s: &str| read(s.as_bytes(), 1000, false);
    assert_eq!(get("HTTP/1.1 200 OK\r\n\r\nto the end").unwrap().body, b"to the end");
    assert_eq!(get("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi and more").unwrap().body, b"hi");
    assert_eq!(read(b"HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\n", 9, true).unwrap().body, b"", "to a HEAD");
    for bad in [
        "SSH-2.0-OpenSSH\r\n\r\n", "HTTP/1.1 101 Switch\r\n\r\n", "HTTP/1.1 200 OK\r\ncontent-length: -1\r\n\r\n", "HTTP/1.1 200 OK\r\ncontent-length: 1\r\ncontent-length: 2\r\n\r\nab",
        "HTTP/1.1 200 OK\r\ntransfer-encoding: gzip\r\n\r\nx", "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n", "HTTP/1.1 200 OK\r\ncontent-length: 99999999999999999999999\r\n\r\n",
    ] {
        assert!(get(bad).is_err(), "{bad:?} was taken");
    }
    assert!(get(&format!("HTTP/1.1 200 OK\r\nx: {}", "y".repeat(MAX_HEAD + 1))).is_err());
    assert!(get(&format!("HTTP/1.1 200 OK\r\n{}\r\n", "x: y\r\n".repeat(MAX_HEADERS + 1))).is_err());
}

/// However the answer says how long it is.
#[test]
fn an_answer_over_10_mb_isnt_kept() {
    let f = local();
    let big = "z".repeat(MAX_BODY + 1);
    for h in [format!("content-length: {}\r\n\r\n", big.len()), "\r\n".into(), format!("transfer-encoding: chunked\r\n\r\n{:x}\r\n", big.len())] {
        let (p, _a) = server(vec![format!("HTTP/1.1 200 OK\r\n{h}{big}").into_bytes()]);
        let (r, _) = send(&f, LOCAL, json!({ "url": format!("http://127.0.0.1:{p}/") }), b"");
        assert!(r["error"].as_str().unwrap().contains("over 10 MB"), "{r}");
    }
    settled(&f);
}

/// A server that sends a byte now and then is cut off at the request's time,
/// not each byte's.
#[test]
fn a_slow_server_is_cut_off() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        while s.write_all(b"H").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let f = local();
    let t = Instant::now();
    // (`H`s aren't HTTP: a body that never ends is what goes slowly.)
    let (r, _) = send(&f, LOCAL, json!({ "url": format!("http://127.0.0.1:{port}/"), "timeout_ms": 300 }), b"");
    assert!(matches!(r["kind"].as_str(), Some("timeout" | "failed")) && t.elapsed() < Duration::from_secs(20), "{r}");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        while s.write_all(b".").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let (r, _) = send(&f, LOCAL, json!({ "url": format!("http://127.0.0.1:{port}/"), "timeout_ms": 500 }), b"");
    assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("timeout"), Some(true)), "{r}");
    settled(&f);
}

/// Time to connect is its own: a server that never does TLS is given up on
/// by then, with nothing sent, and a slow answer isn't held to it.
#[test]
fn connecting_has_its_own_time() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let (f, port, t) = (local(), l.local_addr().unwrap().port(), Instant::now());
    let (r, _) = send(&f, LOCAL, json!({ "url": format!("https://127.0.0.1:{port}/"), "connect_timeout_ms": 200 }), b"");
    assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("timeout"), Some(false)), "{r}");
    assert!(t.elapsed() < Duration::from_secs(4));
    let slow = std::thread::spawn(move || {
        let (s, _) = l.accept().and_then(|_| l.accept()).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        (&s).write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi").unwrap();
        s
    });
    let (r, b) = send(&f, LOCAL, json!({ "url": format!("http://127.0.0.1:{port}/"), "connect_timeout_ms": 200 }), b"");
    assert_eq!((r["status"].as_u64(), &b[..]), (Some(200), &b"hi"[..]), "{r}");
    drop(slow.join());
    settled(&f);
}

/// Each cap says so, is one app's where it should be, and is given back.
#[test]
fn one_app_cant_use_it_all_up() {
    let f = Arc::new(Fetcher::new("", Limits { per_app: 2, per_node: 3, rate: 0, bytes: 1000, pq: false }));
    let (a, b) = (f.slot("a").unwrap(), f.slot("a").unwrap());
    assert_eq!(f.slot("a").err().unwrap().kind, "busy");
    let c = f.slot("b").unwrap();
    assert_eq!(f.slot("c").err().unwrap().kind, "busy", "the node's");
    a.hold(400).unwrap();
    assert!(b.hold(101).is_err(), "over half, for one app");
    c.hold(500).unwrap();
    drop(a);
    b.hold(500).unwrap();
    drop((b, c));
    settled(&f);
    let f = Arc::new(Fetcher::new("", Limits { rate: 1, ..Limits::default() }));
    assert!(f.slot("a").is_ok() && f.slot("a").is_ok());
    assert!(f.slot("a").err().unwrap().why.contains("1 requests a second"));
    assert!(f.slot("b").is_ok(), "another app's rate is its own");
}

/// Over TLS: the certificate must be the host's, and an end without a
/// goodbye isn't one.
#[test]
fn tls_is_checked() {
    each_way(EACH, tls_is_checked_);
}

fn tls_is_checked_() {
    let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(made.key_pair.serialize_der()).unwrap();
    let lib = || crate::tls::provider(false);
    let conf = Arc::new(rustls::ServerConfig::builder_with_provider(lib()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![made.cert.der().clone()], key).unwrap());
    let serve = |bye: bool| {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let conf = conf.clone();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut s = rustls::StreamOwned::new(rustls::ServerConnection::new(conf).unwrap(), s);
            asked(&mut s);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\nhalf");
            if bye {
                s.conn.send_close_notify();
            }
            let _ = s.flush();
        });
        format!("https://127.0.0.1:{port}/")
    };
    let (r, _) = send(&local(), LOCAL, json!({ "url": serve(true) }), b"");
    assert_eq!((r["kind"].as_str(), r["sent"].as_bool()), (Some("failed"), Some(false)), "nobody vouches for it: {r}");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(made.cert.der().clone()).unwrap();
    let mut f = Fetcher::new("127.0.0.0/8", Limits::default());
    f.tls = Arc::new(rustls::ClientConfig::builder_with_provider(lib()).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth());
    let f = Arc::new(f);
    let (r, body) = send(&f, LOCAL, json!({ "url": serve(true) }), b"");
    assert_eq!((&r["status"], &body[..]), (&json!(200), &b"half"[..]), "{r}");
    assert_eq!(send(&f, LOCAL, json!({ "url": serve(false) }), b"").0["kind"], "failed", "cut off");
    // It says how long it is, and all of it is here before that kind of
    // close: whole, however slowly it's read. One byte short isn't, nor is one
    // that doesn't say.
    for short in [Some(0), Some(1), None] {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, conf) = (l.local_addr().unwrap().port(), conf.clone());
        let sent = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut s = rustls::StreamOwned::new(rustls::ServerConnection::new(conf).unwrap(), s);
            asked(&mut s);
            let long = short.map_or(String::new(), |n| format!("content-length: {}\r\n", WINDOW + 9000 + n));
            s.write_all(format!("HTTP/1.1 200 OK\r\n{long}\r\n").as_bytes()).unwrap();
            s.write_all(&vec![7; WINDOW + 9000]).unwrap();
            s.flush().unwrap();
        });
        let up = Up::local(&f, json!({ "url": format!("https://127.0.0.1:{port}/") }));
        let mut got = 0;
        while got < WINDOW {
            if let Said::Bytes(b) = up.said.recv_timeout(Duration::from_secs(20)).unwrap() {
                got += b.len();
            }
        }
        sent.join().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        up.held.as_ref().unwrap().more(WINDOW).unwrap();
        let end = loop {
            match up.said.recv_timeout(Duration::from_secs(20)).unwrap() {
                Said::Bytes(b) => got += b.len(),
                Said::End(e) => break e,
                s => panic!("{s:?}"),
            }
        };
        assert_eq!((got, end == End::Whole), (WINDOW + 9000, short == Some(0)));
    }
    settled(&f);
}

/// For releases (check.sh): URLs and answers cut up, joined, and changed at
/// random. Nothing panics, a URL that's taken means one thing, and an answer
/// is the same one however it arrives.
#[test]
#[ignore]
fn fetch_fuzz() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut r = move |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n.max(1) as u64) as usize
    };
    let urls = ["https://a.example.com:8443/x/y?q=1#f", "http://127.0.0.1/", "http://[::ffff:10.0.0.1]:80/", "//b.com/../x", "?a=b", "http://user@h\\/", "0x7f.1", "http://a.b./%2e%2e/"];
    let answers = ["HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello", "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nhel\r\n2;x\r\nlo\r\n0\r\nt: 1\r\n\r\n", "HTTP/1.1 100 C\r\n\r\nHTTP/1.0 301 M\r\nlocation: /x\r\n\r\nrest"];
    let mut mix = |from: &[&str]| {
        let mut b = from[r(from.len())].as_bytes().to_vec();
        for _ in 0..r(4) {
            let at = r(b.len());
            match r(4) {
                0 if !b.is_empty() => b[at] = r(256) as u8,
                1 => b.truncate(at),
                2 => {
                    let o = from[r(from.len())].as_bytes();
                    b.splice(at..at, o[r(o.len())..].iter().copied());
                }
                _ => b.insert(at, b"\r\n:/@\\?#[].%0 \0"[r(15)]),
            }
        }
        (b, r(9) + 1)
    };
    let (base, mut taken, mut whole, mut kept) = (url("https://a.com/b/c?d"), 0, 0, 0);
    for i in 0..1_000_000 {
        let s = String::from_utf8_lossy(&mix(&urls).0).to_string();
        for u in [Url::parse(&s), base.join(&s)].into_iter().flatten() {
            taken += 1;
            assert_eq!(url(&u.text()), u, "{i}: {s:?}");
            assert!(!u.path.contains(['\r', '\n', ' ', '#']) && u.path.starts_with('/'), "{i}: {s:?}");
        }
        let _ = rule(&s);
        let (b, step) = mix(&answers);
        // (Not for one that breaks after its end: by then it's been given.)
        match (read(&b, usize::MAX, false), read(&b, step, false)) {
            (Ok(a), Ok(z)) => {
                whole += 1;
                assert!((a.status, &a.headers, &a.body) == (z.status, &z.headers, &z.body), "{i}: {b:?}");
            }
            (Err(_), Err(_)) => {}
            (a, z) => panic!("{i}: {b:?}: {a:?} at once, {z:?} by {step}"),
        }
        // Its connection is kept only where the answer ends, by a reader that
        // knows nothing else; and never with a byte after it in hand.
        let head = i % 5 == 0;
        for step in [step, b.len().max(1)] {
            if let Some(used) = kept_at(&b, step, head) {
                kept += 1;
                assert!(!head && ends_at(&b) == Some(used), "{i}: {b:?} by {step}: kept at {used}, ends at {:?}", ends_at(&b));
            }
        }
    }
    assert!(taken > 10_000 && whole > 10_000 && kept > 10_000, "{taken} URLs, {whole} answers and {kept} kept: too few to say anything");
}

/// How much of `say` had come when its connection could be kept, if ever.
fn kept_at(say: &[u8], step: usize, head: bool) -> Option<usize> {
    let (mut r, mut began, mut came) = (Reader::new(head), false, 0);
    for b in say.chunks(step) {
        r.buf.extend_from_slice(b);
        came += b.len();
        began = began || r.head().ok()?.is_some();
        if began {
            r.body(&mut vec![], usize::MAX).ok()?;
        }
        if r.done() {
            return r.idle().map(|_| came);
        }
    }
    None
}

/// Where the first answer in `b` ends, read the plainest way there is.
fn ends_at(b: &[u8]) -> Option<usize> {
    let find = |from: usize, what: &[u8]| b[from..].windows(what.len()).position(|w| w == what).map(|i| from + i + what.len());
    let mut at = 0;
    loop {
        // (Blank lines may come before an answer; and lines may end in \n.)
        while b[at..].starts_with(b"\r\n") || b[at..].starts_with(b"\n") {
            at += if b[at] == b'\r' { 2 } else { 1 };
        }
        let end = [find(at, b"\n\r\n"), find(at, b"\n\n")].into_iter().flatten().min()?;
        let head = String::from_utf8_lossy(&b[at..end]).to_ascii_lowercase();
        at = end;
        let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
        if status < 200 {
            continue;
        }
        let of = |k: &str| head.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':').map(|v| v.trim().to_string()));
        if of("transfer-encoding").is_none() {
            return Some(at + if status == 204 || status == 304 { 0 } else { of("content-length")?.parse::<usize>().ok()? });
        }
        loop {
            let line = find(at, b"\r\n")?;
            // (What's after a `;` is nobody's, and may be any bytes.)
            let size = std::str::from_utf8(b[at..line - 2].split(|&c| c == b';').next()?).ok()?;
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            at = line;
            if n > 0 {
                at = at.checked_add(n + 2).filter(|&a| a <= b.len())?;
                continue;
            }
            // Trailers, to a blank line.
            loop {
                let line = find(at, b"\r\n")?;
                let blank = line == at + 2;
                at = line;
                if blank {
                    return Some(at);
                }
            }
        }
    }
}

/// The two agree on answers that are as they should be.
#[test]
fn a_kept_answer_ends_where_it_ends() {
    let ok = "HTTP/1.1 200 OK\r\n";
    for (say, kept) in [
        (format!("{ok}content-length: 5\r\n\r\nhello"), true),
        (format!("HTTP/1.1 100 C\r\n\r\n{ok}content-length: 0\r\n\r\n"), true),
        (format!("{ok}transfer-encoding: chunked\r\n\r\n3\r\nhel\r\n2;x\r\nlo\r\n0\r\nt: 1\r\n\r\n"), true),
        ("HTTP/1.1 304 Same\r\n\r\n".into(), true),
        (format!("{ok}content-length: 5\r\nconnection: close\r\n\r\nhello"), false),
    ] {
        for step in 1..=say.len() {
            assert_eq!(kept_at(say.as_bytes(), step, false), kept.then_some(say.len()), "{say:?} by {step}");
        }
        assert_eq!(kept_at(say.as_bytes(), 1, true), None);
        assert_eq!(ends_at(say.as_bytes()), Some(say.len()), "{say:?}");
        // With more after it in hand, it isn't.
        assert_eq!(kept_at(format!("{say}x").as_bytes(), say.len() + 1, false), None);
    }
}

/// What isn't the body is small, or refused before it's read as JSON.
#[test]
fn a_huge_request_line_is_refused_unread() {
    let ask = |pad: usize, body: usize| Ask::parse(format!("{{\"url\":\"http://a.example/\",\"x\":[{}0]}}\n{}", "[],".repeat(pad), "b".repeat(body)).into_bytes());
    assert!(ask(10, 1 << 20).is_ok());
    let e = ask(1 << 20, 1).map(|_| ()).unwrap_err();
    assert!(e.contains("over 64 KB"), "{e}");
}

/// An entry's `ca` alone vouches for its host, and for nothing else.
#[test]
fn a_ca_is_for_its_own_host() {
    each_way(EACH, a_ca_is_for_its_own_host_);
}

fn a_ca_is_for_its_own_host_() {
    use crate::tls::test_ca::Ca;
    let (ours, other) = (Ca::new(), Ca::new());
    let hello = |s: &mut dyn crate::tls::test_ca::Both| {
        asked(s);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    };
    let f = local();
    let to = |name: &str, port: u16| json!({ "url": format!("https://{name}:{port}/") });
    // The list: the host by its name, and the network it's in.
    let list = |cas: &[(String, &Ca)]| List {
        rules: cas.iter().map(|(h, _)| rule(h).unwrap()).chain(rules(&["*", "127.0.0.0/8"])).collect(),
        cas: cas.iter().map(|(h, c)| (rule(h).unwrap(), c.pem())).collect(),
    };
    let said = |r: &(Value, Vec<u8>)| (r.0["kind"].as_str().unwrap_or("").to_string(), r.0["error"].as_str().unwrap_or("").to_string(), r.0["sent"].as_bool());
    let refused = |r: (Value, Vec<u8>), why: &str| {
        let (kind, e, sent) = said(&r);
        assert!(kind == "failed" && e.contains(why) && sent != Some(true), "{why}: {}", r.0);
    };
    let good = ours.serve("localhost", false, hello);
    let at = |p: u16| format!("localhost:{p}");
    for _ in 0..2 {
        let r = send_to(&f, list(&[(at(good), &ours)]), to("localhost", good), b"");
        assert_eq!((r.0["status"].as_u64(), &r.1[..]), (Some(200), &b"hi"[..]), "{}", r.0);
    }
    // Then, with the server known: no CA, another, and the right one but for
    // another entry. Nothing is left over from the times it was trusted.
    refused(send_to(&f, list(&[]), to("localhost", good), b""), "UnknownIssuer");
    refused(send_to(&f, list(&[(at(good), &other)]), to("localhost", good), b""), "certificate");
    refused(send_to(&f, list(&[(at(1), &ours), ("*.localhost".into(), &ours)]), to("localhost", good), b""), "UnknownIssuer");
    // The first that covers it is the one, not whichever works.
    refused(send_to(&f, list(&[(at(good), &other), (at(good), &ours)]), to("localhost", good), b""), "certificate");
    // Another name, and an address it isn't for.
    let wrong = ours.serve("db.example.com", false, hello);
    refused(send_to(&f, list(&[(at(wrong), &ours)]), to("localhost", wrong), b""), "not valid for name");
    refused(send_to(&f, list(&[("127.0.0.1".into(), &ours)]), to("127.0.0.1", good), b""), "not valid for name");
    let ended = ours.serve("localhost", true, hello);
    refused(send_to(&f, list(&[(at(ended), &ours)]), to("localhost", ended), b""), "expired");
    // Not in the clear, though the list has `*`, and by a redirect too.
    let r = send_to(&f, list(&[(at(good), &ours)]), json!({ "url": format!("http://localhost:{good}/") }), b"");
    assert!(said(&r).0 == "denied" && said(&r).1.contains("only https") && r.0["sent"] != true, "{}", r.0);
    // A CA doesn't open an address.
    let r = send_to(&f, List { rules: rules(&[&at(good)]), cas: vec![(rule(&at(good)).unwrap(), ours.pem())] }, to("localhost", good), b"");
    assert!(said(&r).0 == "denied" && said(&r).1.contains("public internet"), "{}", r.0);
    settled(&f);
}

/// A redirect's next hop is trusted as its own entry says, not the last's.
#[test]
fn a_ca_stays_behind_on_a_redirect() {
    each_way(&[How::Whole, How::Answer], a_ca_stays_behind_on_a_redirect_);
}

fn a_ca_stays_behind_on_a_redirect_() {
    use crate::tls::test_ca::Ca;
    let (a, b) = (Ca::new(), Ca::new());
    let end = b.serve("localhost", false, |s| {
        asked(s);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    });
    let start = a.serve("localhost", false, move |s| {
        let to = if asked(s).starts_with("GET /plain") { "http" } else { "https" };
        let _ = s.write_all(format!("HTTP/1.1 302 Found\r\nlocation: {to}://localhost:{end}/\r\ncontent-length: 0\r\n\r\n").as_bytes());
    });
    let f = local();
    let go = |path: &str, cas: &[(u16, &Ca)]| {
        let cas: Vec<_> = cas.iter().map(|(p, c)| (rule(&format!("localhost:{p}")).unwrap(), c.pem())).collect();
        let list = List { rules: rules(&["127.0.0.0/8", "*"]), cas };
        send_to(&f, list, json!({ "url": format!("https://localhost:{start}{path}") }), b"").0
    };
    assert_eq!(go("/", &[(start, &a), (end, &b)])["status"], 200);
    let r = go("/", &[(start, &a)]);
    assert!(r["error"].as_str().unwrap().contains("UnknownIssuer") && r["sent"] == true, "{r}");
    assert_eq!(go("/", &[(start, &a), (end, &a)])["kind"], "failed");
    assert_eq!(go("/plain", &[(start, &a), (end, &b)])["kind"], "denied");
    settled(&f);
}

/// Connections a server has open, once each has sent it something. It says
/// `say`, then reads on, and hears when each is closed.
pub fn holds(say: &'static [u8]) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let (port, open) = (l.local_addr().unwrap().port(), Arc::<std::sync::atomic::AtomicUsize>::default());
    let n = open.clone();
    std::thread::spawn(move || {
        for s in l.incoming().map_while(Result::ok) {
            let n = n.clone();
            std::thread::spawn(move || {
                let (mut s, mut b) = (s, [0u8; 4096]);
                let _ = s.read(&mut b);
                let _ = s.write_all(say);
                n.fetch_add(1, Relaxed);
                while s.read(&mut b).is_ok_and(|n| n > 0) {}
                n.fetch_sub(1, Relaxed);
            });
        }
    });
    (port, open)
}

/// Dropped, a request stops wherever it is: its connection closes, its
/// place is free at once, and nobody hears of it.
#[test]
fn one_thats_dropped_stops() {
    let f = local();
    let until = |what: &str, ok: &dyn Fn() -> bool| {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    // Waiting for a head, for the rest of a head, for a body with a length,
    // chunked, and with neither.
    for say in ["", "HTTP/1.1 200 OK\r\nx:", "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhi", "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nh", "HTTP/1.1 200 OK\r\n\r\nhi"] {
        let (port, open) = holds(say.as_bytes());
        let (tx, rx) = channel();
        let msg = |body: usize| [json!({ "method": "POST", "url": format!("http://127.0.0.1:{port}/") }).to_string().as_bytes(), b"\n", &vec![b'x'; body]].concat();
        let list = Arc::new(List { rules: rules(LOCAL), cas: vec![] });
        let start = |body| {
            let tx = tx.clone();
            f.start("acme/app", list.clone(), msg(body), Duration::from_secs(60), Box::new(move |a| tx.send(a).unwrap())).unwrap()
        };
        let all: Vec<Held> = (0..5).map(|_| start(100)).collect();
        until("the server has them", &|| open.load(Relaxed) == 5);
        drop(all);
        until("their connections close", &|| open.load(Relaxed) == 0);
        settled(&f);
        // Before it has done anything at all.
        drop(start(MAX_BODY));
        settled(&f);
        drop(tx);
        assert!(rx.recv_timeout(Duration::from_secs(1)).is_err(), "nobody hears of it");
    }
    // One that can't send any more, to a server that doesn't read.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let msg = [json!({ "method": "POST", "url": format!("http://{}/", l.local_addr().unwrap()) }).to_string().as_bytes(), b"\n", &vec![b'x'; MAX_BODY]].concat();
    let held = f.start("acme/app", Arc::new(List { rules: rules(LOCAL), cas: vec![] }), msg, Duration::from_secs(60), Box::new(|_| panic!("it was dropped")));
    let (mut s, _) = l.accept().unwrap();
    let mut b = vec![0; 1 << 20];
    s.read_exact(&mut b[..1000]).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    drop(held);
    settled(&f);
    while s.read(&mut b).is_ok_and(|n| n > 0) {}
}

/// Takes requests, and gives `f` each connection.
pub fn serve(f: impl Fn(std::net::TcpStream) + Send + Sync + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = format!("http://{}/", l.local_addr().unwrap());
    let f = Arc::new(f);
    std::thread::spawn(move || {
        for s in l.incoming().map_while(Result::ok) {
            let f = f.clone();
            std::thread::spawn(move || f(s));
        }
    });
    to
}

/// A request's head, and what came of its body with it.
pub fn head_of(s: &mut impl Read) -> (String, Vec<u8>) {
    let (mut got, mut b) = (vec![], [0u8; 4096]);
    loop {
        if let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = got.split_off(at + 4);
            return (String::from_utf8(got).unwrap(), rest);
        }
        let n = s.read(&mut b).unwrap();
        assert!(n > 0, "a head cut off");
        got.extend_from_slice(&b[..n]);
    }
}

fn some(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ (i >> 13) as u8).collect()
}

/// Every size, both ways at once, framed each way it can be: each byte
/// comes once, in order, and then the end.
#[test]
fn bodies_stream_both_ways() {
    // It sends back what comes as it comes, framed as the path says.
    let to = serve(|mut s| {
        let (head, rest) = head_of(&mut s);
        let mut w = s.try_clone().unwrap();
        let sized = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map(|n| n.parse::<usize>().unwrap());
        assert_eq!(sized.is_none(), head.contains("transfer-encoding: chunked\r\n"), "{head}");
        let chunk = head.starts_with("POST /chunked");
        let how = if chunk { "transfer-encoding: chunked\r\n".into() } else if let (Some(n), true) = (sized, head.starts_with("POST /sized")) { format!("content-length: {n}\r\n") } else { String::new() };
        write!(w, "HTTP/1.1 200 OK\r\n{how}\r\n").unwrap();
        let (mut d, mut raw, mut left, mut b) = (Chunked::default(), rest, sized, vec![0; 50_000]);
        loop {
            let mut out = vec![];
            match &mut left {
                None => {
                    let n = d.feed(&raw, &mut out, usize::MAX).unwrap();
                    assert_eq!(n, raw.len(), "bytes after the end");
                }
                Some(n) => {
                    *n = n.checked_sub(raw.len()).expect("more than its length");
                    out = raw;
                }
            }
            if !out.is_empty() {
                if chunk {
                    write!(w, "{:x}\r\n", out.len()).unwrap();
                }
                w.write_all(&out).unwrap();
                if chunk {
                    w.write_all(b"\r\n").unwrap();
                }
            }
            if left.map_or(d.done(), |n| n == 0) {
                if chunk {
                    w.write_all(b"0\r\nt: 1\r\n\r\n").unwrap();
                }
                return;
            }
            let n = s.read(&mut b).unwrap();
            assert!(n > 0, "a body cut off");
            raw = b[..n].to_vec();
        }
    });
    let f = local();
    for n in [0, 1, 5, PIECE - 1, PIECE, PIECE + 1, WINDOW - 1, WINDOW, WINDOW + 1, 6 << 20] {
        let want = some(n);
        for (path, length) in [("chunked", json!(true)), ("chunked", json!(n)), ("sized", json!(n)), ("open", json!(true))] {
            let mut up = Up::local(&f, json!({ "method": "POST", "url": format!("{to}{path}"), "stream": length }));
            // (Written and read at once, as an echo needs.)
            let (mut sent, mut got, mut head, mut ended) = (0, vec![], None, false);
            let end = loop {
                let k = up.room.take(70_000.min(n - sent));
                if k > 0 {
                    up.held.as_ref().unwrap().came(&want[sent..sent + k]).unwrap();
                    sent += k;
                    continue;
                }
                if sent == n && !std::mem::replace(&mut ended, true) {
                    up.end(End::Whole);
                }
                match up.said.recv_timeout(Duration::from_secs(20)).unwrap() {
                    Said::Room(k) => up.room.more(k).unwrap(),
                    Said::Head(h) => head = Some(serde_json::from_slice::<Value>(&h).unwrap()),
                    Said::Bytes(b) => {
                        up.held.as_ref().unwrap().more(b.len()).unwrap();
                        got.extend(b);
                    }
                    Said::End(e) => break e,
                }
            };
            assert!(end == End::Whole && got == want && head.unwrap()["status"] == 200, "{n} {path} {length}: {} came back, {end:?}", got.len());
        }
    }
    settled(&f);
}

/// A request's body that isn't all there never looks whole, however it's
/// framed: it's cut off, or shorter or longer than it was said to be, or its
/// fetch is dropped.
#[test]
fn a_body_we_stop_sending_is_never_whole() {
    let (tx, rx) = channel();
    let to = serve(move |mut s| {
        let (head, mut all) = head_of(&mut s);
        let _ = s.read_to_end(&mut all);
        let whole = match head.lines().find_map(|l| l.strip_prefix("content-length: ")) {
            Some(n) => all.len() >= n.parse().unwrap(),
            None => {
                let mut c = Chunked::default();
                c.feed(&all, &mut vec![], usize::MAX).unwrap();
                c.done()
            }
        };
        tx.send((whole, all.len())).unwrap();
    });
    let f = local();
    for (length, n, end, why) in [(json!(true), 100_000, Some(End::Cut), "cut off"), (json!(200_000), 100_000, Some(End::Cut), "cut off"), (json!(200_000), 100_000, Some(End::Whole), "less of a body"), (json!(99_999), 100_000, None, "more of a body"), (json!(true), 100_000, None, "")] {
        let mut up = Up::local(&f, json!({ "method": "PUT", "url": to, "stream": length }));
        up.write(&some(n));
        if let Some(e) = end {
            up.end(e);
        }
        if why.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        } else {
            let r = up.head();
            assert!(r["error"].as_str().unwrap().contains(why), "{length} {end:?}: {r}");
            assert_eq!(up.body(), (vec![], End::Cut));
        }
        drop(up);
        let (whole, got) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!whole, "{length} {end:?}: whole, with {got} bytes");
    }
    settled(&f);
}

/// Wherever it breaks off, and however it's framed: the same bytes, and an
/// end that says so.
#[test]
fn a_streamed_answer_cut_short_is_never_whole() {
    let f = local();
    for say in ["HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello", "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nhel\r\n2\r\nlo\r\n0\r\nt: 1\r\n\r\n", "HTTP/1.1 103 Hints\r\n\r\nHTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello"] {
        for cut in (0..=say.len()).step_by(1) {
            let (p, _a) = server(vec![say.as_bytes()[..cut].to_vec()]);
            let mut up = Up::local(&f, json!({ "url": format!("http://127.0.0.1:{p}/") }));
            let head = up.head();
            let (b, end) = up.body();
            let whole = cut == say.len();
            assert_eq!(end == End::Whole, whole, "{:?}", &say[..cut]);
            assert!(b"hello".starts_with(&b[..]) && (!whole || b == b"hello") && (head["error"].is_string() || head["status"] == 200), "{:?}", &say[..cut]);
            assert!(head["error"].is_null() || b.is_empty() && head["sent"] == true, "{head}");
        }
    }
    settled(&f);
}

/// A body that was streamed can't be sent again. A 303 wants none of it, so
/// that's followed, and what's still being written goes nowhere.
#[test]
fn a_streamed_body_isnt_sent_again() {
    let f = local();
    for code in [301, 302, 307, 308] {
        let (p, asked) = server(vec![format!("HTTP/1.1 {code} x\r\nlocation: /b\r\ncontent-length: 0\r\n\r\n").into_bytes(); 2]);
        let ask = json!({ "method": "POST", "url": format!("http://127.0.0.1:{p}/a"), "stream": true });
        let mut up = Up::local(&f, ask.clone());
        up.write(b"some");
        up.end(End::Whole);
        let r = up.head();
        assert!(r["kind"] == "failed" && r["sent"] == true && r["error"].as_str().unwrap().contains("can't be sent again"), "{r}");
        assert_eq!(up.body().1, End::Cut);
        // Not followed, if it's asked not to: then it's an answer.
        let mut ask = ask;
        ask["redirects"] = 0.into();
        let mut up = Up::local(&f, ask);
        up.end(End::Whole);
        assert_eq!((up.head()["status"].as_u64(), up.body().1), (Some(code), End::Whole));
        assert_eq!(asked.try_iter().count(), 2);
    }
    let to = serve(|mut s| {
        let (head, _) = head_of(&mut s);
        if head.starts_with("POST") {
            s.write_all(b"HTTP/1.1 303 See\r\nlocation: /b\r\n\r\n").unwrap();
            let _ = s.read_to_end(&mut vec![]);
        } else {
            assert!(head.starts_with("GET /b ") && !head.contains("chunked") && !head.contains("content-"), "{head}");
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\nseen").unwrap();
        }
    });
    let mut up = Up::local(&f, json!({ "method": "POST", "url": to, "stream": true }));
    up.write(&some(5 << 20));
    assert_eq!(up.head()["status"], 200);
    assert_eq!(up.body(), (b"seen".to_vec(), End::Whole));
    // And only where the list lets it.
    for l in ["http://127.0.0.2:1/", "http://169.254.169.254/"] {
        let (p, _a) = server(vec![format!("HTTP/1.1 303 x\r\nlocation: {l}\r\n\r\n").into_bytes()]);
        let mut up = Up::new(&f, Arc::new(List { rules: rules(&["127.0.0.1", "*"]), cas: vec![] }), json!({ "method": "POST", "url": format!("http://127.0.0.1:{p}/"), "stream": true }), b"");
        up.end(End::Whole);
        assert_eq!(up.head()["kind"], "denied", "{l}");
    }
    settled(&f);
}

/// A server that has heard enough answers in the middle of the request, and
/// hangs up or doesn't: its answer is told, whole.
#[test]
fn an_early_answer_is_heard() {
    let f = local();
    for stays in [true, false] {
        let to = serve(move |mut s| {
            head_of(&mut s);
            s.write_all(b"HTTP/1.1 413 Too big\r\ncontent-length: 3\r\n\r\nbig").unwrap();
            if stays {
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let mut up = Up::local(&f, json!({ "method": "POST", "url": to, "stream": true }));
        let t = Instant::now();
        // (Hung up on, the reset may take the answer with it.)
        if !up.write(&some(20 << 20)) || stays {
            let r = up.head();
            assert!(r["status"] == 413 || !stays && r["kind"] == "failed", "{r}");
            assert!(t.elapsed() < Duration::from_secs(2));
        }
    }
    settled(&f);
}

/// One that isn't read holds a window's worth, and the server waits.
#[test]
fn a_stream_nobody_reads_holds_its_window() {
    let wrote = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = wrote.clone();
    let to = serve(move |mut s| {
        head_of(&mut s);
        s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        while s.write_all(&[7; 65536]).is_ok() {
            n.fetch_add(65536, Relaxed);
        }
    });
    let f = local();
    let up = Up::local(&f, json!({ "url": to, "timeout_ms": 200 }));
    let (mut got, mut head) = (0, false);
    // (Longer than its time: that isn't the server's to answer for.)
    while let Ok(s) = up.said.recv_timeout(Duration::from_millis(1000)) {
        match s {
            Said::Head(_) => head = true,
            Said::Bytes(b) => got += b.len(),
            s => panic!("{s:?}"),
        }
    }
    let was = wrote.load(Relaxed);
    assert!(head && got == WINDOW && was < 64 << 20, "{got} bytes told, {was} written");
    up.held.as_ref().unwrap().more(WINDOW).unwrap();
    assert!(matches!(up.said.recv_timeout(Duration::from_secs(5)).unwrap(), Said::Bytes(_)), "it goes on");
    // Room for more than was told is the cells' lie, and so is a body
    // past the window, or after its end.
    let h = up.held.as_ref().unwrap();
    assert!(h.more(WINDOW + 1).is_err() && h.came(&vec![0; WINDOW + 1]).is_err());
    h.ended(End::Whole).unwrap();
    assert!(h.ended(End::Whole).is_err() && h.came(b"x").is_err());
    drop(up);
    settled(&f);
}

/// A stream's time is for each wait on the server: one that keeps sending may
/// take longer, one that stops may not, and what the cell takes isn't counted.
/// (None of these servers hangs up, so an end is the limit's doing. The limit
/// is thirty times what lies between two parts of an answer, for a busy machine.)
#[test]
fn a_streams_time_is_the_servers() {
    const LIMIT: Duration = Duration::from_secs(3);
    let to = serve(|mut s| {
        let (head, mut b) = head_of(&mut s);
        while !b.ends_with(b"0\r\n\r\n") && head.starts_with("POST") {
            let mut more = [0; 100];
            let n = s.read(&mut more).unwrap();
            b.extend_from_slice(&more[..n]);
        }
        // Until the other side hangs up.
        let hold = |mut s: std::net::TcpStream| while s.read(&mut [0; 100]).is_ok_and(|n| n > 0) {};
        if head.contains(" /never ") {
            return hold(s);
        }
        while head.contains(" /soon ") {
            if s.write_all(b"HTTP/1.1 102 Soon\r\n\r\n").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n.");
        let t = Instant::now();
        while head.contains(" /on ") && t.elapsed() < LIMIT * 3 / 2 {
            std::thread::sleep(Duration::from_millis(100));
            let _ = s.write_all(b".");
        }
        if head.contains(" /stops ") {
            hold(s);
        }
    });
    let f = local();
    let up = |path: &str, stream: bool| {
        let mut ask = json!({ "url": format!("{to}{path}"), "timeout_ms": LIMIT.as_millis() as u64 });
        if stream {
            (ask["method"], ask["stream"]) = ("POST".into(), true.into());
        }
        Up::local(&f, ask)
    };
    let answer = |mut up: Up| (up.head()["status"].as_u64(), up.body());
    std::thread::scope(|s| {
        s.spawn(|| {
            let t = Instant::now();
            let (status, (dots, end)) = answer(up("on", false));
            assert!((status, end) == (Some(200), End::Whole) && dots.len() > 1 && t.elapsed() > LIMIT, "{status:?} {end:?} after {:?}", t.elapsed());
        });
        s.spawn(|| assert_eq!(answer(up("stops", false)), (Some(200), (b".".to_vec(), End::Cut))));
        s.spawn(|| assert_eq!(up("never", false).head()["kind"], "timeout"));
        // Its answer is no nearer, for all it says.
        s.spawn(|| assert_eq!(up("soon", false).head()["kind"], "timeout"));
        // Longer than the limit between the parts of the request's body.
        s.spawn(|| {
            let mut up = up("", true);
            std::thread::sleep(LIMIT * 5 / 4);
            up.write(b"x");
            std::thread::sleep(LIMIT * 5 / 4);
            up.end(End::Whole);
            assert_eq!(answer(up), (Some(200), (b".".to_vec(), End::Whole)));
        });
    });
    settled(&f);
}

/// What `stream` may say, and that a whole one can't.
#[test]
fn a_streamed_request_makes_sense() {
    let f = local();
    let (p, _a) = server(vec![]);
    let u = format!("http://127.0.0.1:{p}/");
    let bad = |ask: Value, body: &[u8]| Up::new(&f, Arc::new(List { rules: rules(LOCAL), cas: vec![] }), ask, body).head()["kind"] == "bad";
    assert!(bad(json!({ "url": u, "stream": true }), b"") && bad(json!({ "method": "HEAD", "url": u, "stream": 3 }), b""));
    assert!(bad(json!({ "method": "POST", "url": u, "stream": true }), b"x") && bad(json!({ "method": "POST", "url": u, "stream": "x" }), b"") && bad(json!({ "method": "POST", "url": u, "stream": -1 }), b""));
    assert_eq!(send(&f, LOCAL, json!({ "method": "POST", "url": u, "stream": true }), b"").0["kind"], "bad");
    settled(&f);
}

/// A server that takes requests one after another on each connection. `say`
/// has the connection's number, the request's on it, and its path; what it
/// gives goes out, and `false` closes the connection. How many connections
/// there were, and are now.
pub fn keeps(say: impl Fn(usize, usize, &str, &mut std::net::TcpStream) -> bool + Send + Sync + 'static) -> (String, Arc<[std::sync::atomic::AtomicUsize; 2]>) {
    let n = Arc::<[std::sync::atomic::AtomicUsize; 2]>::default();
    let n2 = n.clone();
    let to = serve(move |mut s| {
        let me = n2[0].fetch_add(1, Relaxed) + 1;
        n2[1].fetch_add(1, Relaxed);
        let (mut got, mut b, mut nth) = (vec![], [0u8; 8192], 0);
        'all: loop {
            while let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8(got.drain(..at + 4).collect()).unwrap();
                let path = head.split(' ').nth(1).unwrap();
                nth += 1;
                // (Before its body is read, if it's asked to be early.)
                if path == "/early" && !say(me, nth, path, &mut s) {
                    break 'all;
                }
                let (len, mut c) = (head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse::<usize>().unwrap()), Chunked::default());
                let chunks = head.contains("transfer-encoding: chunked");
                loop {
                    if chunks {
                        let used = c.feed(&got, &mut vec![], usize::MAX).unwrap();
                        got.drain(..used);
                        if c.done() {
                            break;
                        }
                    } else if got.len() >= len {
                        got.drain(..len);
                        break;
                    }
                    match s.read(&mut b) {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => break 'all,
                    }
                }
                if path != "/early" && !say(me, nth, path, &mut s) {
                    break 'all;
                }
            }
            match s.read(&mut b) {
                Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                _ => break,
            }
        }
        n2[1].fetch_sub(1, Relaxed);
    });
    (to, n)
}

/// An answer that says who gave it.
fn told(me: usize, nth: usize, path: &str) -> String {
    let b = format!("{path} by {me}, its {nth}");
    format!("content-length: {}\r\n\r\n{b}", b.len())
}

fn any() -> Arc<List> {
    Arc::new(List { rules: rules(LOCAL), cas: vec![] })
}

/// Requests one after another take one connection, whatever way they go.
#[test]
fn a_connection_is_kept() {
    each_way(EACH, || {
        let (to, n) = keeps(|me, nth, path, s| {
            let say = match path {
                "/chunked" => "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nsum: 1\r\n\r\n".into(),
                "/hints" => format!("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Hints\r\nlink: x\r\n\r\nHTTP/1.1 200 OK\r\n{}", told(me, nth, path)),
                "/none" => "HTTP/1.1 204 No\r\n\r\n".into(),
                "/same" => "HTTP/1.1 304 Same\r\ncontent-length: 0\r\n\r\n".into(),
                "/empty" => "HTTP/1.1 404 No\r\ncontent-length: 0\r\nkeep-alive: max=10, timeout=9\r\nconnection: Keep-Alive\r\n\r\n".into(),
                "/there" => "HTTP/1.1 303 See\r\nlocation: /last\r\ncontent-length: 0\r\n\r\n".into(),
                _ => format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)),
            };
            s.write_all(say.as_bytes()).is_ok()
        });
        let (f, list) = (local(), any());
        for (path, status, body) in [("one", 200, "/one by 1, its 1"), ("chunked", 200, "abc"), ("hints", 200, "/hints by 1, its 3"), ("none", 204, ""), ("same", 304, ""), ("empty", 404, ""), ("there", 200, "/last by 1, its 8"), ("end", 200, "/end by 1, its 9")] {
            let r = send_by(&f, "acme/app", &list, json!({ "url": format!("{to}{path}"), "method": "POST" }), &some(100_000));
            assert_eq!((r.0["status"].as_u64(), std::str::from_utf8(&r.1).unwrap()), (Some(status), body), "{path}: {}", r.0);
        }
        assert_eq!((n[0].load(Relaxed), n[1].load(Relaxed)), (1, 1));
        settled(&f);
    });
}

/// Any answer that could leave something behind, or that says it's the last:
/// its connection isn't kept, and the next answer is the next request's.
#[test]
fn only_a_clean_end_is_kept() {
    let ok = "HTTP/1.1 200 OK\r\n";
    let cases: Vec<(&str, String)> = vec![
        ("HEAD", format!("{ok}content-length: 5\r\n\r\n")),
        ("HEAD", format!("{ok}content-length: 5\r\n\r\nhello")),
        ("GET", "HTTP/1.0 200 OK\r\ncontent-length: 2\r\nconnection: keep-alive\r\n\r\nhi".into()),
        ("GET", format!("{ok}connection: close\r\ncontent-length: 2\r\n\r\nhi")),
        ("GET", format!("{ok}connection: x\r\nconnection: y, Close\r\ncontent-length: 2\r\n\r\nhi")),
        ("GET", format!("{ok}content-length: 2\r\ncontent-length: 2\r\n\r\nhi")),
        ("GET", format!("{ok}content-length: 9\r\ntransfer-encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n")),
        ("GET", "HTTP/1.1 204 No\r\ncontent-length: 5\r\n\r\nhello".into()),
        ("GET", "HTTP/1.1 304 No\r\ncontent-length: 5\r\n\r\n".into()),
        ("GET", "HTTP/1.1 204 No\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n".into()),
        ("GET", format!("{ok}keep-alive: timeout=1\r\ncontent-length: 2\r\n\r\nhi")),
        ("GET", format!("{ok}keep-alive: timeout=0\r\ncontent-length: 2\r\n\r\nhi")),
        // Another's answer, stuck to the end of this one.
        ("GET", format!("{ok}content-length: 2\r\n\r\nhi{ok}content-length: 4\r\n\r\nevil")),
        ("GET", format!("{ok}transfer-encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n{ok}content-length: 4\r\n\r\nevil")),
        ("GET", format!("{ok}content-length: 2\r\n\r\nhi\r\n")),
        ("GET", format!("{ok}content-length: 2\r\n\r\nhi|{ok}content-length: 4\r\n\r\nevil")),
        // A redirect's body isn't read.
        ("GET", "HTTP/1.1 302 X\r\nlocation: /next\r\ncontent-length: 2\r\n\r\n|hi".into()),
    ];
    for how in [How::Whole, How::Answer] {
        HOW.set(how);
        for (method, first) in &cases {
            let first2 = first.clone();
            // (`|`: a while later.)
            let (to, n) = keeps(move |me, nth, path, s| {
                if (me, nth) == (1, 1) {
                    for (i, part) in first2.split('|').enumerate() {
                        std::thread::sleep(Duration::from_millis(30 * i as u64));
                        let _ = s.write_all(part.as_bytes());
                    }
                    return true;
                }
                s.write_all(format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)).as_bytes()).is_ok()
            });
            let (f, list) = (local(), any());
            let r = send_by(&f, "acme/app", &list, json!({ "url": to, "method": method }), b"");
            assert!(r.0["status"].is_u64(), "{first:?}: {}", r.0);
            std::thread::sleep(Duration::from_millis(if first.contains('|') { 100 } else { 0 }));
            let r = send_by(&f, "acme/app", &list, json!({ "url": format!("{to}mine") }), b"");
            let says = String::from_utf8(r.1).unwrap();
            assert!(r.0["status"] == 200 && says.starts_with("/mine by 2"), "{first:?}: {says}");
            assert_eq!(n[0].load(Relaxed), 2, "{first:?}");
        }
    }
    HOW.set(How::Whole);
    // An answer that came before all of the request was sent.
    let (to, n) = keeps(|me, nth, path, s| s.write_all(format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)).as_bytes()).is_ok());
    let (f, list) = (local(), any());
    let mut up = Up::new(&f, list.clone(), json!({ "method": "POST", "url": format!("{to}early"), "stream": true }), b"");
    assert_eq!((up.head()["status"].as_u64(), up.body()), (Some(200), (b"/early by 1, its 1".to_vec(), End::Whole)));
    up.write(b"more");
    up.end(End::Whole);
    assert_eq!(send_by(&f, "acme/app", &list, json!({ "url": format!("{to}mine") }), b"").1, b"/mine by 2, its 1");
    assert_eq!(n[0].load(Relaxed), 2);
}

/// One app's connection is never another's; nor another process's, nor the
/// next deploy's, whose lists are others, though they say the same; nor
/// another host's or port's; nor is a sidecar's its address's.
#[test]
fn a_kept_connection_is_for_one_app_list_and_place() {
    let ok = |me: usize, nth: usize, path: &str, s: &mut std::net::TcpStream| s.write_all(format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)).as_bytes()).is_ok();
    let (to, n) = keeps(ok);
    let port = to.trim_end_matches('/').rsplit(':').next().unwrap().to_string();
    let f = Arc::new(Fetcher::new("127.0.0.0/8, ::1", Limits::default()).sidecars(&format!("rec=http://127.0.0.1:{port} *")));
    let list = || Arc::new(List { rules: rules(&["127.0.0.0/8", "localhost", &format!("localhost:{port}"), "sidecar:rec"]), cas: vec![] });
    let (one, two) = (list(), list());
    let mut most = 0;
    for (app, l, u) in [
        ("acme/app", &one, to.clone()),
        ("acme/app2", &one, to.clone()),
        ("other/app", &one, to.clone()),
        ("acme/app", &two, to.clone()),
        ("acme/app", &one, format!("http://localhost:{port}/")),
        ("acme/app", &one, "/".into()),
    ] {
        most += 1;
        for nth in 1..3 {
            let (r, b) = send_by(&f, app, l, if u == "/" { json!({ "sidecar": "rec", "url": u }) } else { json!({ "url": u }) }, b"");
            assert_eq!(String::from_utf8(b).unwrap(), format!("/ by {most}, its {nth}"), "{app} {u}: {r}");
        }
    }
    assert_eq!(n[0].load(Relaxed), most);
    // The list is gone (a deploy): so are its connections, unasked.
    assert_eq!(f.kept.lock().unwrap().len(), 6);
    drop(two);
    f.sweep();
    assert_eq!(f.kept.lock().unwrap().len(), 5);
    drop(one);
    f.sweep();
    let t = Instant::now();
    while n[1].load(Relaxed) > 0 {
        assert!(t.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A connection made under one CA vouches for nobody else.
#[test]
fn a_kept_connection_is_its_cas() {
    use crate::tls::test_ca::Ca;
    let (ours, other, n) = (Ca::new(), Ca::new(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let n2 = n.clone();
    let port = ours.serve("localhost", false, move |s| {
        n2.fetch_add(1, Relaxed);
        let mut b = [0; 4096];
        while s.read(&mut b).is_ok_and(|n| n > 0) {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
            let _ = s.flush();
            if b.starts_with(b"GET /last ") {
                break; // (this server is one connection at a time)
            }
        }
    });
    let f = local();
    let list = |ca: Option<&Ca>| Arc::new(List { rules: rules(&["127.0.0.0/8", &format!("localhost:{port}")]), cas: ca.map(|c| (rule(&format!("localhost:{port}")).unwrap(), c.pem())).into_iter().collect() });
    let l = list(Some(&ours));
    let go = |l: &Arc<List>, path: &str| send_by(&f, "acme/app", l, json!({ "url": format!("https://localhost:{port}/{path}") }), b"").0;
    for path in ["", "", ""] {
        assert_eq!(go(&l, path)["status"], 200);
    }
    assert_eq!((n.load(Relaxed), f.kept.lock().unwrap().len()), (1, 1), "one handshake");
    assert_eq!(go(&l, "last")["status"], 200);
    for l in [list(None), list(Some(&other))] {
        let r = go(&l, "");
        assert!(r["kind"] == "failed" && r["sent"] == false, "{r}");
    }
    assert_eq!(go(&list(Some(&ours)), "last")["status"], 200, "it still would");
    settled(&f);
}

/// Nothing is ever sent twice. A connection that the server closed is seen
/// to be, and another made; one that it closes as the request gets there is
/// a failure that says so.
#[test]
fn a_dead_connection_costs_nothing_or_says_so() {
    each_way(EACH, || {
        // It closes after each answer, and doesn't say so.
        let (to, n) = keeps(|me, nth, path, s| {
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)).as_bytes());
            false
        });
        let (f, list) = (local(), any());
        for i in 1..5 {
            let (r, b) = send_by(&f, "acme/app", &list, json!({ "url": to, "method": "POST" }), b"pay");
            assert_eq!(String::from_utf8(b).unwrap(), format!("/ by {i}, its 1"), "{r}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(n[0].load(Relaxed), 4);
        // It takes a second request, and closes without a word.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a2 = asked.clone();
        let (to, n) = keeps(move |me, nth, path, s| {
            a2.fetch_add(1, Relaxed);
            nth == 1 && s.write_all(format!("HTTP/1.1 200 OK\r\n{}", told(me, nth, path)).as_bytes()).is_ok()
        });
        assert_eq!(send_by(&f, "acme/app", &list, json!({ "url": to, "method": "POST" }), b"pay").0["status"], 200);
        let (r, _) = send_by(&f, "acme/app", &list, json!({ "url": to, "method": "POST" }), b"pay");
        assert!(r["kind"] == "failed" && r["sent"] == true, "{r}");
        assert_eq!((asked.load(Relaxed), n[0].load(Relaxed)), (2, 1), "once each");
        settled(&f);
    });
}

/// They wait for a few seconds at most, and there are only so many.
#[test]
fn kept_connections_are_few_and_brief() {
    let (to, n) = keeps(|me, nth, path, s| {
        std::thread::sleep(Duration::from_millis(50));
        let how = if path == "/brief" { "keep-alive: timeout=2\r\n" } else { "" };
        s.write_all(format!("HTTP/1.1 200 OK\r\n{how}{}", told(me, nth, path)).as_bytes()).is_ok()
    });
    let (f, list) = (Arc::new(Fetcher::new("127.0.0.0/8", Limits { rate: 0, ..Limits::default() })), any());
    let left = |f: &Fetcher| {
        let all = f.kept.lock().unwrap();
        (all[0].until - Instant::now(), all[0].c.made)
    };
    send_by(&f, "a/a", &list, json!({ "url": to }), b"");
    assert!(left(&f).0 > Duration::from_secs(3) && left(&f).0 <= KEPT_IDLE);
    send_by(&f, "a/a", &list, json!({ "url": format!("{to}brief") }), b"");
    assert!(left(&f).0 <= Duration::from_secs(1));
    // An old one isn't kept past its minute, however busy.
    let made = Instant::now() - Duration::from_secs(58);
    f.kept.lock().unwrap()[0].c.made = made;
    send_by(&f, "a/a", &list, json!({ "url": to }), b"");
    assert!(left(&f).0 <= Duration::from_secs(2) && left(&f).1 == made);
    f.kept.lock().unwrap()[0].until = Instant::now();
    f.sweep();
    let t = Instant::now();
    while n[1].load(Relaxed) > 0 {
        assert!(t.elapsed() < Duration::from_secs(20), "an idle one closes");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(n[0].load(Relaxed), 1);
    // An app that uses 10 at once keeps 8; and 20 such apps, the node's most.
    for a in 0..20 {
        let all: Vec<_> = (0..10).map(|_| {
            let (f, list, to) = (f.clone(), list.clone(), to.clone());
            std::thread::spawn(move || assert_eq!(send_by(&f, &format!("a/{a}"), &list, json!({ "url": to }), b"").0["status"], 200))
        }).collect();
        all.into_iter().for_each(|t| t.join().unwrap());
        let kept = f.kept.lock().unwrap();
        assert!(kept.iter().filter(|k| k.app == format!("a/{a}")).count() == KEPT_PER_APP && kept.len() <= KEPT_PER_NODE);
    }
    assert_eq!(f.kept.lock().unwrap().len(), KEPT_PER_NODE);
    settled(&f);
}

/// Many at once, of every kind, on few connections: each gets its own.
#[test]
fn answers_are_never_mixed_up() {
    let (to, n) = keeps(|me, nth, path, s| {
        let k: usize = path[1..].parse().unwrap();
        let b = some(k * 37 % 200_000);
        // (Some are the last on theirs.)
        let last = if k % 23 == 0 { "connection: close\r\n" } else { "" };
        let say = [format!("HTTP/1.1 200 OK\r\nx: {k}\r\n{last}content-length: {}\r\n\r\n", b.len()).as_bytes(), &b].concat();
        let chunks = [format!("HTTP/1.1 200 OK\r\nx: {k}\r\n{last}transfer-encoding: chunked\r\n\r\n{:x}\r\n", b.len()).as_bytes(), &b, b"\r\n0\r\n\r\n"].concat();
        let _ = (me, nth);
        let _ = s.write_all(if k % 3 == 0 && !b.is_empty() { &chunks } else { &say });
        k % 23 != 0
    });
    let (f, list) = (Arc::new(Fetcher::new("127.0.0.0/8", Limits { rate: 0, ..Limits::default() })), any());
    let all: Vec<_> = (0..8usize).map(|t| {
        let (f, list, to) = (f.clone(), list.clone(), to.clone());
        std::thread::spawn(move || {
            HOW.set(EACH[t % 3]);
            for i in 0..150 {
                let k = t * 1000 + i + 1;
                let (r, b) = send_by(&f, "acme/app", &list, json!({ "url": format!("{to}{k}"), "method": "POST" }), &some(i * 100));
                assert!(r["status"] == 200, "{k}: {r}");
                assert!(r["headers"][0] == json!(["x", k.to_string()]) && b == some(k * 37 % 200_000), "{k}: {r}");
            }
        })
    }).collect();
    all.into_iter().for_each(|t| t.join().unwrap());
    assert!(n[0].load(Relaxed) < 300, "{} connections for 1200 requests", n[0].load(Relaxed));
    settled(&f);
}
