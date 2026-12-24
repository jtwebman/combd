//! Environments: what could mix one up with another, each shown not to.

use super::*;
use crate::manifest::{load, load_env, EnvValues, Manifest};
use std::collections::BTreeMap;

/// An app with everything an environment might wrongly share.
const SHOP: &str = r#"
[app]
name = "shop"
domains = ["shop.test"]
[vars]
API = { type = "url", default = "https://live.test" }
LEVEL = "info"
"NOTE?" = { type = "string" }
[secrets]
PG = { secret = "pg-url", type = "url" }
[http.api]
module = "ev"
routes = ["/env/*"]
timeout_ms = 1000
max_concurrent = 7
[durable.room]
module = "classic"
routes = ["/room/:id/*"]
[pool.main]
module = "combd:postgres"
url = "$PG"
connection.timeout_ms = 3000
connection.retries = 2
callers = ["api"]
"#;

const STAGING: &str = r#"
[env.staging]
domains = ["staging.test"]
vars = { API = "https://staging.test", LEVEL = "debug" }
"#;

/// An app's folder, with this manifest and the guests' modules.
fn folder(toml: &str) -> store::tempdir::Dir {
    let d = store::tempdir::Dir::new();
    std::fs::create_dir(d.0.join("modules")).unwrap();
    std::fs::copy(GUEST_EV, manifest::module_path(&d.0, "ev")).unwrap();
    std::fs::copy(GUEST, manifest::module_path(&d.0, "classic")).unwrap();
    std::fs::write(d.0.join("combd.toml"), toml).unwrap();
    d
}

fn staging(toml: &str) -> Result<Manifest, String> {
    load_env(&folder(toml).0, Some("staging")).map(Option::unwrap)
}

fn values(vars: &[(&str, &str)], secrets: &[(&str, &str)]) -> EnvValues {
    let s = |l: &[(&str, &str)]| l.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
    EnvValues { vars: s(vars).into_iter().map(|(k, v)| (k, v.into())).collect(), secrets: s(secrets) }
}

/// The default environment is the app as it was: its `[env]` tables change
/// nothing of it, its name (so its keys and object ids) included.
#[test]
fn the_default_environment_is_the_app_as_it_was() {
    let pg = values(&[], &[("pg-url", "postgres://live/x")]);
    let (was, now) = (load(&folder(SHOP).0).unwrap().unwrap(), load(&folder(&format!("{SHOP}{STAGING}")).0).unwrap().unwrap());
    assert_eq!((now.app.as_str(), &now.domains), ("shop", &was.domains));
    assert_eq!(was.resolve(&pg).unwrap(), now.resolve(&pg).unwrap());
    let id = |app: &str| store::path_for(std::path::Path::new("/d"), &format!("acme/{app}/room/r1"));
    assert_eq!(id("shop").parent(), Some(std::path::Path::new("/d/acme/shop")));
    assert_eq!(id("shop@staging").parent(), Some(std::path::Path::new("/d/acme/shop@staging")), "a folder of its own");
    for no in ["shop@", "@staging", "shop@a@b", "shop@../x", "shop@A"] {
        assert_eq!(id(no).parent(), Some(std::path::Path::new("/d")), "{no}: not an app's folder");
    }
}

