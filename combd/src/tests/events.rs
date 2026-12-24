//! Event cells: what a callback asks for outside its tickets.

use super::*;

/// A plain `send` from an event cell goes out, every time: it used to be
/// taken, answered as queued, and dropped; and as it was never cleared
/// either, past 16 MB of them the rest were refused.
#[test]
fn a_plain_send_from_an_event_cell_arrives() {
    let msg = format!(r#"{{"to":"room","id":"a","method":"POST","path":"/incr","body":"{}"}}"#, "x".repeat(900_000));
    let wasm = wat::parse_str(format!(
        r#"(module
        (import "combd" "send" (func $send (param i32 i32) (result i32)))
        (import "combd" "respond" (func $respond (param i64 i32 i32) (result i32)))
        (memory (export "memory") 20)
        (data (i32.const 0) "200 queued500 refused")
        (data (i32.const 65536) "{}")
        (func (export "alloc") (param i32) (result i32) (i32.const 1024))
        (func (export "on_event") (param i64 i32))
        (func (export "on_request") (param $req i64) (param i32 i32)
          (if (call $send (i32.const 65536) (i32.const {}))
            (then (drop (call $respond (local.get $req) (i32.const 0) (i32.const 10))))
            (else (drop (call $respond (local.get $req) (i32.const 10) (i32.const 11)))))))"#,
        msg.replace('"', "\\22"),
        msg.len()
    ))
    .unwrap();
    let eng = interp::Interp { max_pages: 16384 };
    let app = store::tempdir::Dir::new();
    std::fs::write(app.0.join("combd.toml"), "[app]\nname = \"s\"\n[http.main]\nmodule = \"e\"\nroutes = [\"/go\"]\n[durable.room]\nmodule = \"classic\"\nroutes = [\"/room/:id/*\"]\ncallers = [\"main\"]\n").unwrap();
    std::fs::create_dir(app.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&app.0, "e"), wasm).unwrap();
    std::fs::copy(GUEST, manifest::module_path(&app.0, "classic")).unwrap();
    let (a, pg) = http::load_app(&eng, &app.0).unwrap_or_else(|e| panic!("{e}"));
    let dir = store::tempdir::Dir::new();
    let (port, _, _) = server_app(eng, http::Config { pg, ..cfg(&dir.0, 1) }, move |_| a);
    for i in 0..20 {
        assert_eq!(http(port, "POST", "/go", ""), (200, "queued".into()), "send {i}");
    }
    let t = std::time::Instant::now();
    loop {
        let r = http(port, "GET", "/room/a/count", "").1;
        if r == "{\"count\":20}" {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "20 sends, and the room has {r}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
