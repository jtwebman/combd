//! HTTP at the edge, through a real node and its cells: what a cell sees of a
//! request, and what becomes of its answer.

use super::*;
use std::io::{Read, Write};
use std::net::TcpStream;

/// Answers with the request it got, behind headers of its own.
fn guest(headers: bool) -> Vec<u8> {
    let head = "200\\0aetag: \\22v1\\22\\0aaccept-ranges: bytes\\0acontent-type: text/plain\\0ax-frame-options: DENY\\0acontent-length: 3\\0acombd-client-ip: 9\\0a\\0a";
    // (An escape is three characters, for one byte.)
    let len = head.len() - 2 * head.matches('\\').count();
    wat::parse_str(format!(
        r#"(module
        (memory (export "memory") 4)
        (data (i32.const {at}) "{head}")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "combd_bytes"))
        {}
        (func (export "handle") (param $p i32) (param $len i32) (result i64)
          (i64.or (i64.shl (i64.const {at}) (i64.const 32)) (i64.extend_i32_u (i32.add (local.get $len) (i32.const {len}))))))"#,
        if headers { r#"(func (export "combd_headers"))"# } else { "" },
        at = 1024 - len,
    ))
    .unwrap()
}

fn node() -> (u16, impl Sized) {
    let eng = interp::Interp { max_pages: 16384 };
    let app = store::tempdir::Dir::new();
    let toml = r#"
[app]
name = "e"
[http.takes]
module = "takes"
routes = ["/takes"]
[http.plain]
module = "plain"
routes = ["/plain"]
[http.small]
module = "takes"
routes = ["/small"]
body_kb = 1
[http.stream]
module = "takes"
routes = ["/stream"]
stream_mb = 1
body_kb = 1
[durable.room]
module = "takes"
routes = ["/room/:id/*"]
body_kb = 1
[ws.live]
module = "takes"
routes = ["/live"]
"#;
    std::fs::write(app.0.join("combd.toml"), toml).unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "takes"), guest(true)).unwrap();
    std::fs::write(manifest::module_path(&app.0, "plain"), guest(false)).unwrap();
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let dir = store::tempdir::Dir::new();
    let (port, x, y) = server_app(eng, http::Config { pg, ..cfg(&dir.0.join("d"), 2) }, move |_| a);
    (port, (dir, app, x, y))
}

/// `req` (its head without the end), on `s`: the status, the head, and as
/// much body as it says.
fn ask(s: &mut TcpStream, req: &str, body: &str) -> (u16, String, String) {
    write!(s, "{req}\r\nhost: x\r\n\r\n{body}").unwrap();
    let (mut h, mut b) = (vec![], [0]);
    while !h.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).unwrap_or_else(|e| panic!("{e} after {:?}", String::from_utf8_lossy(&h)));
        h.push(b[0]);
    }
    let h = String::from_utf8(h).unwrap();
    let n = if req.starts_with("HEAD ") { 0 } else { field(&h, "content-length").map_or(0, |n| n.parse().unwrap()) };
    let mut out = vec![0; n];
    s.read_exact(&mut out).unwrap();
    (h[9..12].parse().unwrap(), h, String::from_utf8(out).unwrap())
}

fn field<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
}

fn dial(port: u16) -> TcpStream {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    s
}

/// A worker, objects on either loop, and WebSocket handshakes get their
/// request's headers, with what combd says of the client, which it can't say
/// itself. A module that doesn't ask for them gets what it always did.
#[test]
fn cells_see_headers() {
    let (port, _keep) = node();
    let s = &mut dial(port);
    let sent = "HTTP/1.1\r\nCookie: a=b\r\nCombd-Client-IP: 6.6.6.6\r\nX-Two: 1\r\nx-two: 2\r\nAuthorization: Bearer t";
    let seen = "\ncombd-client-ip: 127.0.0.1\ncombd-scheme: http\ncookie: a=b\nx-two: 1\nx-two: 2\nauthorization: Bearer t\n";
    assert_eq!(ask(s, &format!("GET /takes?q=1 {sent}"), "").2, format!("api GET /takes?q=1{seen}host: x\n\n"));
    assert_eq!(ask(s, &format!("POST /takes {sent}\r\ncontent-length: 5"), "\n\na:b").2, format!("api POST /takes{seen}content-length: 5\nhost: x\n\n\n\na:b"));
    assert_eq!(ask(s, &format!("GET /plain {sent}"), "").2, "api GET /plain");
    assert_eq!(ask(s, &format!("POST /plain {sent}\r\ncontent-length: 2"), "hi").2, "api POST /plain hi");
    for r in 0..6 {
        assert_eq!(ask(s, &format!("GET /room/r{r}/at?x {sent}"), "").2, format!("do GET /at?x{seen}host: x\n\n"));
        // (Not 101: refused, with what it saw.)
        let up = format!("{sent}\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==");
        for (path, inner) in [(format!("/room/r{r}/ws?x"), "/ws?x"), ("/live".into(), "/live")] {
            let got = ask(&mut dial(port), &format!("GET {path} {up}"), "").2;
            let id = got.strip_prefix(&format!("do WSOPEN {inner}{seen}host: x\n\n")).unwrap_or_else(|| panic!("{got:?}"));
            assert!(id.parse::<u64>().is_ok(), "{id:?}");
        }
    }
}

