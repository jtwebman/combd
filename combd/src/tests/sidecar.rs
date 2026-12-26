//! Sidecars, through real nodes: an app asks by name, and what it may reach,
//! and where that is, is the node's owner's to say.

use super::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};

const FETCH: &str = r#""sidecar:rec""#;

/// A node with guest-sdk as `acme/shop` and `blog/news`, each at its own
/// host, whose `fetch` list is `fetch`; its owner set `sidecars`.
fn node_with(sidecars: &str, fetch: &str, limits: fetch::Limits) -> (u16, impl Sized) {
    let root = store::tempdir::Dir::new();
    let wasm = concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release");
    let wasm = std::fs::read_dir(wasm).ok().into_iter().flatten().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).expect("build guest-sdk first: cargo build --release --target wasm32-unknown-unknown");
    let mut dirs = vec![];
    for (org, app) in [("acme", "shop"), ("blog", "news")] {
        let d = root.0.join(org).join(app);
        std::fs::create_dir_all(d.join("modules")).unwrap();
        let toml = format!(
            "[app]\nname = \"{app}\"\ndomains = [\"{app}.test\"]\n[http.worker]\nmodule = \"guest\"\nroutes = [\"/fetch/*\", \"/hits\"]\nmax_concurrent = 1000\nfetch = [{fetch}]\n\
             [http.other]\nmodule = \"guest\"\nroutes = [\"/other/fetch/*\"]\n[durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\nfetch = [{fetch}]\n"
        );
        std::fs::write(d.join("combd.toml"), toml).unwrap();
        std::fs::copy(&wasm, manifest::module_path(&d, "guest")).unwrap();
        dirs.push((org.to_string(), d));
    }
    let eng = interp::Interp { max_pages: 16384 };
    let (a, _) = http::load_apps(&eng, &dirs).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    // (No private network is open to plain requests here.)
    let fetch = Arc::new(fetch::Fetcher::new("", limits).sidecars(sidecars));
    let (port, x, y) = server_app(eng, http::Config { fetch, ..cfg(&data.0, 1) }, move |_| a);
    (port, (root, data, x, y))
}

fn node(sidecars: &str, fetch: &str) -> (u16, impl Sized) {
    node_with(sidecars, fetch, Default::default())
}

fn ask_at(port: u16, host: &str, path: &str, v: Value) -> Value {
    let (code, body) = http_to(port, host, "POST", path, &v.to_string());
    let v: Value = serde_json::from_str(&body).unwrap_or(json!(body));
    assert!(code == 200 || code == 599, "{code}: {v}");
    v
}

/// `acme/shop` asks, and is told of the whole answer.
fn ask(port: u16, more: Value) -> Value {
    let mut v = json!({ "method": "GET", "url": "/x", "sidecar": "rec", "whole": true });
    v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    ask_at(port, "shop.test", "/fetch/1", v)
}

fn why(r: &Value) -> (&str, bool, &str) {
    (r["kind"].as_str().unwrap_or("none"), r["sent"] == true, r["error"].as_str().unwrap_or(""))
}

/// A service on this machine that gives each connection in turn the next of
/// `says`, and tells what it was asked.
fn service(says: Vec<String>) -> (u16, Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (port, serve(l, says))
}

fn serve(l: TcpListener, says: Vec<String>) -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for say in says {
            let Ok((mut s, _)) = l.accept() else { return };
            let _ = tx.send(heard(&mut s));
            // (It closes, so it says so: or the next request may be on its way
            // on this one as it does.)
            let _ = s.write_all(say.replacen("\r\n\r\n", "\r\nconnection: close\r\n\r\n", 1).as_bytes());
        }
    });
    rx
}

/// A request, head and body.
fn heard(s: &mut TcpStream) -> String {
    let (mut got, mut b) = (String::new(), [0; 4096]);
    loop {
        if let Some((h, body)) = got.split_once("\r\n\r\n") {
            let want = h.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
            if body.len() >= want {
                return got;
            }
        }
        match s.read(&mut b) {
            Ok(n) if n > 0 => got += &String::from_utf8_lossy(&b[..n]),
            _ => return got,
        }
    }
}

fn ok(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len())
}

fn to(code: u16, l: &str) -> String {
    format!("HTTP/1.1 {code} x\r\nlocation: {l}\r\ncontent-length: 0\r\n\r\n")
}

