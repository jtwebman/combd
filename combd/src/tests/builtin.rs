//! Objects combd ships (`builtin.rs`): a kind made up for these tests, from
//! its manifest to its answers, through a real node.

use super::sdk::{app, get, post, GUEST_SDK};
use super::*;
use crate::builtin::{Ask, Kind};
use serde_json::{json, Value};

/// It adds `step` to a count, and an alarm doubles it.
pub const TALLY: Kind = Kind { name: "combd:test-tally", settings: "step = { type = \"int\", min = 1, max = 99, default = 1 }", config, check, run };

fn config(_: &std::path::Path, name: &str, p: &manifest::Process) -> Result<(Vec<u8>, u32), String> {
    let step = p.settings["step"].as_u64().unwrap();
    if step == 98 { Err("98 can't be made".into()) } else { Ok((format!("{name} {step}").into_bytes(), step as u32)) }
}

/// How often `check` was asked of the config `once 7`.
static ASKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn check(config: &[u8]) -> Result<(), String> {
    if config == b"once 7" {
        ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if config.ends_with(b" 99") { Err("99 would never run".into()) } else { Ok(()) }
}

fn run(st: &mut host::HostState, config: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    let config = String::from_utf8_lossy(config).into_owned();
    let (name, step) = config.split_once(' ').ok_or("bad config")?;
    let body = String::from_utf8_lossy(ask.body);
    let db = st.db.clone().ok_or("no storage")?;
    let (n, unsent) = db.lock().unwrap().hosted_write(|c| {
        c.execute_batch("CREATE TABLE IF NOT EXISTS _combd_tally (n INTEGER NOT NULL, unsent TEXT); INSERT INTO _combd_tally SELECT 0, NULL WHERE NOT EXISTS (SELECT 1 FROM _combd_tally)")?;
        match (ask.method, ask.path) {
            ("POST", "/add") => c.execute("UPDATE _combd_tally SET n = n + ?", [step.parse::<i64>().unwrap()])?,
            ("ALARM", _) => c.execute("UPDATE _combd_tally SET n = n * 2", [])?,
            ("UNSENT", id) => c.execute("UPDATE _combd_tally SET unsent = ?", [format!("{id} {body}")])?,
            _ => 0,
        };
        c.query_row("SELECT n, unsent FROM _combd_tally", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))
    }).map_err(|e| e.to_string())?;
    match ask.path {
        "/double" => st.set_alarm(Some(host::now_ms() + 50))?,
        "/send" => {
            st.send_durable(ask.body)?.ok_or("too many wait")?;
        }
        "/crash" => {
            st.send_durable(br#"{"to":"worker","path":"/told"}"#)?;
            return Err("as it was told to".into());
        }
        _ => {}
    }
    let waiting = db.lock().unwrap().job_next().is_some();
    Ok(format!("200 {}", json!({ "name": name, "n": n, "rev": ask.rev, "body": body, "waiting": waiting, "unsent": unsent })).into_bytes())
}

/// guest-sdk's app, with a tally only `worker` may call.
fn manifest(step: &str) -> String {
    format!("{GUEST_SDK}[durable.count]\nmodule = \"combd:test-tally\"\ncallers = [\"worker\"]\n{step}\n")
}

fn call(port: u16, path: &str, body: &str) -> Value {
    let r = post(port, "/call", json!({ "to": "count", "path": path, "body": body })).1;
    serde_json::from_str(r["body"].as_str().unwrap_or("")).unwrap_or(r)
}

#[test]
fn the_module_is_its_text() {
    let here = concat!(env!("CARGO_MANIFEST_DIR"), "/src/builtin/");
    let want = wat::parse_str(std::fs::read_to_string(format!("{here}host.wat")).unwrap()).unwrap();
    if std::env::var("COMBD_WRITE_WASM").is_ok() {
        std::fs::write(format!("{here}host.wasm"), &want).unwrap();
    }
    assert!(std::fs::read(format!("{here}host.wasm")).unwrap() == want, "host.wasm isn't host.wat's: see host.wat");
}

#[test]
fn a_config_goes_in_the_module() {
    let eng = interp::Interp { max_pages: 16384 };
    // Every length's number is as long as another's, up to the most.
    for n in [0, 1, 100, 127, 128, 20_000, (1 << 20) - TALLY.name.len() - 1] {
        let wasm = crate::builtin::module(&TALLY, &vec![b'x'; n]).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert_eq!(wasm, crate::builtin::module(&TALLY, &vec![b'x'; n]).unwrap());
        eng.load(&wasm).and_then(|p| eng.spawn(&p)).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert_eq!(crate::builtin::check(&wasm), Ok(()));
    }
    assert!(crate::builtin::module(&TALLY, &vec![b'x'; 1 << 20]).unwrap_err().contains("at most 1 MB"));
    let bad = crate::builtin::module(&TALLY, b"count 99").unwrap();
    assert!(crate::builtin::check(&bad).unwrap_err().contains("never run"));
    assert!(crate::builtin::check(&bad).is_err(), "every time");
    // One that would run is asked once, whoever deploys after.
    let once = crate::builtin::module(&TALLY, b"once 7").unwrap();
    for _ in 0..3 {
        assert_eq!(crate::builtin::check(&once), Ok(()));
    }
    assert_eq!(ASKED.load(std::sync::atomic::Ordering::Relaxed), 1);
    // Another module is none of ours, and one that says it is and isn't is
    // an error, not a panic.
    assert_eq!(crate::builtin::check(b"\0asm\x01\0\0\0"), Ok(()));
    for i in 0..bad.len() {
        let _ = crate::builtin::check(&bad[..i]);
    }
}

#[test]
fn it_answers_its_callers_and_keeps_its_count() {
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest("step = 5")));
    assert_eq!(call(port, "/add", "a b\nc"), json!({ "name": "count", "n": 5, "rev": 5, "body": "a b\nc", "waiting": false, "unsent": null }));
    // A body and an answer bigger than the memory it starts with.
    let big = "x".repeat(900_000);
    assert_eq!(call(port, "/add", &big)["body"].as_str().map(str::len), Some(big.len()));
    // A crash undoes its request, and the next goes on.
    assert!(call(port, "/crash", "")["error"].as_str().unwrap().contains("as it was told to"));
    assert_eq!(call(port, "/add", "")["n"], 15);
    // Its alarm is an object's.
    call(port, "/double", "");
    assert!(eventually(5000, || call(port, "/", "")["n"] == 30), "{}", call(port, "/", ""));
    // One object: a name for another is a mistake, said.
    let r = post(port, "/call", json!({ "to": "count", "id": "b" })).1;
    assert!(r["error"].as_str().unwrap().contains("leave out \"id\""), "{r}");
    // No route leads to it, and only its callers may call.
    assert_eq!(get(port, "/count").0, 404);
    let (port, _keep) = app("guest-sdk", "guest", Some(&manifest("").replace("callers = [\"worker\"]\n\n", "callers = [\"object\"]\n")));
    let r = call(port, "/add", "");
    assert!(r["error"].as_str().unwrap().contains("denied: worker may not call count"), "{r}");
}