/// A cell's headers go out, but for combd's own; and by its `etag` and
/// `accept-ranges`, a client that has the answer isn't sent it again, and one
/// that wants a part gets that. All on one connection, so an answer a byte
/// too long or short breaks the next.
#[test]
fn answers_go_out_as_asked() {
    let (port, _keep) = node();
    let s = &mut dial(port);
    let whole = "api GET /plain";
    let (st, head, body) = ask(s, "GET /plain HTTP/1.1", "");
    assert_eq!((st, body.as_str(), field(&head, "x-frame-options")), (200, whole, Some("DENY")));
    assert!(head.matches("content-length").count() == 1 && !head.contains("combd-client-ip"), "{head}");

    let (st, head, _) = ask(s, "GET /plain HTTP/1.1\r\nif-none-match: \"v0\"\r\nif-none-match: W/\"v1\"", "");
    assert_eq!((st, field(&head, "content-length"), field(&head, "etag")), (304, None, Some("\"v1\"")));

    let (st, head, body) = ask(s, "GET /plain HTTP/1.1\r\nrange: bytes=4-6", "");
    assert_eq!((st, field(&head, "content-range"), body.as_str()), (206, Some("bytes 4-6/14"), "GET"));
    assert_eq!(ask(s, "GET /plain HTTP/1.1\r\nrange: bytes=4-6\r\nif-range: \"v0\"", "").2, whole, "it changed since");
    let (st, head, _) = ask(s, "GET /plain HTTP/1.1\r\nrange: bytes=14-", "");
    assert_eq!((st, field(&head, "content-range")), (416, Some("bytes */14")));

    // HEAD: how long it is, and none of it. (It used to be sent whole, and
    // the client took it for the next answer.)
    let (st, head, _) = ask(s, "HEAD /plain HTTP/1.1", "");
    assert_eq!((st, field(&head, "content-length")), (200, Some("15")));
    assert_eq!(ask(s, "GET /plain HTTP/1.1", "").2, whole);
}

/// `body_kb`: refused by its length, before any of it is read.
#[test]
fn a_route_caps_its_bodies() {
    let (port, _keep) = node();
    for path in ["/small", "/room/a/x", "/stream"] {
        let st = |n: usize, body: &str| ask(&mut dial(port), &format!("POST {path} HTTP/1.1\r\ncontent-length: {n}"), body).0;
        assert_eq!(st(1025, ""), 413, "{path}");
        assert_eq!(st(1024, &"x".repeat(1024)), 200, "{path}");
    }
    let big = "x".repeat(5000);
    assert_eq!(ask(&mut dial(port), "POST /takes HTTP/1.1\r\ncontent-length: 5000", &big).0, 200, "the others take what the node does");
}

/// Post-quantum key exchange with clients that have it, and X25519 or TLS 1.2
/// for those that don't, unless the node insists. (A hello with it is two
/// packets long.)
#[test]
fn post_quantum_first_and_only_if_it_must() {
    use rustls::crypto::aws_lc_rs::kx_group::X25519;
    use rustls::pki_types::pem::PemObject;
    let certs = store::tempdir::Dir::new();
    wire::make_certs(&certs.0, 1).unwrap();
    for must in [false, true] {
        let eng = interp::Interp { max_pages: 16384 };
        let a = app::App::single(&guest(true), 4);
        let dir = store::tempdir::Dir::new();
        let tls = Some((certs.0.join("node0.pem"), certs.0.join("node0.key")));
        let (port, _x, _y) = server_app(eng, http::Config { tls, tls_pq: must, ..cfg(&dir.0, 1) }, move |_| a);
        let ask = |groups: Option<Vec<&'static dyn rustls::crypto::SupportedKxGroup>>, v: &[&'static rustls::SupportedProtocolVersion]| {
            let mut p = (*tls::provider(false)).clone();
            p.kx_groups = groups.unwrap_or(p.kx_groups);
            let mut roots = rustls::RootCertStore::empty();
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(certs.0.join("ca.pem")).unwrap()).unwrap();
            let c = rustls::ClientConfig::builder_with_provider(Arc::new(p)).with_protocol_versions(v).unwrap().with_root_certificates(roots).with_no_client_auth();
            let mut s = rustls::StreamOwned::new(rustls::ClientConnection::new(Arc::new(c), "node0.combd".try_into().unwrap()).unwrap(), dial(port));
            s.write_all(b"GET /x HTTP/1.1\r\nhost: x\r\n\r\n").ok()?;
            let mut got = [0; 12];
            s.read_exact(&mut got).ok()?;
            assert_eq!(&got, b"HTTP/1.1 200");
            Some(s.conn.negotiated_key_exchange_group().unwrap().name())
        };
        use rustls::version::{TLS12, TLS13};
        use rustls::NamedGroup;
        assert_eq!(ask(None, &[&TLS13]), Some(NamedGroup::X25519MLKEM768));
        assert_eq!(ask(None, &[&TLS12, &TLS13]), Some(NamedGroup::X25519MLKEM768));
        let old = (!must).then_some(NamedGroup::X25519);
        assert_eq!(ask(Some(vec![X25519]), &[&TLS13]), old, "must: {must}");
        assert_eq!(ask(None, &[&TLS12]), old, "must: {must}");
        let stats: serde_json::Value = {
            // (Plain HTTP isn't spoken here: over TLS again.)
            let ca = wire::admin_client(&certs.0.join("ca.pem")).unwrap();
            let mut s = rustls::StreamOwned::new(rustls::ClientConnection::new(ca, "node0.combd".try_into().unwrap()).unwrap(), dial(port));
            s.write_all(b"GET /_combd/stats HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        assert_eq!((stats["tls_handshakes"].as_u64(), stats["tls_pq"].as_u64()), if must { (Some(3), Some(3)) } else { (Some(5), Some(3)) });
    }
}