/// From a worker and from an object, at the owner's address, or its name.
#[test]
fn a_sidecar_answers_by_name() {
    let (at, asked) = service(vec![ok("one"), ok("two"), ok("three")]);
    let (port, _n) = node(&format!("rec=http://127.0.0.1:{at} acme/shop; byname = http://localhost:{at}/ acme/*"), r#""sidecar:rec", "sidecar:byname""#);
    let r = ask(port, json!({ "method": "POST", "url": "/rank?n=1", "body": "{}" }));
    assert_eq!((&r["status"], &r["text"], &r["url"]), (&json!(200), &json!("one"), &json!("sidecar:rec/rank?n=1")), "{r}");
    assert_eq!(asked.recv().unwrap(), format!("POST /rank?n=1 HTTP/1.1\r\nhost: 127.0.0.1:{at}\r\nx-key: k\r\nuser-agent: combd\r\ncontent-length: 2\r\n\r\n{{}}"));
    let r = ask_at(port, "shop.test", "/o/a/fetch", json!({ "method": "GET", "url": "/", "sidecar": "rec", "whole": true }));
    assert_eq!(r["text"], "two", "{r}");
    let r = ask(port, json!({ "sidecar": "byname" }));
    assert_eq!(r["text"], "three", "{r}");
}

/// It takes both: the process lists it, and the owner lets the app. Nobody
/// connects otherwise.
#[test]
fn a_sidecar_takes_the_app_and_the_owner() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let at = l.local_addr().unwrap().port();
    let one = json!({ "method": "GET", "url": "/", "sidecar": "rec" });
    let no = |port: u16, host: &str, path: &str, v: &Value, says: &str| {
        let r = ask_at(port, host, path, v.clone());
        assert!(matches!(why(&r), ("Denied", false, e) if e.contains(says)), "{host} {path} {v}: {r}, want {says}");
        r
    };
    // The owner's part missing: no sidecars (as on a node of a fleet that
    // has none), one of another name, and one for another app.
    let none: Vec<Value> = ["", &format!("other=http://127.0.0.1:{at} *"), &format!("rec=http://127.0.0.1:{at} blog/news acme/shopping shop/*")]
        .iter()
        .map(|s| {
            let (port, _n) = node(s, FETCH);
            no(port, "shop.test", "/o/a/fetch", &one, "no sidecar rec for acme/shop");
            no(port, "shop.test", "/fetch/1", &one, "no sidecar rec for acme/shop")
        })
        .collect();
    assert!(none.iter().all(|r| *r == none[0]), "an app can't tell another's sidecar from none: {none:?}");
    // The app's part: its list, each process's own. `*` is the internet.
    let all = format!("rec=http://127.0.0.1:{at} *");
    let (port, _n) = node(&all, FETCH);
    no(port, "shop.test", "/fetch/1", &json!({ "method": "GET", "url": "/", "sidecar": "rec2" }), "sidecar rec2 isn't in the process's `fetch` list");
    let (wide, _n) = node(&all, r#""*", "127.0.0.0/8", "rec""#);
    no(wide, "shop.test", "/fetch/1", &one, "sidecar rec isn't in the process's `fetch` list");
    // And a sidecar doesn't open its address, or its name as a host's.
    for url in [format!("http://127.0.0.1:{at}/"), format!("http://localhost:{at}/")] {
        no(wide, "shop.test", "/fetch/1", &json!({ "method": "GET", "url": url }), "isn't on the public internet");
        no(port, "shop.test", "/fetch/1", &json!({ "method": "GET", "url": url }), "`fetch` list");
    }
    no(port, "shop.test", "/fetch/1", &json!({ "method": "GET", "url": "http://rec/" }), "rec isn't in");
    assert!(l.accept().is_err(), "nobody connected");
}

/// Nothing an app writes, or passes on from people, is an address or another
/// header.
#[test]
fn an_app_cant_pick_the_address() {
    let (at, asked) = service(vec![ok("1"), ok("2")]);
    let (port, _n) = node(&format!("rec=http://127.0.0.1:{at} *"), FETCH);
    for url in ["http://127.0.0.1:1/", "https://example.com/", "sidecar:rec/x", "x", "", ":81/", "@127.0.0.1:1/", "/a b", "/x HTTP/1.1\r\nhost: b\r\n\r\n", "/a\\b", "/\0"] {
        assert_eq!(why(&ask(port, json!({ "url": url }))).0, "Bad", "{url:?}");
    }
    for h in [["x", "a\r\ny: b"], ["x\r\ny", "b"], ["Host", "b"], ["connection", "keep-alive"], ["transfer-encoding", "chunked"]] {
        assert_eq!(why(&ask(port, json!({ "header": h }))).0, "Bad", "{h:?}");
    }
    for name in ["", "Rec", "rec/x", "127.0.0.1", "rec:81", "a.b", "9", &"r".repeat(64)] {
        assert_eq!(why(&ask(port, json!({ "sidecar": name }))).0, "Bad", "{name:?}");
    }
    // A link from someone can't name one: that's not part of a URL.
    for url in ["sidecar:rec/x", "sidecar://rec/x"] {
        assert_eq!(why(&ask_at(port, "shop.test", "/fetch/1", json!({ "method": "GET", "url": url }))).0, "Bad", "{url}");
    }
    // What looks like a host in a path is a path.
    for path in ["//example.com/x", "/x@127.0.0.1:1/?u=http://b.com/"] {
        assert_eq!(ask(port, json!({ "url": path }))["status"], 200);
        let got = asked.recv().unwrap();
        assert!(got.starts_with(&format!("GET {path} HTTP/1.1\r\nhost: 127.0.0.1:{at}\r\n")), "{got}");
    }
}

/// A redirect stays at the sidecar or isn't followed, even to where the app
/// may go by itself, and never says where the sidecar is.
#[test]
fn a_sidecars_redirects_stay_there() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap().port();
    let here = format!("http://127.0.0.1:{at}");
    let next = TcpListener::bind("127.0.0.1:0").unwrap();
    next.set_nonblocking(true).unwrap();
    let beside = format!("http://127.0.0.1:{}/", next.local_addr().unwrap().port());
    let away = [beside.as_str(), "http://169.254.169.254/latest/", "https://example.com/", "//example.com/", "/\\example.com", "sidecar:rec/x", "file:///etc/passwd"];
    let mut says = vec![to(302, &format!("{here}/b?c")), ok("b"), to(307, "d"), ok("d")];
    says.extend(away.iter().map(|l| to(302, l)));
    says.extend([to(302, &format!("{here}/e?f")), to(201, &format!("{here}/new")), to(302, "https://example.com/x")]);
    says.extend(vec![to(302, "/x"); 3]);
    let asked = serve(l, says);
    let (port, _n) = node(&format!("rec={here} *"), r#""*", "sidecar:rec""#);
    for (want, line) in [("sidecar:rec/b?c", "GET /b?c "), ("sidecar:rec/a/d", "GET /a/d ")] {
        let r = ask(port, json!({ "url": "/a/x" }));
        assert_eq!((&r["status"], &r["url"]), (&json!(200), &json!(want)), "{r}");
        let got = asked.iter().nth(1).unwrap();
        assert!(got.starts_with(line) && got.contains("x-key: k"), "{got}");
    }
    for l in away {
        let r = ask(port, json!({}));
        let (kind, sent, e) = why(&r);
        assert!(matches!(kind, "Denied" | "Failed") && sent && e.starts_with("sidecar rec redirects ") && !e.contains("127.0.0.1"), "{l}: {r}");
    }
    assert!(next.accept().is_err(), "nobody connected next door");
    // Given as they are, but for its own address.
    for (code, l) in [(302, "/e?f"), (201, "/new"), (302, "https://example.com/x")] {
        let r = ask(port, json!({ "redirects": 0 }));
        assert_eq!((&r["status"], &r["headers"][0]), (&json!(code), &json!(["location", l])), "{r}");
        assert!(!r.to_string().contains("127.0.0.1"), "{r}");
    }
    assert_eq!(why(&ask(port, json!({ "redirects": 2 }))).2, "too many redirects");
}

/// One that's down, isn't there, speaks something else, never ends, or has
/// a bad certificate: an error by the time, which names only the sidecar.
#[test]
fn a_sidecar_that_fails_is_an_error() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for i in 0.. {
            let Ok((mut s, _)) = l.accept() else { return };
            std::thread::spawn(move || {
                heard(&mut s);
                match i {
                    0 => drop(s.write_all(b"SSH-2.0-x\r\n\r\n")),
                    1 => drop(s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhalf")),
                    // Without end: bytes as fast as they're taken, bytes
                    // now and then, and none.
                    2 => {
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                        while s.write_all(&[b'z'; 64 << 10]).is_ok() {}
                    }
                    3 => {
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                        while s.write_all(b".").is_ok() {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    _ => drop(s.read(&mut [0; 9])),
                }
            });
        }
    });
    let made = rcgen::generate_simple_self_signed(vec!["secret-name.internal".to_string()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(made.key_pair.serialize_der()).unwrap();
    let conf = Arc::new(rustls::ServerConfig::builder_with_provider(tls::provider(false)).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![made.cert.der().clone()], key).unwrap());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let tls = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut c = rustls::ServerConnection::new(conf).unwrap();
        while c.is_handshaking() && c.complete_io(&mut s).is_ok() {}
    });
    let down = free_ports(1)[0];
    let (port, _n) = node(
        &format!("rec=http://127.0.0.1:{bad} *; down=http://127.0.0.1:{down} *; gone=http://no-such-host.invalid *; tls=https://localhost:{tls} *"),
        r#""sidecar:rec", "sidecar:down", "sidecar:gone", "sidecar:tls""#,
    );
    for (name, ms, kind, sent, says) in [
        ("rec", 20_000, "Failed", true, "didn't answer in HTTP"),
        ("rec", 20_000, "Failed", true, "closed before the answer's end"),
        ("rec", 20_000, "Failed", true, "over 10 MB"),
        ("rec", 500, "Timeout", true, "too long"),
        ("rec", 500, "Timeout", true, "too long"),
        ("down", 20_000, "Failed", false, "connecting"),
        ("gone", 20_000, "Failed", false, "no such host"),
        ("tls", 20_000, "Failed", false, "TLS failed"),
    ] {
        let r = ask(port, json!({ "sidecar": name, "timeout_ms": ms }));
        let (k, s, e) = why(&r);
        assert!((k, s) == (kind, sent) && e.starts_with(&format!("sidecar {name}: ")) && e.contains(says), "want {kind} {says}: {r}");
        for secret in ["127.0.0.1", "localhost", "invalid", "internal", &bad.to_string(), &down.to_string()] {
            assert!(!e.contains(secret), "{e:?} says where it is");
        }
    }
    assert_eq!(http_to(port, "shop.test", "GET", "/hits", "").0, 200, "and the app goes on");
}

