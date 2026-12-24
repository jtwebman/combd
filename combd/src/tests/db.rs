//! Shared databases (`db.rs`), through a real node, with combd-sdk's `db`
//! (guest-sdk's `/db`: a worker's, async, and an object's, sync).

use super::sdk::post;
use super::*;
use serde_json::{json, Value};

const EV: fn() -> interp::Interp = || interp::Interp { max_pages: 16384 };
const USERS: &str = "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);\n-- Two in one file; and no semicolon at the end.\nINSERT INTO users VALUES (1, 'ann')";
const MANIFEST: &str = r#"
[app]
name = "a"
[http.worker]
module = "guest"
routes = ["/db", "/call"]
[http.stranger]
module = "guest"
routes = ["/hits"]
callers = ["worker"]
[durable.object]
module = "guest"
routes = ["/o/:id/*"]
[durable.main]
module = "combd:sql"
callers = ["worker", "object"]
"#;

/// An app's folder, and what a node serves of it.
struct Folder(store::tempdir::Dir);

impl Folder {
    fn new(migrations: &[(&str, &str)]) -> Folder {
        let f = Folder(store::tempdir::Dir::new());
        std::fs::create_dir(f.0 .0.join("modules")).unwrap();
        let built = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../guest-sdk/target/wasm32-unknown-unknown/release")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "wasm")).unwrap();
        std::fs::copy(built, manifest::module_path(&f.0 .0, "guest")).unwrap();
        f.manifest(MANIFEST);
        f.migrations(migrations);
        f
    }
    fn manifest(&self, m: &str) {
        std::fs::write(self.0 .0.join("combd.toml"), m).unwrap();
    }
    /// These, and no others.
    fn migrations(&self, all: &[(&str, &str)]) {
        let d = self.0 .0.join("migrations/main");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (name, sql) in all {
            std::fs::write(d.join(name), sql).unwrap();
        }
    }
    fn load(&self) -> Result<app::App, String> {
        http::load_app(&EV(), &self.0 .0).map(|(a, _)| a)
    }
    fn node(&self, c: http::Config) -> Node {
        let live = Arc::new(http::Live::new(self.load().unwrap_or_else(|e| panic!("{e}"))));
        let (port, l, stop) = (free_ports(1)[0], live.clone(), c.stop.clone());
        let t = std::thread::spawn(move || http::serve_live(&EV(), &l, port, c));
        assert!(eventually(5000, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
        Node { port, live, stop, t }
    }
}

struct Node {
    port: u16,
    live: Arc<http::Live>,
    stop: Arc<AtomicBool>,
    t: std::thread::JoinHandle<()>,
}

impl Node {
    fn deploy(&self, f: &Folder) -> Result<(), String> {
        http::deploy_dir(&EV(), &self.live, "local", &f.0 .0)
    }
    /// A batch, from the worker: each statement's rows, or `{error, sent}`.
    fn batch(&self, all: Value) -> Value {
        post(self.port, "/db", json!({ "db": "main", "batch": all })).1
    }
    fn q(&self, sql: &str) -> Value {
        self.batch(json!([[sql]]))
    }
    /// Its error, which says that nothing was done.
    fn fails(&self, all: Value) -> String {
        let r = self.batch(all);
        assert_eq!(r["sent"], false, "{r}");
        r["error"].as_str().unwrap().to_string()
    }
}

fn node(migrations: &[(&str, &str)]) -> (Node, Folder, store::tempdir::Dir) {
    let (f, data) = (Folder::new(migrations), store::tempdir::Dir::new());
    (f.node(cfg(&data.0, 1)), f, data)
}

const NAMES: &str = "SELECT name FROM users ORDER BY id";

/// Any of the app's processes that may call it sees the same tables; no
/// other does, and no route leads there.
#[test]
fn an_app_shares_a_database() {
    let (n, f, _data) = node(&[("0001_users.sql", USERS)]);
    assert_eq!(n.q(NAMES), json!([[["ann"]]]));
    let r = post(n.port, "/o/x/db", json!({ "db": "main", "batch": [["INSERT INTO users (name) VALUES (?) RETURNING id", "bob"]] }));
    assert_eq!(r, (200, json!([[[2]]])));
    assert_eq!(n.q(NAMES), json!([[["ann"], ["bob"]]]));
    assert_eq!(http(n.port, "GET", "/main", "").0, 404);
    f.manifest(&MANIFEST.replace("callers = [\"worker\", \"object\"]", "callers = [\"object\"]"));
    n.deploy(&f).unwrap();
    assert!(eventually(5000, || n.q(NAMES)["error"].is_string()));
    assert!(n.fails(json!([[NAMES]])).contains("denied: worker may not call main"));
}

#[test]
fn values_come_back_as_they_went() {
    let (n, _f, _data) = node(&[("1_t.sql", "CREATE TABLE t (v)")]);
    let big = "x".repeat(200_000);
    for v in [json!(null), json!(0), json!((1i64 << 53) + 1), json!(i64::MAX), json!(i64::MIN), json!(1.5), json!(2.0), json!(1e300), json!(""), json!("a\"\\\n\u{0}\u{1F980}"), json!(big), json!({ "b64": "" }), json!({ "b64": "AP+A" })] {
        let r = n.batch(json!([["DELETE FROM t"], ["INSERT INTO t VALUES (?)", v], ["SELECT v, ?1 FROM t", v]]));
        assert_eq!(r[2], json!([[v, v]]));
    }
    assert_eq!(n.q("SELECT x'00ff', typeof(x'00')"), json!([[[{ "b64": "AP8=" }, "blob"]]]));
    // (A boolean is a number to SQLite.)
    assert_eq!(n.batch(json!([["SELECT ?, ?", true, false]])), json!([[[1, 0]]]));
    // One SQLite can't keep is refused, not kept as another.
    assert!(n.fails(json!([["SELECT ?", u64::MAX]])).contains("send it as text"));
    for bad in [json!([1]), json!({ "a": 1 }), json!({ "b64": 1 }), json!({ "b64": "?" })] {
        n.fails(json!([["SELECT ?", bad]]));
    }
    n.fails(json!([["SELECT ?, ?", 1]]));
    n.fails(json!([["SELECT ?", 1, 2]]));
}

#[test]
fn a_batch_is_all_or_nothing() {
    let (n, _f, _data) = node(&[("0001_users.sql", USERS)]);
    let e = n.fails(json!([["INSERT INTO users (name) VALUES ('bob')"], ["INSERT INTO users (name) VALUES ('ann')"], ["SELECT 1"]]));
    assert!(e.starts_with("statement 2: UNIQUE constraint failed"), "{e}");
    assert_eq!(n.q(NAMES), json!([[["ann"]]]));
    // Each sees what those before it did.
    assert_eq!(n.batch(json!([["INSERT INTO users (name) VALUES ('bob')"], ["SELECT count(*) FROM users"]])), json!([[], [[2]]]));
    // A write that's stopped takes SQLite's whole transaction with it. The
    // database, its migrations too, goes on.
    let e = n.fails(json!([["INSERT INTO users (name) VALUES ('eve')"], ["INSERT INTO users (name) WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT 'n' || x FROM c"]]));
    assert!(e.starts_with("statement 2: "), "{e}");
    assert_eq!(n.q(NAMES), json!([[["ann"], ["bob"]]]));
    assert_eq!(n.batch(json!([["INSERT INTO users (name) VALUES ('cat')"], [NAMES]]))[1], json!([["ann"], ["bob"], ["cat"]]));
}

/// The first request ever, with a batch that's stopped: the migrations go
/// with SQLite's transaction, and are applied again.
#[test]
fn a_first_batch_that_is_stopped_loses_no_migration() {
    let (n, _f, _data) = node(&[("0001_users.sql", USERS)]);
    n.fails(json!([["INSERT INTO users (name) WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT 'n' || x FROM c"]]));
    assert_eq!(n.q(NAMES), json!([[["ann"]]]));
}

#[test]
fn what_a_request_may_cost_is_capped() {
    let (n, _f, _data) = node(&[("1_t.sql", "CREATE TABLE t (v); INSERT INTO t VALUES (1)")]);
    let many = |k: usize| Value::Array(vec![json!(["SELECT 1"]); k]);
    assert_eq!(n.batch(many(1000)).as_array().map(Vec::len), Some(1000));
    assert!(n.fails(many(1001)).contains("a batch is 1 to 1000"));
    assert!(n.fails(json!([])).contains("a batch is 1 to 1000"));
    assert!(n.fails(json!([["SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c)"]])).contains("interrupted"));
    // Rows, in all of a batch together: each of these is within it alone.
    let half = "SELECT printf('%.*c', 1000000, 'x') UNION ALL SELECT printf('%.*c', 1000000, 'y') UNION ALL SELECT printf('%.*c', 1000000, 'z')";
    assert_eq!(n.q(half)[0].as_array().map(Vec::len), Some(3));
    assert!(n.fails(json!([[half], [half]])).contains("statement 2: result too large"));
    // What's asked: the SDK says so, before the host would crash the cell.
    // (Quotes, which double twice on the way: it's under the edge's own cap.)
    assert!(n.fails(json!([["SELECT ?", "\"".repeat(300_000)]])).contains("at most 1 MB"));
    // One that isn't the SDK's.
    for body in ["", "[]", "{\"batch\":1}", "{\"batch\":[1]}", "{\"batch\":[{\"q\":1}]}", "{\"batch\":[{\"q\":\"SELECT 1\",\"p\":{}}]}"] {
        let r = post(n.port, "/call", json!({ "to": "main", "body": body })).1;
        assert_eq!(r["status"], 400, "{body}: {r}");
    }
    assert_eq!(n.q("SELECT v FROM t"), json!([[[1]]]));
}

/// The transaction, combd's own tables, and the node's files are out of its
/// reach, in a query and in a migration.
#[test]
fn sql_stays_in_its_database() {
    let (n, f, data) = node(&[("0001_users.sql", USERS)]);
    n.q(NAMES);
    let out = data.0.join("out.sqlite");
    let attach = format!("ATTACH '{}' AS x", out.display());
    let vacuum = format!("VACUUM INTO '{}'", out.display());
    for sql in ["SELECT * FROM _combd_migrations", "DELETE FROM _combd_migrations", "DROP TABLE _COMBD_migrations", "INSERT INTO _combd_alarm VALUES (1, 1)", "CREATE TABLE _combd_x (a)", "PRAGMA user_version = 7", "PRAGMA writable_schema = 1", "BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT a", "RELEASE combd", "ROLLBACK TO combd", "SELECT load_extension('x')", &attach, &vacuum] {
        n.fails(json!([["INSERT INTO users (name) VALUES ('bob')"], [sql]]));
        assert_eq!(n.q(NAMES), json!([[["ann"]]]), "{sql}");
        f.migrations(&[("0001_users.sql", USERS), ("0002_bad.sql", sql)]);
        let e = n.deploy(&f).err().unwrap_or_else(|| panic!("{sql} was taken"));
        assert!(e.contains("local/a/main: migration 0002_bad.sql: "), "{e}");
    }
    // Two statements in one query: neither runs.
    n.fails(json!([["DELETE FROM users; SELECT 1"]]));
    assert_eq!(n.q(NAMES), json!([[["ann"]]]));
    assert!(!out.exists());
}

/// In the order of their numbers, each once, whatever comes and goes.
#[test]
fn migrations_run_in_order_and_once() {
    let (two, ten) = (("2_b.sql", "ALTER TABLE t ADD COLUMN b DEFAULT 'b'; INSERT INTO t (a) VALUES (2)"), ("10_c.sql", "INSERT INTO t VALUES (10, 'c')"));
    let one = ("001_a.sql", "CREATE TABLE t (a); INSERT INTO t VALUES (1)");
    let (n, f, data) = node(&[one]);
    let all = "SELECT * FROM t";
    assert_eq!(n.q(all), json!([[[1]]]));
    f.migrations(&[ten, two, one]);
    n.deploy(&f).unwrap();
    // (The same text as before the table changed: its new column too.)
    let now = json!([[[1, "b"], [2, "b"], [10, "c"]]]);
    assert!(eventually(5000, || n.q(all) == now), "{}", n.q(all));
    // The version before: it goes on, on the newer tables; nothing is undone.
    f.migrations(&[one]);
    n.deploy(&f).unwrap();
    for _ in 0..20 {
        assert_eq!(n.q(all), now);
        std::thread::sleep(Duration::from_millis(20));
    }
    f.migrations(&[one, two, ten]);
    n.deploy(&f).unwrap();
    assert_eq!(n.q(all), now);
    // The node starts again: from its disk.
    n.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    n.t.join().unwrap();
    let n = f.node(cfg(&data.0, 1));
    assert_eq!(n.q(all), now);
}

/// What can't be right on a database that has had some: said to who asks,
/// with nothing changed, and put right by the next deploy.
#[test]
fn migrations_that_dont_follow_are_refused() {
    let (one, two) = (("1_a.sql", "CREATE TABLE t (a); INSERT INTO t VALUES (1)"), ("3_b.sql", "INSERT INTO t VALUES (3)"));
    let (n, f, _data) = node(&[one, two]);
    let all = "SELECT a FROM t";
    assert_eq!(n.q(all), json!([[[1], [3]]]));
    for (bad, why) in [
        (vec![("1_a.sql", "CREATE TABLE t (a); INSERT INTO t VALUES (9)"), two], "migration 1_a.sql was changed after it was applied"),
        (vec![one, ("2_late.sql", "INSERT INTO t VALUES (2)"), two], "migration 2_late.sql: later ones were applied already: give it a number after 3"),
        (vec![("2_t.sql", "CREATE TABLE t (a)"), two], "migration 1_a.sql was applied, and this version of the app doesn't have it"),
        // It runs on an empty table, which is all a deploy can try.
        (vec![one, two, ("4_c.sql", "CREATE TABLE gone (a); CREATE UNIQUE INDEX i ON t (a % 2)")], "migration 4_c.sql: UNIQUE constraint failed"),
    ] {
        f.migrations(&bad);
        // (The last is found at the deploy, if its rows are the migrations'.)
        match n.deploy(&f) {
            Err(e) => assert!(e.contains(why), "{e}"),
            Ok(()) => {
                assert!(eventually(5000, || n.q(all)["error"].is_string()), "{why}");
                let e = n.fails(json!([[all]]));
                assert!(e.contains(why), "want {why:?} in {e}");
            }
        }
        f.migrations(&[one, two]);
        n.deploy(&f).unwrap();
        assert!(eventually(5000, || n.q(all) == json!([[[1], [3]]])), "{}", n.q(all));
        assert!(n.fails(json!([["SELECT * FROM gone"]])).contains("no such table"));
    }
}

/// One that only the database's own rows are in the way of: not live at all
/// (all that were waiting are undone), and it isn't tried at every request.
#[test]
fn a_migration_that_fails_on_the_rows_changes_nothing() {
    let (n, f, _data) = node(&[("0001_users.sql", "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")]);
    n.batch(json!([["INSERT INTO users (name) VALUES ('ann'), ('ann')"]]));
    let old = ("0001_users.sql", "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)");
    f.migrations(&[old, ("0002_ok.sql", "CREATE TABLE ok (a)"), ("0003_one.sql", "CREATE UNIQUE INDEX one ON users (name)")]);
    n.deploy(&f).unwrap();
    assert!(eventually(5000, || n.q(NAMES)["error"].is_string()));
    assert!(n.fails(json!([[NAMES]])).contains("migration 0003_one.sql: UNIQUE constraint failed"));
    f.migrations(&[old]);
    n.deploy(&f).unwrap();
    assert!(eventually(5000, || n.q(NAMES) == json!([[["ann"], ["ann"]]])));
    assert!(n.fails(json!([["SELECT * FROM ok"]])).contains("no such table"));
}

#[test]
fn a_bad_folder_of_migrations_says_so() {
    let f = Folder::new(&[]);
    let why = |all: &[(&str, &str)]| {
        f.migrations(all);
        let e = f.load().map(|_| ()).unwrap_err();
        assert_eq!(deploy::bundle(&f.0 .0).is_err(), !e.contains("migration "), "a client is told before it sends: {e}");
        e
    };
    assert!(why(&[]).contains("migrations/main/: no migrations"));
    assert!(why(&[("1_a.sql", ""), ("01_b.sql", "")]).contains("has that number too"));
    for name in ["a.sql", "0_a.sql", "1.sql", "1_a.txt", "1_a b.sql", "+1_a.sql", "1234567890_a.sql"] {
        assert!(why(&[(name, "")]).contains("name it <number>_<name>.sql"), "{name}");
    }
    assert!(why(&[("1_a.sql", "SELECT 1;\0 DROP TABLE t")]).contains("zero byte"));
    assert!(why(&[("1_a.sql", "CREATE TABLE")]).contains("local/a/main: migration 1_a.sql: "));
    assert!(why(&[("1_a.sql", "CREATE TABLE t (a)"), ("2_b.sql", "ALTER TABLE u ADD COLUMN b")]).contains("migration 2_b.sql: no such table: u"));
    f.migrations(&[(".DS_Store", "x"), ("1_a.sql", "")]);
    f.load().unwrap_or_else(|e| panic!("{e}"));
}

/// A bundle carries a database's migrations, and only those; a node makes the
/// same app of it.
#[test]
fn a_bundle_has_its_migrations() {
    let f = Folder::new(&[("0001_users.sql", USERS), (".hidden", "x")]);
    std::fs::create_dir(f.0 .0.join("migrations/postgres")).unwrap();
    std::fs::write(f.0 .0.join("migrations/postgres/whatever.txt"), "the app's own").unwrap();
    std::fs::write(f.0 .0.join("migrations/README"), "the app's own").unwrap();
    let b = deploy::bundle(&f.0 .0).unwrap();
    let names: Vec<String> = deploy::decode(&b).unwrap().into_iter().map(|f| f.0).collect();
    assert_eq!(names, ["combd.toml", "modules/guest.wasm", "migrations/main/0001_users.sql"]);
    let d = store::tempdir::Dir::new();
    deploy::unpack(&b, &d.0.join("a")).unwrap();
    let a = http::load_app(&EV(), &d.0.join("a")).map(|(a, _)| a).unwrap_or_else(|e| panic!("{e}"));
    assert!(a.progs.iter().map(|p| &p.wasm).eq(f.load().unwrap_or_else(|e| panic!("{e}")).progs.iter().map(|p| &p.wasm)));
    for bad in ["migrations/main/a.sql", "migrations/../1_a.sql", "migrations/1_a.sql", "migrations/main/x/1_a.sql", "migrations/Main/1_a.sql", "migrations/main/1_../../a.sql", "migrations/main/1_a.sql/"] {
        assert!(!crate::db::name_ok(bad), "{bad}");
    }
}

/// A process of that name that was the app's own: its objects are left as
/// they are, and the database is a new one.
#[test]
fn a_name_the_app_had_already_is_a_new_database() {
    let f = Folder::new(&[("0001_users.sql", USERS)]);
    let mine = MANIFEST.replace("[durable.object]", "[durable.main]").replace("[durable.main]\nmodule = \"combd:sql\"\ncallers = [\"worker\", \"object\"]\n", "");
    f.manifest(&mine);
    let data = store::tempdir::Dir::new();
    let n = f.node(cfg(&data.0, 1));
    post(n.port, "/o/x/count", json!({}));
    let had = http(n.port, "GET", "/o/x/kv", "");
    f.manifest(MANIFEST);
    n.deploy(&f).unwrap();
    assert!(eventually(5000, || n.q(NAMES) == json!([[["ann"]]])));
    f.manifest(&mine);
    n.deploy(&f).unwrap();
    assert!(eventually(5000, || http(n.port, "GET", "/o/x/kv", "") == had));
}

/// Two nodes: one database, whichever is asked. A deploy that reaches them at
/// two times, and the node that had the database going away.
#[test]
fn a_fleet_has_one_database() {
    let Some(base) = s3::S3::from_env() else {
        eprintln!("skipping: set COMBD_S3 to test fleet mode against a real bucket");
        return;
    };
    let dir = store::tempdir::Dir::new();
    wire::make_certs(&dir.0.join("certs"), 2).unwrap();
    let bucket = ready_bucket(&base);
    let wports = free_ports(2);
    let peers: HashMap<own::Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", wports[n as usize]))).collect();
    let f = Folder::new(&[("0001_users.sql", USERS)]);
    let node = |n: own::Node| {
        let fc = fleet::FleetCfg {
            node: n,
            lease_ms: LEASE_MS,
            replicas: 0,
            s3: s3::S3 { bucket: bucket.clone(), ..base.clone() },
            peers: peers.clone(),
            wire_port: wports[n as usize],
            wire_certs: Some(dir.0.join("certs")),
            insecure: false,
            upload_ms: 0,
            upload_bytes: 1 << 20,
            read_lease: true,
            regions: HashMap::new(),
            place_ms: 0,
            areas: HashMap::new(),
        };
        f.node(http::Config { fleet: Some(fc), ..cfg(&dir.0.join(format!("d{n}")), 1) })
    };
    let (a, b) = (node(0), node(1));
    assert!(eventually(60_000, || a.q(NAMES) == json!([[["ann"]]])), "{}", a.q(NAMES));
    assert!(eventually(60_000, || b.q(NAMES) == json!([[["ann"]]])), "{}", b.q(NAMES));
    // The new version is on b; the database is on a, which hasn't got it.
    f.migrations(&[("0001_users.sql", USERS), ("0002_bob.sql", "INSERT INTO users (name) VALUES ('bob')")]);
    b.deploy(&f).unwrap();
    assert!(eventually(10_000, || b.q(NAMES)["error"].is_string()));
    assert!(b.fails(json!([[NAMES]])).contains("doesn't have this version of the app yet"));
    assert_eq!(a.q(NAMES), json!([[["ann"]]]));
    // Then on both, both asking at once: applied once.
    a.deploy(&f).unwrap();
    let both = json!([[["ann"], ["bob"]]]);
    std::thread::scope(|s| {
        for n in [&a, &b] {
            s.spawn(|| assert!(eventually(20_000, || n.q(NAMES) == both), "{}", n.q(NAMES)));
        }
    });
    // Its node goes: the other has all of it.
    assert_eq!(a.batch(json!([["INSERT INTO users (name) VALUES ('cat')"]])), json!([[]]));
    a.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    a.t.join().unwrap();
    let all = json!([[["ann"], ["bob"], ["cat"]]]);
    assert!(eventually(60_000, || b.q(NAMES) == all), "{}", b.q(NAMES));
}
