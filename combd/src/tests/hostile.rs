//! The objects combd ships (`builtin.rs`) get what any app's code sends them.
//! `builtin_fuzz`, in the full `check.sh`: 200,000 requests, right, wrong,
//! and in between, to a queue, a topic, a shared database, and the schedules.

use crate::builtin::{Ask, KINDS};
use crate::host::HostState;
use crate::store::{path_for, tempdir::Dir, Db};
use crate::*;
use serde_json::Value;
use std::sync::{Arc, Mutex};

const APP: &str = r#"
[app]
name = "x"
[modules.m]
engine = "interpreted"
[http.web]
module = "m"
cron = ["* * * * *", "0 3 29 2 *"]
[durable.room]
module = "m"
[durable.mail]
module = "combd:queue"
consumer = "web"
max_batch_size = 3
max_batch_timeout = 0
max_retries = 1
dead_letter_queue = "lost"
[durable.lost]
module = "combd:queue"
consumer = "web"
[durable.news]
module = "combd:topic"
subscribers = ["web", "room", "mail"]
callers = ["web"]
max_batch_size = 2
[durable.live]
module = "combd:topic"
subscribers = ["room"]
callers = ["web"]
keep = false
[durable.main]
module = "combd:sql"
callers = ["web"]
"#;

const BODIES: &[&str] = &[
    r#"{"messages":[{"body":1},{"body":{"a":"b"},"delay_ms":5}]}"#,
    r#"{"messages":[{"body":"x"},{"body":null},{"body":[]}]}"#,
    r#"{"to":"room","id":"a"}"#,
    r#"{"to":"room","id":"b"}"#,
    r#"{"retry":[{"id":1},{"id":2,"delay_ms":9}]}"#,
    r#"{"retry":[1,2,3]}"#,
    r#"{"unsubscribe":true}"#,
    r#"{"batch":[{"q":"INSERT INTO t VALUES (?)","p":[1]},{"q":"SELECT * FROM t LIMIT 9"}]}"#,
    r#"{"batch":[{"q":"COMMIT"},{"q":"DROP TABLE _combd_migrations"},{"q":"PRAGMA user_version = 9"}]}"#,
    "",
];
/// Each takes as long as it's let: now and then.
const BOMBS: &[&str] = &[
    r#"{"batch":[{"q":"WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r) SELECT count(*) FROM r"}]}"#,
    r#"{"batch":[{"q":"SELECT zeroblob(1000000000)","p":[{"b64":"AA=="},-1.5e300,true,18446744073709551615]}]}"#,
];
const PATHS: &[&str] = &["/", "/a/", "/a/subscribers", "/a/subscribers/", "/subscribers", "/1", "/2", "/-1", "/99999999999999999999", "", "//", "/a"];
const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "ALARM", "ANSWERED", "UNSENT", "JOBDONE", ""];