/// An app that fills its share waiting on a sidecar leaves the rest of it,
/// and of the node, to others; and gets its share back.
#[test]
fn one_app_cant_keep_a_sidecar_to_itself() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap().port();
    let (tx, held) = channel();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = l.accept() {
            if heard(&mut s).starts_with("GET /hang ") {
                let _ = tx.send(s);
            } else {
                let _ = s.write_all(ok("hi").as_bytes());
            }
        }
    });
    let (port, _n) = node_with(&format!("rec=http://127.0.0.1:{at} *"), FETCH, fetch::Limits { per_app: 3, per_node: 4, ..Default::default() });
    let hang = std::thread::spawn(move || ask_at(port, "shop.test", "/fetch/3", json!({ "method": "GET", "url": "/hang", "sidecar": "rec", "whole": true, "timeout_ms": 60_000 })));
    let held: Vec<TcpStream> = (0..3).map(|_| held.recv_timeout(PATIENCE).expect("all three are there")).collect();
    let quick = json!({ "method": "GET", "url": "/", "sidecar": "rec", "whole": true });
    let r = ask_at(port, "shop.test", "/fetch/1", quick.clone());
    assert!(matches!(why(&r), ("Busy", false, _)), "{r}");
    for _ in 0..5 {
        assert_eq!(ask_at(port, "news.test", "/fetch/1", quick.clone())["text"], "hi");
    }
    for mut s in held {
        s.write_all(ok("late").as_bytes()).unwrap();
    }
    assert_eq!(hang.join().unwrap()["text"], "late");
    assert!(eventually(3000, || ask_at(port, "shop.test", "/fetch/1", quick.clone())["text"] == "hi"));
}

