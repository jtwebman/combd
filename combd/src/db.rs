//! A shared database (`module = "combd:sql"`): an SQLite database the app's
//! processes query by name. It's an object combd ships (`builtin.rs`), so
//! where it lives, how it moves, and when an answer may leave are an
//! object's; and its SQL is fenced in as an object's is (`store.rs`).
//!
//! A request is a batch of statements, in one transaction: all of them, or
//! none.
//!
//! The app's migrations (`migrations/<process>/<number>_<name>.sql`) are its
//! config. The object applies those it hasn't had before the first request
//! it answers with them, in one transaction with a note of each. Not at the
//! deploy: the object may be on any node then, or on one that's down, and
//! here it's the one writer, wherever it is, so each runs once. A request
//! says which migrations its caller's version has, so none runs before them,
//! on a node the deploy hasn't reached yet either.
//!
//! ponytail: a query is a request to one object, on its node's event loop,
//! reads too. Reads from copies on other nodes, if one object's speed isn't
//! enough.

use crate::builtin::{Ask, Kind};
use crate::host::{HostState, MAX_HOST_TIME};
use crate::manifest::{ident, Process};
use crate::store::Db;
use serde_json::{json, Value as Json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

pub const KIND: Kind = Kind { name: "combd:sql", settings: "", config, check, run };

/// What one request may ask for, and get back in all. (An object's own SQL
/// may get more: this goes on to another cell, in JSON in JSON.)
const MAX_STATEMENTS: usize = 1000;
const MAX_ANSWER: usize = 4 << 20;
/// How long the migrations a database hasn't had may take, together: they
/// hold up its event loop.
const MAX_MIGRATING: Duration = Duration::from_secs(1);
/// The same before a deploy, on an empty database and no event loop: long
/// enough that a busy machine never fails one.
const MAX_CHECKING: Duration = Duration::from_secs(10);
/// One that failed is tried again after this, not at every request.
const TRY_AGAIN: Duration = Duration::from_secs(10);

struct Migration {
    n: u32,
    file: String,
    sql: String,
}

/// Its number: files run in the order of these, whatever their width.
fn number(file: &str) -> Option<u32> {
    let (n, name) = file.strip_suffix(".sql")?.split_once('_')?;
    let ok = file.len() <= 128 && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    n.parse().ok().filter(|&n| ok && n > 0)
}

/// A migration's path in an app: `migrations/<process>/<number>_<name>.sql`.
pub fn name_ok(path: &str) -> bool {
    path.strip_prefix("migrations/").and_then(|p| p.split_once('/')).is_some_and(|(db, file)| ident(db) && number(file).is_some())
}

/// Database `name`'s migrations in an app's folder, in order: paths and text.
pub fn files(dir: &Path, name: &str) -> Result<Vec<(String, String)>, String> {
    let at = format!("migrations/{name}");
    let mut all: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for e in std::fs::read_dir(dir.join(&at)).into_iter().flatten() {
        let e = e.map_err(|e| format!("{at}: {e}"))?;
        let file = e.file_name().to_string_lossy().into_owned();
        // (.DS_Store and the like.)
        if file.starts_with('.') {
            continue;
        }
        let n = number(&file).ok_or(format!("{at}/{file}: name it <number>_<name>.sql, like 0001_users.sql"))?;
        let sql = std::fs::read_to_string(e.path()).map_err(|e| format!("{at}/{file}: {e}"))?;
        if sql.contains('\0') {
            return Err(format!("{at}/{file}: it has a zero byte, where SQLite would stop reading"));
        }
        if let Some((other, _)) = all.insert(n, (format!("{at}/{file}"), sql)) {
            return Err(format!("{at}/{file}: {other} has that number too, so which is first?"));
        }
    }
    if all.is_empty() {
        return Err(format!("{at}/: no migrations: its tables go there, in files like {at}/0001_users.sql"));
    }
    Ok(all.into_values().collect())
}

fn config(dir: &Path, name: &str, _: &Process) -> Result<(Vec<u8>, u32), String> {
    let all: Vec<(u32, String, String)> = files(dir, name)?.into_iter().map(|(path, sql)| {
        let file = path.rsplit('/').next().unwrap_or_default().to_string();
        (number(&file).unwrap_or(0), file, sql)
    }).collect();
    let last = all.last().map_or(0, |m| m.0);
    Ok((serde_json::to_vec(&all).map_err(|e| e.to_string())?, last))
}

/// On an empty database, all of them: a new database must get through them
/// too, and a typo is found before the deploy goes live. What fails on the
/// rows a database has can't be.
fn check(config: &[u8]) -> Result<(), String> {
    let db = Db::open(Path::new(":memory:")).and_then(|db| db.begin().map(|()| db)).map_err(|e| e.to_string())?;
    migrate(&db, config, MAX_CHECKING).map(|_| ())
}

/// Whether a cell's database has had its migrations: the last one's number,
/// or why not, and when that was.
#[derive(Clone)]
pub struct Ready(Instant, Result<u32, String>);

/// Apply the migrations this database hasn't had. The last one it has.
fn migrate(db: &Db, config: &[u8], most: Duration) -> Result<u32, String> {
    let said = |e: rusqlite::Error| e.to_string();
    let all: Vec<(u32, String, String)> = serde_json::from_slice(config).map_err(|e| format!("migrations: {e}"))?;
    let all: Vec<Migration> = all.into_iter().map(|(n, file, sql)| Migration { n, file, sql }).collect();
    let had: BTreeMap<u32, (String, String)> = db.hosted(|c| {
        if !c.table_exists(None, "_combd_migrations")? {
            return Ok(BTreeMap::new());
        }
        c.prepare("SELECT n, file, hash FROM _combd_migrations")?.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect()
    }).map_err(said)?;
    let newest = had.last_key_value().map_or(0, |(&n, _)| n);
    let last = all.last().map_or(0, |m| m.n);
    // Those past this version's last are a newer version's: it was rolled
    // back, or this node is behind. There's no undoing them.
    if let Some((_, (file, _))) = had.iter().find(|(&n, _)| n < last && all.iter().all(|m| m.n != n)) {
        return Err(format!("migration {file} was applied, and this version of the app doesn't have it: put it back"));
    }
    let until = Instant::now() + most;
    for m in all {
        let hash = crate::deploy::version_of(m.sql.as_bytes());
        match had.get(&m.n) {
            Some((_, h)) if *h == hash => continue,
            Some((file, _)) => return Err(format!("migration {file} was changed after it was applied: put it back as it was, and make the change in a new one")),
            None if m.n < newest => return Err(format!("migration {}: later ones were applied already: give it a number after {newest}", m.file)),
            None => {}
        }
        let failed = |e: String| format!("migration {}: {}", m.file, e.chars().take(500).collect::<String>());
        db.script(&m.sql, until).map_err(|e| failed(e.to_string()))?;
        db.hosted_write(|c| {
            c.execute_batch("CREATE TABLE IF NOT EXISTS _combd_migrations (n INTEGER PRIMARY KEY, file TEXT NOT NULL, hash TEXT NOT NULL)")?;
            c.execute("INSERT INTO _combd_migrations VALUES (?, ?, ?)", rusqlite::params![m.n, m.file, hash])
        }).map_err(|e| failed(e.to_string()))?;
    }
    Ok(newest.max(last))
}

/// `f`, or nothing of it. (Its error, and whether SQLite threw out the whole
/// transaction with it, as it does when a write is stopped or out of space:
/// then what this request did before is gone too, and there's a new one.)
fn whole<T>(db: &Db, f: impl FnOnce() -> Result<T, String>) -> Result<T, (String, bool)> {
    let host = |sql: &str| db.hosted(|c| c.execute_batch(sql)).map_err(|e| (e.to_string(), false));
    host("SAVEPOINT combd")?;
    match f() {
        Ok(v) => host("RELEASE combd").map(|()| v),
        Err(e) if db.in_transaction() => host("ROLLBACK TO combd; RELEASE combd").and(Err((e, false))),
        Err(e) => {
            db.begin().map_err(|e| (e.to_string(), true))?;
            Err((e, true))
        }
    }
}

/// `{"batch": [{"q", "p"}, ...]}` in, `{"results": [{"rows", "changes"}, ...]}`
/// out, or `{"error", "sent": false}`: nothing of it was done.
fn run(st: &mut HostState, config: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    let db = st.db.clone().ok_or("combd:sql: this cell has no storage")?;
    let db = db.lock().unwrap();
    Ok(match answer(&db, &mut st.db_ready, config, ask) {
        Ok(body) => [&b"200 "[..], &body].concat(),
        Err((status, e)) => format!("{status} {}", json!({ "error": e, "sent": false })).into_bytes(),
    })
}

fn answer(db: &Db, ready: &mut Option<Ready>, config: &[u8], ask: &Ask) -> Result<Vec<u8>, (u16, String)> {
    if ready.as_ref().is_none_or(|Ready(at, r)| r.is_err() && at.elapsed() > TRY_AGAIN) {
        let r = whole(db, || migrate(db, config, MAX_MIGRATING)).map_err(|(e, _)| e);
        if let Err(e) = &r {
            eprintln!("object {:?}: {e}", db.path());
        }
        *ready = Some(Ready(Instant::now(), r));
    }
    let has = match ready {
        Some(Ready(_, Ok(n))) => *n,
        Some(Ready(_, Err(e))) => return Err((500, e.clone())),
        None => 0,
    };
    if ask.rev > has {
        return Err((503, "the database's node doesn't have this version of the app yet: try again".into()));
    }
    whole(db, || batch(db, ask.body)).map_err(|(e, all)| {
        if all {
            *ready = None;
        }
        (400, e)
    })
}

fn batch(db: &Db, body: &[u8]) -> Result<Vec<u8>, String> {
    let v: Json = serde_json::from_slice(body).map_err(|_| "want JSON: {\"batch\": [{\"q\": \"SELECT ...\", \"p\": []}]}")?;
    let all = v["batch"].as_array().ok_or("want {\"batch\": [{\"q\", \"p\"}]}")?;
    if !(1..=MAX_STATEMENTS).contains(&all.len()) {
        return Err(format!("{} statements: a batch is 1 to {MAX_STATEMENTS}", all.len()));
    }
    let (start, mut left, mut results) = (Instant::now(), MAX_ANSWER, vec![]);
    for (i, s) in all.iter().enumerate() {
        let at = |e: String| if all.len() > 1 { format!("statement {}: {e}", i + 1) } else { e };
        if start.elapsed() > MAX_HOST_TIME {
            return Err(at(format!("those before it took over {MAX_HOST_TIME:?}, the most a batch may")));
        }
        // It would be kept as a float, and not be the number it was.
        if s["p"].as_array().is_some_and(|p| p.iter().any(|x| x.is_u64() && !x.is_i64())) {
            return Err(at("a whole number over 9223372036854775807, SQLite's largest: send it as text".into()));
        }
        results.push(db.statement(s, &mut left).map_err(at)?);
    }
    let out = serde_json::to_vec(&json!({ "results": results })).map_err(|e| e.to_string())?;
    if out.len() > MAX_ANSWER { Err("result too large".into()) } else { Ok(out) }
}