/// The code and its settings are inherited, and what the environment says
/// is over them, one setting at a time.
#[test]
fn an_environment_changes_only_what_it_says() {
    let m = staging(&format!("{SHOP}{STAGING}[env.staging.http.api]\ntimeout_ms = 5\nroutes = [\"staging.test/env/*\"]\n[env.staging.pool.main]\nmax = 2\nconnection.timeout_ms = 9\n")).unwrap();
    assert_eq!((m.app.as_str(), m.domains.as_slice()), ("shop@staging", &["staging.test".to_string()][..]));
    let r = m.resolve(&values(&[], &[("pg-url", "postgres://staging/x")])).unwrap();
    let api = &r.processes["api"];
    assert_eq!((api.settings["timeout_ms"].as_i64(), api.settings["max_concurrent"].as_i64(), api.routes[0].text.as_str()), (Some(5), Some(7), "staging.test/env/*"));
    let main = &r.processes["main"].settings;
    assert_eq!((main["connection.timeout_ms"].as_i64(), main["connection.retries"].as_i64(), r.pools["main"].settings["max"].as_i64()), (Some(9), Some(2), Some(2)));
    let environ: BTreeMap<_, _> = r.environ.into_iter().collect();
    assert_eq!((environ["API"].as_str(), environ["LEVEL"].as_str(), environ["PG"].as_str()), ("https://staging.test", "debug", "postgres://staging/x"));
    assert!(!environ.contains_key("NOTE"), "an optional var is still optional");
}

/// What points at the outside world must be said again: never the default
/// environment's, silently.
#[test]
fn nothing_of_productions_is_inherited_silently() {
    let bare = "[env.staging]\ndomains = [\"staging.test\"]\n";
    let m = staging(&format!("{SHOP}{bare}")).unwrap();
    let e = m.resolve(&values(&[], &[])).unwrap_err();
    for want in ["API: required, and staging doesn't set it", "[env.staging.vars]", "LEVEL: required", "PG: required, and staging has no secret \"pg-url\"", "combd secret put <org>/shop@staging pg-url"] {
        assert!(e.contains(want), "missing {want:?} in:\n{e}");
    }
    assert!(!e.contains("live.test") && !e.contains("NOTE"), "{e}");
    // `combd vars` is a way to set them too.
    m.resolve(&values(&[("API", "https://s.test"), ("LEVEL", "debug")], &[("pg-url", "postgres://s/x")])).unwrap();
    // A pool's address written out.
    let lit = SHOP.replace("url = \"$PG\"", "url = \"postgres://live/x\"");
    let e = staging(&format!("{lit}{STAGING}")).unwrap_err();
    assert!(e.contains("env.staging: pool.main.url: written out in the app's [pool.main], and not inherited") && !e.contains("live/x"), "{e}");
    let own = staging(&format!("{lit}{STAGING}[env.staging.pool.main]\nurl = \"postgres://staging/x\"\n")).unwrap();
    assert_eq!(own.processes["main"].settings["url"], "postgres://staging/x");
    // The domains, and a route on one of them.
    assert!(staging(&format!("{SHOP}[env.staging]\nvars = {{}}\n")).unwrap_err().contains("env.staging: domains: required"));
    assert!(staging(&format!("{SHOP}[env.staging]\ndomains = []\n")).unwrap_err().contains("env.staging: domains: required"));
    let e = staging(&format!("{}{STAGING}", SHOP.replace("\"/env/*\"", "\"shop.test/env/*\""))).unwrap_err();
    assert!(e.contains("env.staging: route shop.test/env/*: shop.test isn't one of its domains"), "{e}");
}