/// What the owner got wrong is left out, so it allows less, and the rest
/// stands.
#[test]
fn a_mistake_in_the_owners_list_allows_nothing() {
    let (at, _asked) = service(vec![ok("hi")]);
    let u = format!("http://127.0.0.1:{at}");
    for bad in [
        format!("rec={u}"), format!("rec={u} acme"), format!("rec={u} acme/shop,blog/news"), format!("rec={u} acme/sh*"), format!("rec={u} */shop"), format!("rec={u} /*"), format!("rec={u} acme/shop/x"), format!("rec={u} **"),
        format!("rec=127.0.0.1:{at} *"), format!("rec={u}/api *"), format!("rec={u}/?q *"), format!("rec=http://me:pass@127.0.0.1:{at} *"), format!("rec=ftp://127.0.0.1:{at} *"), "rec= *".into(), "rec=".into(), "rec".into(),
        format!("Rec={u} *"), format!("9={u} *"), format!("={u} *"),
    ] {
        let (port, _n) = node(&bad, FETCH);
        let r = ask(port, json!({}));
        assert!(matches!(why(&r), ("Denied", false, _)), "{bad:?} was taken: {r}");
    }
    // (Two of one name: the first.)
    let (port, _n) = node(&format!(";; nope ;\n rec = {u}\n  acme/shop ; rec=http://127.0.0.1:1 *;"), FETCH);
    assert_eq!(ask(port, json!({}))["text"], "hi");
}