#[test]
#[ignore]
fn builtin_fuzz() {
    let dir = Dir::new();
    std::fs::create_dir_all(dir.0.join("migrations/main")).unwrap();
    std::fs::write(dir.0.join("migrations/main/1_t.sql"), "CREATE TABLE t (a)").unwrap();
    std::fs::create_dir(dir.0.join("modules")).unwrap();
    std::fs::write(manifest::module_path(&dir.0, "m"), b"").unwrap();
    std::fs::write(dir.0.join("combd.toml"), APP).unwrap();
    let m = manifest::load(&dir.0).unwrap().unwrap().resolve(&Default::default()).unwrap();
    let mut objects: Vec<_> = m
        .processes
        .iter()
        .filter_map(|(name, p)| Some((name, KINDS.iter().find(|k| k.name == p.kind)?, p)))
        .map(|(name, kind, p)| {
            let (config, rev) = (kind.config)(&dir.0, name, p).unwrap();
            let st = HostState { db: Some(Arc::new(Mutex::new(Db::open(&path_for(&dir.0, name)).unwrap()))), ..HostState::default() };
            (name.clone(), kind, config, rev, st)
        })
        .collect();
    assert!(objects.len() >= 6, "{}", objects.len());
    let seed = std::env::var("COMBD_FUZZ_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ seed;
    let mut r = move |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n.max(1) as u64) as usize
    };
    // By object, and what was answered.
    let mut seen = std::collections::BTreeMap::<(String, &str), u32>::new();
    let mut ok = 0;
    for i in 0..200_000 {
        let at = r(objects.len());
        let (name, kind, config, rev, st) = &mut objects[at];
        let from = if r(500) == 0 { BOMBS } else { BODIES };
        let mut body = from[r(from.len())].as_bytes().to_vec();
        for _ in 0..r(4) {
            let at = r(body.len());
            match r(4) {
                0 if !body.is_empty() => body[at] = r(256) as u8,
                1 => body.truncate(at),
                2 => body.insert(at, b"\"{}[]:,0-9e\\\0"[r(13)]),
                _ => {}
            }
        }
        let method = METHODS[r(METHODS.len())];
        let mut path = PATHS[r(PATHS.len())].to_string();
        let db = st.db.clone().unwrap();
        db.lock().unwrap().begin().unwrap();
        // How a message it sent went, as the host tells it: mostly one that's
        // on its way, and then it's off the list.
        if ["ANSWERED", "UNSENT"].contains(&method) && r(5) > 0 {
            let db = db.lock().unwrap();
            let id = db.hosted(|c| if c.table_exists(None, "_combd_out")? { c.query_row("SELECT coalesce(min(id), 0) FROM _combd_out", [], |r| r.get::<_, i64>(0)) } else { Ok(0) }).unwrap();
            jobs::settle(&db, &jobs::done(id as u64, 200, ""), 0).unwrap();
            path = format!("/{id}");
        }
        // Each request has its own, as a node gives it.
        st.host_time = Default::default();
        let ask = Ask { method, rev: if r(9) == 0 { r(5) as u32 } else { *rev }, path: &path, body: &body };
        let begun = Instant::now();
        let said = (kind.run)(st, config, &ask);
        let kind_of = match &said {
            Ok(a) if a.starts_with(b"2") => "2xx",
            Ok(_) => "refused",
            Err(e) => {
                if seen.get(&(name.clone(), "crashed")).is_none_or(|n| *n < 3) {
                    eprintln!("{name}: {e}");
                }
                "crashed"
            }
        };
        *seen.entry((name.clone(), kind_of)).or_default() += 1;
        let what = || format!("{i}: {name} {ask:?}: {said:?}");
        assert!(begun.elapsed() < Duration::from_secs(5), "{} took {:?}", what(), begun.elapsed());
        let db = db.lock().unwrap();
        match &said {
            Ok(a) => {
                let (status, body) = std::str::from_utf8(a).unwrap().split_once(' ').unwrap_or_else(|| panic!("{}", what()));
                let status: u16 = status.parse().unwrap();
                assert!((200..600).contains(&status), "{}", what());
                assert!(body.is_empty() || serde_json::from_str::<Value>(body).is_ok(), "{}", what());
                ok += (status < 300) as u32;
                // Still in its transaction: nothing a caller says ends it.
                assert!(db.in_transaction(), "{}", what());
                db.commit().unwrap();
            }
            Err(_) => db.rollback(),
        }
        // The sums they go by are what's there.
        for all in ["_combd_topic", "_combd_queue"] {
            if i % 100 == 0 && db.hosted(|c| c.table_exists(None, all)).unwrap() {
                let n = |q: String| db.hosted(|c| c.query_row(&q, [], |r| r.get::<_, i64>(0))).unwrap();
                assert_eq!(n("SELECT n FROM _combd_sums".into()), n(format!("SELECT count(*) FROM {all}")), "{}", what());
            }
        }
        st.ws_out.clear();
    }
    eprintln!("{seen:?}");
    for (name, ..) in &objects {
        let n = seen.get(&(name.clone(), "2xx")).copied().unwrap_or(0);
        assert!(n > 500, "{name}: only {n} got through");
    }
    // It gets past the door often enough to mean something.
    assert!(ok > 20_000, "{ok}");
    // And a schedule's text, which a deploy brings.
    for _ in 0..1_000_000 {
        let s: String = (0..r(20)).map(|_| b"0123456789*/,- monjafeb"[r(23)] as char).collect();
        if let Ok(c) = cron::Schedule::parse(&s) {
            let from = r(2_000_000_000_000) as i64;
            assert!(c.next(from).is_none_or(|t| t > from && t % 60_000 == 0), "{s:?} after {from}");
        }
    }
}
