//! Private CAs, through a real node: what one app trusts is nobody else's.

use super::*;
use serde_json::{json, Value};

/// Two apps ask the same server, and a sidecar at the same place. Each is
/// answered only by its own CA, and only in the process that names it.
#[test]
fn an_apps_ca_is_its_own() {
    use tls::test_ca::Ca;
    let (ours, theirs) = (Ca::new(), Ca::new());
    let at = ours.serve("localhost", false, |s| {
        let _ = s.read(&mut [0u8; 4096]);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi");
    });
    let root = store::tempdir::Dir::new();
    let wasm = concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release/combd_guest_sdk.wasm");
    let mut dirs = vec![];
    for (org, app, ca) in [("acme", "shop", &ours), ("blog", "news", &theirs)] {
        let d = root.0.join(org).join(app);
        std::fs::create_dir_all(d.join("modules")).unwrap();
        let toml = format!(
            "[app]\nname = \"{app}\"\ndomains = [\"{app}.test\"]\n[secrets]\nCA = {{ secret = \"ca\", type = \"certificate\" }}\n\
             [http.worker]\nmodule = \"guest\"\nroutes = [\"/fetch/*\"]\nfetch = [\"127.0.0.0/8\", {{ host = \"localhost:{at}\", ca = \"$CA\" }}, {{ host = \"sidecar:rec\", ca = \"$CA\" }}]\n\
             [durable.object]\nmodule = \"guest\"\nroutes = [\"/o/:id/*\"]\nfetch = [\"127.0.0.0/8\", \"localhost:{at}\", \"sidecar:rec\"]\n"
        );
        std::fs::write(d.join("combd.toml"), toml).unwrap();
        std::fs::write(d.join("combd.dev.toml"), format!("[secrets]\nca = \"\"\"\n{}\"\"\"\n", ca.pem())).unwrap();
        std::fs::copy(wasm, manifest::module_path(&d, "guest")).unwrap();
        dirs.push((org.to_string(), d));
    }
    let eng = interp::Interp { max_pages: 16384 };
    let (a, _) = http::load_apps(&eng, &dirs).unwrap_or_else(|e| panic!("{e}"));
    let data = store::tempdir::Dir::new();
    let fetch = Arc::new(fetch::Fetcher::new("127.0.0.0/8", Default::default()).sidecars(&format!("rec=https://localhost:{at} *")));
    let (port, _x, _y) = server_app(eng, http::Config { fetch, ..cfg(&data.0, 1) }, move |_| a);
    let ask = |host: &str, path: &str, v: Value| -> Value {
        let mut v = v;
        v.as_object_mut().unwrap().extend(json!({ "method": "GET", "whole": true }).as_object().unwrap().clone());
        let (_, body) = http_to(port, host, "POST", path, &v.to_string());
        serde_json::from_str(&body).unwrap_or(json!(body))
    };
    let (host, rec) = (json!({ "url": format!("https://localhost:{at}/") }), json!({ "url": "/", "sidecar": "rec" }));
    // Twice round, so whoever was let in first leaves nothing for the rest.
    for _ in 0..2 {
        for to in [&host, &rec] {
            let r = ask("shop.test", "/fetch/1", to.clone());
            assert_eq!(r["status"], 200, "{to}: {r}");
            for (who, path) in [("shop.test", "/o/1/fetch"), ("news.test", "/fetch/1"), ("news.test", "/o/1/fetch")] {
                let r = ask(who, path, to.clone());
                assert!(r["kind"] == "Failed" && r["error"].as_str().unwrap().contains("TLS") && r["sent"] != true, "{who}{path} {to}: {r}");
            }
        }
        let r = ask("news.test", "/fetch/1", rec.clone());
        assert!(!r.to_string().contains("localhost"), "a sidecar's address is the owner's: {r}");
    }
}
