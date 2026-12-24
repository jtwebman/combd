//! The SDK's WebSockets (`ws`), end to end: modules built with it
//! (guest-sdk, examples/chat; check.sh builds them), run in combd.

use super::*;
use serde_json::{json, Value};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

const GUEST_SDK: &str = r#"
[app]
name = "sdk"
[durable.object]
module = "guest"
routes = ["/o/:id/*"]
"#;

/// A server for the crate in `dir` (built), with its manifest, or
/// `manifest` in place of it.
fn app(dir: &str, module: &str, manifest: Option<&str>) -> (u16, store::tempdir::Dir) {
    let (from, app) = (std::path::Path::new(ROOT).join(dir), store::tempdir::Dir::new());
    // (An example's own, but for its domain: the tests ask for localhost.)
    let own = || std::fs::read_to_string(from.join("combd.toml")).unwrap().replace(&format!("domains = [\"{module}.localhost\"]"), "");
    let toml = manifest.map_or_else(own, String::from);
    std::fs::write(app.0.join("combd.toml"), toml).unwrap();
    if from.join("static").exists() {
        std::fs::create_dir(app.0.join("static")).unwrap();
        std::fs::copy(from.join("static/index.html"), app.0.join("static/index.html")).unwrap();
    }
    std::fs::create_dir(app.0.join("modules")).unwrap();
    let built = std::fs::read_dir(from.join("target/wasm32-unknown-unknown/release")).ok().into_iter().flatten().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm"));
    let wasm = built.unwrap_or_else(|| panic!("build {dir} first: cd {dir} && cargo build --release --target wasm32-unknown-unknown"));
    std::fs::copy(wasm, manifest::module_path(&app.0, module)).unwrap();
    let eng = interp::Interp { max_pages: 16384 };
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    // One loop, so one instance.
    let (port, _, _) = server_app(eng, http::Config { pg, ..cfg(&data.0, 1) }, move |_| a);
    (port, data)
}

fn get(port: u16, path: &str) -> (u16, Value) {
    let (code, body) = http(port, "GET", path, "");
    (code, serde_json::from_str(&body).unwrap_or(json!(body)))
}

fn post(port: u16, path: &str, body: Value) -> (u16, Value) {
    let (code, body) = http(port, "POST", path, &body.to_string());
    (code, serde_json::from_str(&body).unwrap_or(json!(body)))
}

#[test]
fn sdk_websockets() {
    let (port, _data) = app("guest-sdk", "guest", Some(GUEST_SDK));
    let refused = Ws::open(port, "/o/r/no").err().unwrap();
    assert!(refused.starts_with("HTTP/1.1 403") && refused.ends_with("not here"), "{refused}");
    let mut a = Ws::open(port, "/o/r/ws?as=ann").unwrap();
    let hello = a.recv_text();
    assert!(hello.starts_with("welcome ") && hello.ends_with(" at /ws?as=ann, 1 here"), "{hello}");
    let id = hello.split(' ').nth(1).unwrap().to_string();
    let mut b = Ws::open(port, "/o/r/ws").unwrap();
    assert!(b.recv_text().ends_with(" at /ws, 2 here"));
    // Everyone but the sender, who hears how many.
    a.text("hi  there");
    assert_eq!((b.recv_text(), a.recv_text()), (format!("{id}: hi  there"), "sent to 1".into()));
    // Bytes, every value, in and out.
    let bytes: Vec<u8> = (0..=255).collect();
    b.send(2, &bytes);
    let back: Vec<u8> = bytes.iter().rev().copied().collect();
    assert_eq!((a.recv(), b.recv()), ((2, back.clone()), (2, back)));
    // A crash, or a flood that ran out of room, sends nothing.
    a.text("crash");
    a.text("flood");
    a.text("still here");
    assert_eq!((b.recv_text(), a.recv_text()), (format!("{id}: still here"), "sent to 1".into()));
    // A beat, until it's stopped.
    a.text("tick");
    for n in 1..=3 {
        assert_eq!(a.recv_text(), format!("tick {n}"));
        assert_eq!(b.recv_text(), format!("tick {n}"));
    }
    assert_eq!(b.recv_within(200), None, "it stopped at 3");
    // Closed from here, and from there.
    a.text("leave");
    assert_eq!(a.recv(), (8, 4001u16.to_be_bytes().to_vec()));
    b.send(8, &4321u16.to_be_bytes());
    assert!(eventually(3000, || get(port, "/o/r/kv").1 == json!([["closed 4321", 1]])), "{}", get(port, "/o/r/kv").1);
    assert_eq!(post(port, "/o/r/say", json!("anyone?")).1, json!({ "sent": 0 }));
}

/// examples/chat: a room's people, its past, and who's there.
#[test]
fn the_chat_example() {
    let (port, _data) = app("examples/chat", "chat", None);
    assert!(http(port, "GET", "/", "").1.contains("new WebSocket"));
    let recv = |s: &mut Ws| serde_json::from_str::<Value>(&s.recv_text()).unwrap();
    let mut a = Ws::open(port, "/room/tea/ws?name=ann").unwrap();
    assert_eq!((recv(&mut a), recv(&mut a)), (json!({ "type": "past", "messages": [] }), json!({ "type": "here", "n": 1 })));
    a.text("  hello <b>all</b> ");
    let said = recv(&mut a);
    assert_eq!((&said["type"], &said["name"], &said["text"]), (&json!("said"), &json!("ann"), &json!("hello <b>all</b>")));
    // Who comes later sees it.
    let mut b = Ws::open(port, "/room/tea/ws?name=bob%20b").unwrap();
    let past = recv(&mut b);
    assert_eq!((&past["messages"][0]["text"], &past["messages"][0]["name"]), (&said["text"], &said["name"]), "{past}");
    assert_eq!((recv(&mut b), recv(&mut a)), (json!({ "type": "here", "n": 2 }), json!({ "type": "here", "n": 2 })));
    b.text("hi");
    assert_eq!((&recv(&mut a)["name"], &recv(&mut b)["text"]), (&json!("bob b"), &json!("hi")));
    // Another room is another object.
    let mut c = Ws::open(port, "/room/coffee/ws?name=cat").unwrap();
    assert_eq!(recv(&mut c)["messages"], json!([]));
    assert_eq!(recv(&mut c)["n"], 1);
    // Too long, and nobody sees it; no name, and no way in.
    a.text(&"x".repeat(2000));
    assert_eq!(a.recv(), (8, 4000u16.to_be_bytes().to_vec()));
    assert_eq!(recv(&mut b), json!({ "type": "here", "n": 1 }));
    assert!(Ws::open(port, "/room/tea/ws").err().unwrap().starts_with("HTTP/1.1 400"));
}