#[test]
fn a_manifest_that_misuses_one_says_so() {
    let d = store::tempdir::Dir::new();
    let load = |p: &str| {
        std::fs::write(d.0.join("combd.toml"), format!("[app]\nname = \"a\"\n[vars]\nBIG = 99\nSTEP = {{ type = \"int\", max = 9, default = 7 }}\n{p}")).unwrap();
        std::fs::create_dir_all(d.0.join("modules")).unwrap();
        std::fs::write(manifest::module_path(&d.0, "m"), b"\0asm\x01\0\0\0").unwrap();
        http::load_app(&interp::Interp { max_pages: 16384 }, &d.0).map(|(a, _)| a)
    };
    let web = "[http.web]\nmodule = \"m\"\nroutes = [\"/\"]\n";
    let one = |more: &str| format!("{web}[durable.t]\nmodule = \"combd:test-tally\"\n{more}\n");
    for (m, why) in [
        (one(""), "durable.t: nothing can reach it"),
        (one("callers = [\"web\"]\nroutes = [\"/t/:id\"]"), "durable.t.routes: combd:test-tally is reached by its callers"),
        (one("callers = [\"web\"]\nfetch = [\"*\"]"), "durable.t.fetch"),
        (one("callers = [\"web\"]\nbatch = 5"), "durable.t.batch: unknown setting"),
        (one("callers = [\"web\"]\nstep = 0"), "durable.t.step: 0 is outside 1 to 99"),
        (one("callers = [\"web\"]\nstep = 98"), "local/a/t: 98 can't be made"),
        (one("callers = [\"web\"]\nstep = \"$BIG\""), "local/a/t: 99 would never run"),
        (format!("{web}[http.t]\nmodule = \"combd:test-tally\"\ncallers = [\"web\"]\n"), "http.t.module \"combd:test-tally\""),
        (format!("{web}[durable.t]\nmodule = \"combd:nope\"\ncallers = [\"web\"]\n"), "durable.t.module \"combd:nope\""),
        (format!("{web}[pool.t]\nmodule = \"combd:test-tally\"\ncallers = [\"web\"]\n"), "pool.t.module \"combd:test-tally\""),
        (format!("{}[http.t]\nmodule = \"m\"\nroutes = [\"/x\"]\n", one("callers = [\"web\"]")), "a name is one process"),
    ] {
        let e = load(&m).err().unwrap_or_else(|| panic!("{m} was taken"));
        assert!(e.contains(why), "want {why:?} in: {e}");
    }
    let a = load(&one("callers = [\"web\"]\nstep = \"$STEP\"\nplacement = \"first\"\nmailbox = 7")).unwrap_or_else(|e| panic!("{e}"));
    let t = a.procs.iter().find(|p| p.name == "t").unwrap();
    assert_eq!((t.durable, t.nearest, t.mailbox, t.builtin), (true, false, 7, Some(7)));
}

