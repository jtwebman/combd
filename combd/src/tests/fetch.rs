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
            if body.len() >= want {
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

fn send_to(f: &Arc<Fetcher>, list: List, ask: Value, body: &[u8]) -> (Value, Vec<u8>) {
    let mut msg = ask.to_string().into_bytes();
    msg.push(b'\n');
    msg.extend_from_slice(body);
    let (tx, rx) = channel();
    let _held = f.start("acme/app", Arc::new(list), msg, Duration::from_secs(60), Box::new(move |a| tx.send(a).unwrap()));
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

#[test]
fn a_request_goes_out_as_asked() {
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
    assert_eq!(asked.recv().unwrap(), format!("POST /p?q=1 HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nauthorization: Bearer k\r\nuser-agent: combd\r\ncontent-length: 3\r\nconnection: close\r\n\r\na\nb"));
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
    let f = local();
    let to = |code: u16, l: &str| format!("HTTP/1.1 {code} x\r\nlocation: {l}\r\ncontent-length: 0\r\n\r\n").into_bytes();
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
    let (base, mut taken, mut whole) = (url("https://a.com/b/c?d"), 0, 0);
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
    }
    assert!(taken > 10_000 && whole > 10_000, "{taken} URLs and {whole} answers: too few to say anything");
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