/// A mistake in any environment is found whichever is deployed.
#[test]
fn mistakes_in_an_environment_are_found() {
    for (extra, want) in [
        ("[env.staging]\ndomains = [\"shop.test\"]\n", "env.staging.domains: shop.test is the default environment's"),
        (&format!("{STAGING}[env.qa]\ndomains = [\"staging.test\"]\n"), "staging.test is env.qa's"),
        ("[env.\"a@b\"]\ndomains = [\"b.test\"]\n", "env.a@b: \"a@b\": name it with"),
        ("[env.\"\"]\ndomains = [\"b.test\"]\n", "name it with"),
        (&format!("[env.{}]\ndomains = [\"b.test\"]\n", "e".repeat(33)), "at most 32"),
        ("[env]\nstaging = 1\n", "env.staging: want a table"),
        ("[env.staging]\ndomains = [\"b.test\"]\nvars = { APPI = \"x\" }\n", "env.staging: vars.APPI: not declared"),
        ("[env.staging]\ndomains = [\"b.test\"]\nvars = { API = \"nope\" }\n", "env.staging: vars.API:"),
        ("[env.staging]\ndomains = [\"b.test\"]\nsecrets = { PG = \"other\" }\n", "env.staging: secrets: an environment has the app's"),
        ("[env.staging]\ndomains = [\"b.test\"]\nname = \"blog\"\n", "env.staging: name: not something"),
        ("[env.staging]\ndomains = [\"b.test\"]\n[env.staging.http.apo]\ntimeout_ms = 1\n", "env.staging: http.apo: want a table that changes"),
        ("[env.staging]\ndomains = [\"b.test\"]\n[env.staging.http.api]\ntimeout_ms = 0\n", "env.staging: http.api.timeout_ms: 0 is outside"),
        ("[env.staging]\ndomains = [\"b.test\"]\n[env.staging.env.x]\n", "env.staging: env: not something"),
    ] {
        let e = load(&folder(&format!("{SHOP}{extra}")).0).expect_err(want);
        assert!(e.contains(want), "missing {want:?} in:\n{e}");
    }
    // The app can't take an environment's name.
    assert!(load(&folder(&SHOP.replace("\"shop\"", "\"shop@staging\"")).0).unwrap_err().contains("app.name"));
    // The app's own mistakes are said once, not once per environment.
    let e = load(&folder(&format!("{}{STAGING}", SHOP.replace("timeout_ms = 1000", "timeout_ms = 0"))).0).unwrap_err();
    assert_eq!(e.matches("http.api.timeout_ms").count(), 1, "{e}");
    let many: String = (0..65).map(|i| format!("[env.e{i}]\ndomains = [\"e{i}.test\"]\n")).collect();
    assert!(load(&folder(&format!("{SHOP}{many}")).0).unwrap_err().contains("65 environments: at most 64"));
}