/// It sends durable messages, in the transaction of the request that asked:
/// one to a worker, which refuses it once and then takes it; and one nobody
/// takes, which it's told of.
#[test]
fn it_sends_and_hears_what_came_of_it() {
    let m = manifest("").replace("callers = [\"object\"]\nmax_concurrent", "callers = [\"object\", \"count\"]\nmax_concurrent");
    let (port, _keep) = app("guest-sdk", "guest", Some(&m));
    // A request that fails sends nothing.
    call(port, "/crash", "");
    assert_eq!(call(port, "/", "")["waiting"], false);
    assert_eq!(call(port, "/send", r#"{"to":"worker","path":"/told"}"#)["waiting"], true);
    assert!(eventually(20_000, || call(port, "/", "")["waiting"] == false), "{}", call(port, "/", ""));
    assert_eq!(get(port, "/o/told/kv").1, json!([["Some(1)", 2]]), "the same message, twice");
    call(port, "/send", r#"{"to":"nobody","path":"/n","max_retries":0}"#);
    assert!(eventually(20_000, || call(port, "/", "")["unsent"].is_string()));
    let unsent = call(port, "/", "")["unsent"].as_str().unwrap().to_string();
    assert!(unsent.starts_with("/2 {") && unsent.contains("may not call nobody"), "{unsent}");
}

/// A new version's config is a new module: the object goes on with it, and
/// with its storage.
#[test]
fn a_deploy_brings_its_new_config() {
    let eng = interp::Interp { max_pages: 16384 };
    let d = store::tempdir::Dir::new();
    std::fs::create_dir(d.0.join("modules")).unwrap();
    let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
    std::fs::copy(built, manifest::module_path(&d.0, "guest")).unwrap();
    let version = |step: &str| std::fs::write(d.0.join("combd.toml"), format!("[app]\nname = \"a\"\n[http.worker]\nmodule = \"guest\"\nroutes = [\"/call\"]\n[durable.count]\nmodule = \"combd:test-tally\"\ncallers = [\"worker\"]\n{step}\n")).unwrap();
    version("step = 1");
    let (a, _) = http::load_app(&eng, &d.0).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(a.proc_of(&format!("local/a/count/{}", crate::builtin::ID)).map(|p| p.name.as_str()), Some("count"));
    let live = Arc::new(http::Live::new(a));
    let data = store::tempdir::Dir::new();
    let (port, l) = (free_ports(1)[0], live.clone());
    let c = cfg(&data.0, 1);
    std::thread::spawn(move || http::serve_live(&interp::Interp { max_pages: 16384 }, &l, port, c));
    assert!(eventually(2000, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
    assert_eq!(call(port, "/add", "")["n"], 1);
    version("step = 10");
    http::deploy_dir(&eng, &live, "local", &d.0).unwrap_or_else(|e| panic!("{e}"));
    assert!(eventually(5000, || call(port, "/", "")["rev"] == 10));
    assert_eq!(call(port, "/add", "")["n"], 11);
    // One that wouldn't run never goes live.
    version("step = 99");
    assert!(http::deploy_dir(&eng, &live, "local", &d.0).unwrap_err().contains("never run"));
    assert_eq!(call(port, "/add", "")["n"], 21);
}