/// A misspelled one is an error that says what there is, never the default.
#[test]
fn a_misspelled_environment_is_an_error() {
    let e = load_env(&folder(&format!("{SHOP}{STAGING}")).0, Some("stagin")).unwrap_err();
    assert!(e.contains("no environment \"stagin\" (it has staging)"), "{e}");
    assert!(load_env(&folder(SHOP).0, Some("staging")).unwrap_err().contains("it has none"));
    let ok = |a: &[&'static str]| take_env(a).map(|(w, e)| (w.join(" "), e));
    assert_eq!(ok(&["deploy", ".", "acme", "url", "--env", "staging"]), Ok(("deploy . acme url".into(), Some("staging"))));
    assert_eq!(ok(&["vars", "--env=staging", "acme/shop", "url", "A=--env"]), Ok(("vars acme/shop url A=--env".into(), Some("staging"))));
    assert_eq!(ok(&["deploy", ".", "acme", "url"]), Ok(("deploy . acme url".into(), None)));
    // `--env $ENV` with no ENV must not be a deploy to production.
    for bad in [&["deploy", ".", "acme", "url", "--env"][..], &["deploy", "--env", "https://n:1", ".", "acme"], &["deploy", ".", "acme", "url", "--env="], &["deploy", ".", "acme", "url", "--env", ""], &["deploy", "--env", "a", "--env", "b"], &["remove", "acme/shop", "url", "--env", "a@b"]] {
        assert!(take_env(bad).is_err(), "{bad:?}");
    }
    assert_eq!(ok(&["density-app", "--env", "x"]), Ok(("density-app --env x".into(), None)), "other commands' words are theirs");
}

/// On one node: each environment has its own objects and pools, and an
/// object whose app isn't there is never run by another app's code (an
/// alarm of staging's, due after staging was taken down).
#[test]
fn an_object_never_runs_as_another_app() {
    let eng = interp::Interp { max_pages: 16384 };
    let shop = folder(&format!("{SHOP}{STAGING}").replace("[http.api]", "[durable.aaa]\nmodule = \"classic\"\nroutes = [\"/aaa/:id/*\"]\n[http.api]"));
    let vals = values(&[], &[("pg-url", "postgres://h/x")]);
    let (live_m, stg_m) = (load(&shop.0).unwrap().unwrap(), load_env(&shop.0, Some("staging")).unwrap().unwrap());
    let (live_r, stg_r) = (live_m.resolve(&vals).unwrap(), stg_m.resolve(&vals).unwrap());
    let a = app::AppDir { org: "acme", dir: &shop.0, resolved: &live_r, app: &live_m.app, domains: &live_m.domains };
    let b = app::AppDir { org: "acme", dir: &shop.0, resolved: &stg_r, app: &stg_m.app, domains: &stg_m.domains };
    let both = app::App::from_apps(&[a, b]).unwrap();
    assert_eq!(both.pools().iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["acme/shop/main", "acme/shop@staging/main"]);
    let gone = both.with_apps(&[], &[("acme".into(), "shop@staging".into())]).unwrap();
    assert!(gone.object_proc("acme/shop/room/r").is_some() && gone.object_proc("acme/shop@staging/room/r").is_none());
    let dir = store::tempdir::Dir::new();
    let live = Arc::new(http::Live::new(both));
    let port = free_ports(1)[0];
    let (l, c) = (live.clone(), cfg(&dir.0, 1));
    std::thread::spawn(move || http::serve_live(&eng, &l, port, c));
    assert!(eventually(10_000, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
    for want in 1..=2 {
        assert_eq!(http_to(port, "staging.test", "POST", "/room/r/incr", "").1, format!("{{\"count\":{want}}}"));
    }
    assert_eq!(http_to(port, "shop.test", "POST", "/room/r/incr", "").1, "{\"count\":1}", "the same id, another object");
    assert_eq!(http_to(port, "staging.test", "GET", "/env/COMBD_APP", "").1, "{\"value\":\"shop@staging\"}");
    assert_eq!(http_to(port, "staging.test", "POST", "/room/r/alarm", "1500").0, 200);
    live.swap(gone);
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(http_to(port, "staging.test", "GET", "/room/r/alarms", "").0, 404, "taken down");
    // Its own data says no handler ran while it was gone.
    let db = rusqlite::Connection::open(store::path_for(&dir.0.join("objects"), "acme/shop@staging/room/r")).or_else(|_| rusqlite::Connection::open(store::path_for(&dir.0, "acme/shop@staging/room/r"))).unwrap();
    let fired: i64 = db.query_row("SELECT count(*) FROM kv WHERE k = 'alarms' AND v > 0", [], |r| r.get(0)).unwrap();
    assert_eq!(fired, 0, "another app's code ran on staging's object");
}

/// The whole of it on two nodes, through the admin API: two environments
/// deployed, set, rolled back, and removed, each without the other.
#[test]
fn environments_are_apart_across_a_fleet() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    let bucket = s3::S3 { bucket: ready_bucket(&base), ..base.clone() };
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let (all, l1) = admin::new_token(&["acme/*:*"]);
    let (prod, l2) = admin::new_token(&["acme/shop:*"]);
    let (stag, l3) = admin::new_token(&["acme/shop@staging:*"]);
    let lines = format!("{l1}\n{l2}\n{l3}");
    let (admin_port, ports) = (free_ports(1)[0], free_ports(2));
    let master = dir.0.join("master.key");
    secrets::new_master(&master).unwrap();
    for n in 0..2u32 {
        let fc = fleet::FleetCfg { node: n, lease_ms: LEASE_MS, replicas: 1, s3: bucket.clone(), peers: peers.clone(), wire_port: wports[n as usize], wire_certs: None, insecure: true, upload_ms: 0, upload_bytes: 1 << 20, read_lease: true, regions: HashMap::new(), place_ms: 0, areas: HashMap::new() };
        let c = http::Config { fleet: Some(fc), master_key: Some(master.clone()), ..cfg(&dir.0.join(format!("d{n}")), 2) };
        let admin = (n == 0).then(|| admin::AdminCfg { port: admin_port, public: false, tls: None, tokens: admin::parse_tokens(&lines).unwrap(), builders: vec![] });
        let port = ports[n as usize];
        std::thread::spawn(move || http::serve_fleet_apps(&interp::Interp { max_pages: 16384 }, port, c, admin).unwrap());
    }
    let url = format!("http://127.0.0.1:{admin_port}");
    for p in [admin_port, ports[0], ports[1]] {
        assert!(eventually(20_000, || std::net::TcpStream::connect(("127.0.0.1", p)).is_ok()));
    }
    let api = |t: &str, method: &str, path: &str, body: &[u8]| admin::request(&url, None, t, method, &format!("/v1/apps/acme/{path}"), body).unwrap();
    let err = |r: (u16, serde_json::Value)| r.1["error"].as_str().unwrap_or_else(|| panic!("no error: {r:?}")).to_string();
    let everywhere = |h: &str, path: &str, want: &str| {
        for &p in &ports {
            assert!(eventually(10_000, || http_to(p, h, "GET", path, "").1 == want), "{h}{path}: {:?}, want {want}", http_to(p, h, "GET", path, ""));
        }
    };
    let toml = |note: &str| {
        let t = "[app]\nname = \"shop\"\ndomains = [\"shop.test\"]\n[vars]\nV = \"live\"\nNOTE = \"n\"\n[secrets]\nK = \"api-key\"\n[http.api]\nmodule = \"ev\"\nroutes = [\"/env/*\"]\n[durable.room]\nmodule = \"classic\"\nroutes = [\"/room/:id/*\"]\n";
        format!("{t}[env.staging]\ndomains = [\"staging.test\"]\nvars = {{ V = \"staging\", NOTE = \"{note}\" }}\n")
    };
    let (one, two) = (deploy::bundle(&folder(&toml("one")).0).unwrap(), deploy::bundle(&folder(&toml("two")).0).unwrap());
    // Production's secret is there; staging doesn't get it, and says so.
    assert_eq!(api(&prod, "PUT", "shop/secrets/api-key", b"live-hunter2").0, 200);
    let e = err(api(&stag, "PUT", "shop@staging", &one));
    assert!(e.contains("K: required, and staging has no secret \"api-key\"") && !e.contains("hunter2"), "{e}");
    assert_eq!(api(&all, "GET", "shop@staging", b"").1["version"], serde_json::Value::Null);
    // Staging alone: production isn't live for it.
    assert_eq!(api(&stag, "PUT", "shop@staging/secrets/api-key", b"stag-hunter2").0, 200);
    let v1 = api(&stag, "PUT", "shop@staging", &one);
    assert_eq!(v1.0, 200, "{}", v1.1);
    everywhere("staging.test", "/env/K", "{\"value\":\"stag-hunter2\"}");
    assert_eq!(api(&all, "GET", "shop", b"").1["version"], serde_json::Value::Null);
    assert_eq!(http_to(ports[0], "shop.test", "GET", "/env/V", "").0, 404);
    // Both, from one bundle.
    assert_eq!(api(&prod, "PUT", "shop", &one).0, 200);
    everywhere("shop.test", "/env/K", "{\"value\":\"live-hunter2\"}");
    everywhere("shop.test", "/env/V", "{\"value\":\"live\"}");
    everywhere("staging.test", "/env/V", "{\"value\":\"staging\"}");
    // The same object id, an object each.
    for (i, &p) in ports.iter().enumerate() {
        assert_eq!(http_to(p, "staging.test", "POST", "/room/r/incr", "").1, format!("{{\"count\":{}}}", i + 1));
    }
    everywhere("shop.test", "/room/r/count", "{\"count\":0}");
    // A token for one can do nothing to the other.
    for (t, other) in [(&prod, "shop@staging"), (&stag, "shop")] {
        for (m, path) in [("GET", ""), ("PUT", ""), ("DELETE", ""), ("POST", "/rollback"), ("PUT", "/vars"), ("PUT", "/secrets/api-key"), ("DELETE", "/secrets/api-key")] {
            assert_eq!(api(t, m, &format!("{other}{path}"), b"{}").0, 403, "{m} {other}{path}");
        }
    }
    // A var set in one, a version deployed to one: the other stays.
    assert_eq!(api(&stag, "PUT", "shop@staging/vars", br#"{"V": "changed"}"#).0, 200);
    everywhere("staging.test", "/env/V", "{\"value\":\"changed\"}");
    let v2 = api(&stag, "PUT", "shop@staging", &two).1["version"].clone();
    everywhere("staging.test", "/env/NOTE", "{\"value\":\"two\"}");
    everywhere("shop.test", "/env/V", "{\"value\":\"live\"}");
    assert_eq!(api(&prod, "GET", "shop", b"").1["version"], v1.1["version"]);
    // Rollback is among an environment's own versions.
    let to = |v: &serde_json::Value| serde_json::json!({ "version": v }).to_string();
    assert!(err(api(&prod, "POST", "shop/rollback", to(&v2).as_bytes())).contains("no version"), "production never had it");
    assert_eq!(api(&stag, "POST", "shop@staging/rollback", to(&v1.1["version"]).as_bytes()).0, 200);
    everywhere("staging.test", "/env/NOTE", "{\"value\":\"one\"}");
    // Names that aren't one, and environments that aren't there.
    let e = err(api(&all, "PUT", "shop@stagin", &one));
    assert!(e.contains("no environment \"stagin\" (it has staging)"), "{e}");
    assert!(err(api(&all, "PUT", "blog@staging", &one)).contains("its manifest says it's \"shop@staging\""));
    for bad in ["shop@", "@staging", "shop@a@b", "shop%40staging", "shop@staging%23key"] {
        for (m, path, body) in [("PUT", "", &one[..]), ("PUT", "/vars", b"{}"), ("PUT", "/secrets/api-key", b"x"), ("DELETE", "", b"")] {
            assert!(err(api(&all, m, &format!("{bad}{path}"), body)).contains("lowercase letters"), "{m} {bad}{path}");
        }
    }
    // Another app can't take an environment's domain.
    let thief = deploy::bundle(&folder("[app]\nname = \"thief\"\ndomains = [\"staging.test\"]\n[http.api]\nmodule = \"ev\"\nroutes = [\"/*\"]\n").0).unwrap();
    assert!(err(api(&all, "PUT", "thief", &thief)).contains("domain staging.test is already acme/shop@staging's"));
    // Taken down, and back with what it had. Production never noticed.
    assert_eq!(api(&stag, "DELETE", "shop@staging", b"").0, 200);
    for &p in &ports {
        assert!(eventually(10_000, || http_to(p, "staging.test", "GET", "/env/V", "").0 == 404));
    }
    everywhere("shop.test", "/env/K", "{\"value\":\"live-hunter2\"}");
    assert_eq!(api(&stag, "PUT", "shop@staging", &one).0, 200);
    everywhere("staging.test", "/room/r/count", "{\"count\":2}");
    everywhere("shop.test", "/room/r/count", "{\"count\":0}");
    // In the bucket: a folder each, production's as ever, no secret shown.
    let keys = bucket.list("").unwrap();
    let v = v1.1["version"].as_str().unwrap();
    for app in ["shop", "shop@staging"] {
        assert!(keys.contains(&format!("apps/acme/{app}/versions/{v}")), "{app}");
    }
    for k in keys {
        // (Gone since it was listed: the catalog's log is trimmed, and so on.)
        let Some((b, _)) = bucket.get(&k).unwrap() else { continue };
        assert!(!b.windows(7).any(|w| w == b"hunter2"), "{k}");
    }
}
