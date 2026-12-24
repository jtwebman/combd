//! Topics: publish once, and every subscriber gets it. A topic is one object
//! for each `id` (a chat's rooms, a store's orders), so many are as fast as
//! many objects. (`builtin.rs`)
//!
//! Its subscribers are processes the manifest lists: an http process or a
//! queue has every message of every id, a durable object those of the ids it
//! subscribed to. Each has its own place in the messages (`done`), and one
//! batch on its way at a time, a durable send (`jobs.rs`): so it gets them in
//! order, and a slow one holds up no other. A message goes once it's behind
//! every place. If too many are kept, the oldest go, and who hadn't had them
//! is told how many it missed.
//!
//! With `keep = false` nothing is saved: a message goes at once to whoever
//! subscribes, or is lost.

use crate::builtin::{Ask, Kind};
use crate::host::{now_ms, HostState, WsOut, MAX_WS_OUT};
use crate::manifest::Process;
use crate::store::Db;
use rusqlite::params;
use serde_json::{json, Value};

/// The most kept for subscribers that are behind.
const MAX_KEPT: i64 = 10_000;
const MAX_BYTES: i64 = 64 << 20;
/// Objects subscribed to one id. (Each is a send for each batch.)
const MAX_SUBS: i64 = 1000;
/// A batch's bytes, as a queue's.
const BATCH_BYTES: usize = 400 << 10;

/// `subscribers` is the manifest's to check (`Process::subscribers`).
pub const KIND: Kind = Kind {
    name: "combd:topic",
    settings: r#"
        keep = { type = "bool", default = true }
        max_batch_size = { type = "int", min = 1, max = 100, default = 100 }
        max_retries = { type = "int", min = 0, max = 100, default = 10 }
    "#,
    config,
    check: |c| cfg(c).map(|_| ()),
    run,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum To {
    Http,
    Queue,
    Durable,
}

#[derive(Clone, Debug, PartialEq)]
struct Cfg {
    name: String,
    keep: bool,
    size: usize,
    retries: u32,
    subs: Vec<(String, To)>,
}

impl Cfg {
    fn to(&self, proc: &str) -> Option<To> {
        self.subs.iter().find(|s| s.0 == proc).map(|s| s.1)
    }
}

/// A subscriber as `Process::subscribers` has it: `<http|queue|durable> <name>`.
pub fn subscriber(name: &str, p: &Process) -> Option<String> {
    let to = match (p.kind.as_str(), p.ty()) {
        (k, _) if k == crate::queue::KIND.name => "queue",
        (k, _) if k.starts_with("combd:") => return None,
        (_, t @ ("http" | "durable")) => t,
        _ => return None,
    };
    Some(format!("{to} {name}"))
}

fn config(_: &std::path::Path, name: &str, p: &Process) -> Result<(Vec<u8>, u32), String> {
    let s = |k: &str| p.settings.get(k).cloned().unwrap_or_default();
    Ok((json!({ "name": name, "keep": s("keep"), "size": s("max_batch_size"), "retries": s("max_retries"), "subs": p.subscribers }).to_string().into_bytes(), 0))
}

fn cfg(config: &[u8]) -> Result<Cfg, String> {
    let v: Value = serde_json::from_slice(config).map_err(|_| "topic: bad config")?;
    let n = |k: &str| v[k].as_u64().filter(|n| *n <= 100).ok_or(format!("topic: bad {k}"));
    let sub = |s: &Value| {
        let (to, name) = s.as_str()?.split_once(' ')?;
        let to = match to {
            "http" => To::Http,
            "queue" => To::Queue,
            "durable" => To::Durable,
            _ => return None,
        };
        Some((name.to_string(), to))
    };
    Ok(Cfg {
        name: v["name"].as_str().ok_or("topic: no name")?.into(),
        keep: v["keep"].as_bool().ok_or("topic: bad keep")?,
        size: n("size")?.max(1) as usize,
        retries: n("retries")? as u32,
        subs: v["subs"].as_array().and_then(|a| a.iter().map(sub).collect()).ok_or("topic: bad subscribers")?,
    })
}

/// `POST /` publishes, `PUT /subscribers` and `DELETE /subscribers` have an
/// object join and leave, and `GET /` says who's there. The rest is the
/// host's: how a batch went.
fn run(st: &mut HostState, config: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    let c = cfg(config)?;
    let now = now_ms();
    let shared = st.db.clone().ok_or("topic: no storage")?;
    let db = shared.lock().unwrap();
    // A caller's path starts with the topic's id (`http::start_call`).
    let (id, path) = ask.path.strip_prefix('/').map_or(("", ""), |p| p.split_once('/').unwrap_or((p, "")));
    let bad = |why: &str| Ok(format!("400 {}", json!({ "error": why })).into_bytes());
    let mut answer = json!({});
    match (ask.method, path) {
        ("POST", "") => {
            let bodies = match crate::queue::bodies(ask.body) {
                Ok(b) if b.iter().any(|b| b.1.is_some()) => return bad("a topic has no \"delay_ms\""),
                Ok(b) => b.into_iter().map(|b| b.0).collect::<Vec<_>>(),
                Err(why) => return bad(&why),
            };
            if !c.keep {
                let subs = if has(&db)? { places(&db)?.into_iter().map(|p| (p.proc, p.id)).collect() } else { vec![] };
                drop(db);
                return Ok(pass_on(st, &c, id, &bodies, subs, now));
            }
            tables(&db, id)?;
            settle_subs(&db, &c)?;
            answer = json!({ "ids": publish(&db, &bodies, now)? });
        }
        ("PUT" | "DELETE", "subscribers") => {
            let v: Value = serde_json::from_slice(ask.body).unwrap_or_default();
            let (Some(proc), Some(obj)) = (v["to"].as_str(), v["id"].as_str().filter(|i| !i.is_empty() && i.len() <= 512 && !i.contains('/'))) else { return bad("want {\"to\": <process>, \"id\": <object>}") };
            if c.to(proc) != Some(To::Durable) {
                return bad(&format!("{proc} isn't a durable process in this topic's \"subscribers\""));
            }
            tables(&db, id)?;
            if ask.method == "DELETE" {
                leave(&db, proc, obj)?;
            } else if !join(&db, proc, obj)? {
                return Ok(format!("507 {}", json!({ "error": format!("{MAX_SUBS} objects subscribe already") })).into_bytes());
            }
        }
        ("GET", "") => {
            let has = has(&db)?;
            let kept: i64 = if has { db.hosted(|c| c.query_row("SELECT n FROM _combd_sums", [], |r| r.get(0))).map_err(sql)? } else { 0 };
            let subs: Vec<Value> = if has { places(&db)?.iter().map(|p| json!({ "to": p.proc, "id": p.id, "done": p.done })).collect() } else { vec![] };
            return Ok(format!("200 {}", json!({ "kept": kept, "subscribers": subs })).into_bytes());
        }
        ("ANSWERED" | "UNSENT", _) => {
            let v: Value = serde_json::from_slice(ask.body).unwrap_or_default();
            went(&db, &c, id.parse().unwrap_or(0), ask.method == "ANSWERED", v["unsubscribe"] == true)?;
        }
        ("ALARM", _) => {}
        _ => return Ok(b"405 {\"error\":\"POST messages, or PUT or DELETE subscribers\"}".to_vec()),
    }
    if has(&db)? {
        beat(&db, &c, now)?;
    }
    Ok(format!("200 {answer}").into_bytes())
}

fn sql(e: rusqlite::Error) -> String {
    format!("topic: {e}")
}

fn has(db: &Db) -> Result<bool, String> {
    db.hosted(|c| c.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name = '_combd_topic'")?.exists([])).map_err(sql)
}

fn tables(db: &Db, id: &str) -> Result<(), String> {
    if has(db)? {
        return Ok(());
    }
    // A subscriber: `done`, the last it's finished with; `job`, the batch on
    // its way (0: none), up to `upto`; `missed`, since the last it got;
    // `again`, it joined while that batch was on its way.
    db.hosted_write(|c| {
        c.execute_batch(
            "CREATE TABLE _combd_topic (seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, body TEXT NOT NULL);
             CREATE TABLE _combd_subs (proc TEXT NOT NULL, id TEXT NOT NULL, done INTEGER NOT NULL, job INTEGER NOT NULL, upto INTEGER NOT NULL, missed INTEGER NOT NULL, again INTEGER NOT NULL, PRIMARY KEY (proc, id)) WITHOUT ROWID;
             CREATE INDEX _combd_subs_done ON _combd_subs (done);
             CREATE INDEX _combd_subs_job ON _combd_subs (job);
             CREATE TABLE _combd_sums (one INTEGER PRIMARY KEY CHECK (one = 1), n INTEGER NOT NULL, bytes INTEGER NOT NULL, last INTEGER NOT NULL, id TEXT NOT NULL);
             CREATE TRIGGER _combd_topic_in AFTER INSERT ON _combd_topic BEGIN UPDATE _combd_sums SET n = n + 1, bytes = bytes + length(new.body), last = new.seq; END;
             CREATE TRIGGER _combd_topic_out AFTER DELETE ON _combd_topic BEGIN UPDATE _combd_sums SET n = n - 1, bytes = bytes - length(old.body); END;",
        )?;
        c.execute("INSERT INTO _combd_sums VALUES (1, 0, 0, 0, ?)", [id]).map(|_| ())
    })
    .map_err(sql)
}

struct Place {
    proc: String,
    id: String,
    done: i64,
    job: i64,
    missed: i64,
}

fn places(db: &Db) -> Result<Vec<Place>, String> {
    places_where(db, "1", [])
}

/// Those with something to do: behind and none on its way, or one that's over
/// (`beat`). Found by SQLite: each of a thousand answers looks at them all.
fn places_to_go(db: &Db, last: i64) -> Result<Vec<Place>, String> {
    let q = if db.has_jobs() { "CASE job WHEN 0 THEN done < ? ELSE NOT EXISTS (SELECT 1 FROM _combd_out WHERE _combd_out.id = job) END" } else { "job != 0 OR done < ?" };
    places_where(db, q, [last])
}

fn places_where(db: &Db, which: &str, with: impl rusqlite::Params) -> Result<Vec<Place>, String> {
    db.hosted(|c| c.prepare_cached(&format!("SELECT proc, id, done, job, missed FROM _combd_subs WHERE {which} ORDER BY proc, id"))?.query_map(with, |r| Ok(Place { proc: r.get(0)?, id: r.get(1)?, done: r.get(2)?, job: r.get(3)?, missed: r.get(4)? }))?.collect()).map_err(sql)
}

fn join(db: &Db, proc: &str, id: &str) -> Result<bool, String> {
    db.hosted_write(|c| {
        let there = c.prepare_cached("SELECT 1 FROM _combd_subs WHERE proc = ? AND id = ?")?.exists([proc, id])?;
        if !there && c.query_row("SELECT count(*) FROM _combd_subs", [], |r| r.get::<_, i64>(0))? >= MAX_SUBS {
            return Ok(false);
        }
        // From here on: not what was published before.
        c.execute("INSERT OR IGNORE INTO _combd_subs SELECT ?, ?, last, 0, 0, 0, 0 FROM _combd_sums", [proc, id])?;
        // It may have answered that batch with a goodbye, before this.
        c.execute("UPDATE _combd_subs SET again = 1 WHERE proc = ? AND id = ? AND job != 0", [proc, id])?;
        Ok(true)
    })
    .map_err(sql)
}

fn leave(db: &Db, proc: &str, id: &str) -> Result<(), String> {
    db.hosted_write(|c| c.execute("DELETE FROM _combd_subs WHERE proc = ? AND id = ?", [proc, id])).map_err(sql)?;
    tidy(db)
}

/// The manifest's own (http processes and queues) are always there, and
/// those it no longer lists aren't.
fn settle_subs(db: &Db, c: &Cfg) -> Result<(), String> {
    let had = places(db)?;
    let mut gone: Vec<&str> = had.iter().map(|p| p.proc.as_str()).filter(|p| c.to(p).is_none()).collect();
    gone.dedup();
    for p in gone {
        db.hosted_write(|c| c.execute("DELETE FROM _combd_subs WHERE proc = ?", [p])).map_err(sql)?;
    }
    for (p, to) in &c.subs {
        if *to != To::Durable && !had.iter().any(|h| h.proc == *p) {
            db.hosted_write(|c| c.execute("INSERT OR IGNORE INTO _combd_subs SELECT ?, '', last, 0, 0, 0, 0 FROM _combd_sums", [p])).map_err(sql)?;
        }
    }
    Ok(())
}

fn publish(db: &Db, bodies: &[String], now: i64) -> Result<Vec<i64>, String> {
    let ids = db
        .hosted_write(|c| {
            let mut st = c.prepare_cached("INSERT INTO _combd_topic (at, body) VALUES (?, ?)")?;
            bodies.iter().map(|b| st.insert(params![now, b])).collect::<rusqlite::Result<Vec<i64>>>()
        })
        .map_err(sql)?;
    tidy(db)?;
    Ok(ids)
}

/// What everyone has had goes, and the oldest past what may be kept.
fn tidy(db: &Db) -> Result<(), String> {
    db.hosted_write(|c| {
        c.execute("DELETE FROM _combd_topic WHERE seq <= coalesce((SELECT min(done) FROM _combd_subs), (SELECT last FROM _combd_sums))", [])?;
        loop {
            let (n, bytes): (i64, i64) = c.query_row("SELECT n, bytes FROM _combd_sums", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if n <= MAX_KEPT && bytes <= MAX_BYTES {
                return Ok(());
            }
            c.execute("DELETE FROM _combd_topic WHERE seq IN (SELECT seq FROM _combd_topic ORDER BY seq LIMIT max(1, ?))", [n - MAX_KEPT])?;
        }
    })
    .map_err(sql)
}

/// Batch `job` is done, or was given up on: its subscriber missed those.
fn went(db: &Db, c: &Cfg, job: i64, ok: bool, leaves: bool) -> Result<(), String> {
    if !has(db)? || job == 0 {
        return Ok(());
    }
    let who: Option<(String, String, bool)> = db.hosted(|c| c.prepare_cached("SELECT proc, id, again FROM _combd_subs WHERE job = ?")?.query_map([job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.next().transpose()).map_err(sql)?;
    let Some((proc, id, again)) = who else { return Ok(()) };
    if leaves && !again && c.to(&proc) == Some(To::Durable) {
        return leave(db, &proc, &id);
    }
    if !ok {
        eprintln!("topic {:?}: {proc} {id:?} missed some: it took none in {} tries", c.name, c.retries + 1);
    }
    let q = if ok { "UPDATE _combd_subs SET done = max(done, upto), job = 0, missed = 0 WHERE proc = ? AND id = ?" } else { "UPDATE _combd_subs SET missed = missed + max(0, upto - done), done = max(done, upto), job = 0 WHERE proc = ? AND id = ?" };
    db.hosted_write(|c| c.execute(q, [&proc, &id])).map_err(sql)?;
    tidy(db)
}

/// A batch for each subscriber that's behind and has none on its way.
fn beat(db: &Db, c: &Cfg, now: i64) -> Result<(), String> {
    let (last, topic): (i64, String) = db.hosted(|c| c.query_row("SELECT last, id FROM _combd_sums", [], |r| Ok((r.get(0)?, r.get(1)?)))).map_err(sql)?;
    // Most are at the same place, and get the same.
    let mut same: Option<(i64, Vec<(i64, i64, String)>)> = None;
    for mut p in places_to_go(db, last)? {
        if p.job != 0 {
            // Over, and how it went never got here (`queue::beat`).
            went(db, c, p.job, false, false)?;
            let after = |k: &str| db.hosted(|c| c.query_row(&format!("SELECT {k} FROM _combd_subs WHERE proc = ? AND id = ?"), [&p.proc, &p.id], |r| r.get::<_, i64>(0))).map_err(sql);
            (p.done, p.missed) = (after("done")?, after("missed")?);
        }
        if p.done >= last {
            continue;
        }
        if same.as_ref().is_none_or(|s| s.0 != p.done) {
            same = Some((p.done, batch(db, c, p.done)?));
        }
        let rows = &same.as_ref().unwrap().1;
        let (Some(first), Some(end)) = (rows.first(), rows.last()) else { continue };
        let missed = p.missed + first.0 - p.done - 1;
        let msg = message(c, &p.proc, &p.id, &topic, rows, missed);
        // `None`: too many on their way; the next request looks again.
        let Some(job) = db.job_add(msg.to_string().as_bytes(), now).map_err(sql)? else { break };
        // (`done` moves past what's gone, so a failure doesn't count it twice.)
        db.hosted_write(|c| c.prepare_cached("UPDATE _combd_subs SET job = ?, upto = ?, done = ?, missed = ?, again = 0 WHERE proc = ? AND id = ?")?.execute(params![job as i64, end.0, first.0 - 1, missed, p.proc, p.id])).map_err(sql)?;
    }
    Ok(())
}

fn batch(db: &Db, c: &Cfg, done: i64) -> Result<Vec<(i64, i64, String)>, String> {
    let mut bytes = 0;
    db.hosted(|s| {
        let mut st = s.prepare_cached("SELECT seq, at, body FROM _combd_topic WHERE seq > ? ORDER BY seq LIMIT ?")?;
        let mut rows = st.query([done, c.size as i64])?;
        let mut all = vec![];
        while let Some(r) = rows.next()? {
            let body: String = r.get(2)?;
            bytes += body.len();
            if !all.is_empty() && bytes > BATCH_BYTES {
                break;
            }
            all.push((r.get(0)?, r.get(1)?, body));
        }
        Ok(all)
    })
    .map_err(sql)
}

/// A batch as its subscriber gets it: a queue, as any messages put in it.
fn message(c: &Cfg, proc: &str, id: &str, topic: &str, rows: &[(i64, i64, String)], missed: i64) -> Value {
    let body = |b: &str| serde_json::from_str::<Value>(b).unwrap_or_default();
    let (method, all) = if c.to(proc) == Some(To::Queue) {
        ("POST", json!({ "messages": rows.iter().map(|r| json!({ "body": body(&r.2) })).collect::<Vec<_>>() }))
    } else {
        ("TOPIC", json!({ "topic": c.name, "id": topic, "missed": missed, "messages": rows.iter().map(|r| json!({ "id": r.0, "time": r.1, "body": body(&r.2) })).collect::<Vec<_>>() }))
    };
    let mut msg = json!({ "to": proc, "method": method, "path": "/", "body": all.to_string(), "max_retries": c.retries, "tell": true });
    if !id.is_empty() {
        msg["id"] = id.into();
    }
    msg
}

/// `keep = false`: straight to everyone there, saved nowhere.
fn pass_on(st: &mut HostState, c: &Cfg, topic: &str, bodies: &[String], subs: Vec<(String, String)>, now: i64) -> Vec<u8> {
    let rows: Vec<(i64, i64, String)> = bodies.iter().map(|b| (0, now, b.clone())).collect();
    let fixed = c.subs.iter().filter(|s| s.1 != To::Durable).map(|s| (s.0.clone(), String::new()));
    let mut sent = 0;
    let mut bytes: usize = st.ws_out.iter().map(WsOut::len).sum();
    let all: Vec<(String, String)> = subs.into_iter().filter(|s| c.to(&s.0) == Some(To::Durable)).chain(fixed).collect();
    for (proc, id) in &all {
        let mut m = message(c, proc, id, topic, &rows, 0);
        m.as_object_mut().unwrap().remove("tell");
        let m = m.to_string().into_bytes();
        bytes += m.len();
        if m.len() > crate::jobs::MAX_MSG || bytes > MAX_WS_OUT {
            break;
        }
        st.ws_out.push(WsOut::Message(m));
        sent += 1;
    }
    let status = if sent == all.len() { 200 } else { 507 };
    format!("{status} {}", json!({ "sent": sent, "subscribers": all.len() })).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{path_for, tempdir::Dir};
    use std::collections::BTreeMap;

    fn conf(size: usize) -> Cfg {
        Cfg { name: "news".into(), keep: true, size, retries: 1, subs: vec![("web".into(), To::Http), ("room".into(), To::Durable), ("q".into(), To::Queue)] }
    }

    fn tx<T>(db: &Db, f: impl FnOnce() -> Result<T, String>) -> T {
        db.begin().unwrap();
        let r = f().unwrap();
        db.commit().unwrap();
        r
    }

    fn say(db: &Db, c: &Cfg, n: usize) -> Vec<i64> {
        tx(db, || {
            tables(db, "t")?;
            settle_subs(db, c)?;
            let ids = publish(db, &vec!["1".to_string(); n], 0)?;
            beat(db, c, 0).map(|()| ids)
        })
    }

    /// On its way: job, to whom, its messages' ids, and how many it missed.
    fn out(db: &Db) -> Vec<(i64, String, Vec<i64>, i64)> {
        let rows: Vec<(i64, Vec<u8>)> = db.hosted(|c| c.prepare("SELECT id, msg FROM _combd_out ORDER BY id")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
        rows.into_iter()
            .map(|(job, m)| {
                let v: Value = serde_json::from_slice(&m).unwrap();
                let b: Value = serde_json::from_str(v["body"].as_str().unwrap()).unwrap();
                let who = format!("{}{}", v["to"].as_str().unwrap(), v["id"].as_str().unwrap_or(""));
                (job, who, b["messages"].as_array().unwrap().iter().map(|m| m["id"].as_i64().unwrap_or(0)).collect(), b["missed"].as_i64().unwrap_or(0))
            })
            .collect()
    }

    fn over(db: &Db, c: &Cfg, job: i64, ok: bool) {
        tx(db, || {
            crate::jobs::settle(db, &crate::jobs::done(job as u64, 200, ""), 0).unwrap();
            went(db, c, job, ok, false)?;
            beat(db, c, 0)
        });
    }

    #[test]
    fn everyone_gets_each_in_order() {
        let dir = Dir::new();
        let (db, c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), conf(2));
        assert_eq!(say(&db, &c, 1), [1]);
        // The http process and the queue were there; the object joins now,
        // and gets what comes after.
        assert_eq!(out(&db), [(1, "q".into(), vec![0], 0), (2, "web".into(), vec![1], 0)]);
        tx(&db, || join(&db, "room", "x"));
        say(&db, &c, 3);
        assert_eq!(out(&db).len(), 3, "one batch each");
        assert_eq!(out(&db)[2], (3, "roomx".into(), vec![2, 3], 0));
        over(&db, &c, 3, true);
        assert_eq!(out(&db)[2], (4, "roomx".into(), vec![4], 0));
        // The slow ones hold up nobody, and lose nothing.
        over(&db, &c, 4, true);
        over(&db, &c, 2, true);
        assert_eq!(out(&db).last().unwrap(), &(5, "web".into(), vec![2, 3], 0));
        // Given up on: it's told how many it missed, with the next.
        over(&db, &c, 5, false);
        assert_eq!(out(&db).last().unwrap(), &(6, "web".into(), vec![4], 2));
        over(&db, &c, 6, true);
        tx(&db, || leave(&db, "room", "x"));
        for _ in 0..3 {
            let q = out(&db).iter().find(|o| o.1 == "q").map(|o| o.0);
            q.into_iter().for_each(|q| over(&db, &c, q, true));
        }
        assert_eq!(db.hosted(|c| c.query_row("SELECT n + bytes FROM _combd_sums", [], |r| r.get::<_, i64>(0))).unwrap(), 0, "everyone's had them all");
    }

    /// An object says goodbye to a batch, and joins again before that's read:
    /// it stays. The next goodbye counts.
    #[test]
    fn a_join_isnt_undone_by_an_older_goodbye() {
        let dir = Dir::new();
        let (db, c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), conf(2));
        say(&db, &c, 0);
        tx(&db, || join(&db, "room", "x"));
        let there = || places(&db).unwrap().iter().any(|p| p.proc == "room");
        let goodbye = || {
            let job = places(&db).unwrap().iter().find(|p| p.proc == "room").unwrap().job;
            tx(&db, || {
                crate::jobs::settle(&db, &crate::jobs::done(job as u64, 200, ""), 0).unwrap();
                went(&db, &c, job, true, true)?;
                beat(&db, &c, 0)
            });
        };
        say(&db, &c, 1);
        tx(&db, || join(&db, "room", "x"));
        goodbye();
        assert!(there());
        say(&db, &c, 1);
        goodbye();
        assert!(!there());
    }

    #[test]
    fn who_is_too_far_behind_is_told() {
        let dir = Dir::new();
        let (db, mut c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), conf(1));
        c.subs.truncate(1);
        for _ in 0..102 {
            say(&db, &c, 100);
        }
        assert_eq!(db.hosted(|c| c.query_row("SELECT n FROM _combd_sums", [], |r| r.get::<_, i64>(0))).unwrap(), MAX_KEPT);
        over(&db, &c, 1, true);
        // The first was on its way: 2 to 200 are gone.
        assert_eq!(out(&db), [(2, "web".into(), vec![201], 199)]);
        over(&db, &c, 2, true);
        assert_eq!(out(&db), [(3, "web".into(), vec![202], 0)]);
    }

    /// At random: messages, answers, objects joining and leaving. Each gets
    /// every message after it joined, in order, once, or is told it missed
    /// that many.
    #[test]
    fn nothing_is_skipped_in_silence() {
        let mut rng = crate::sim::Rng::new(5);
        let mut rnd = move |n: u64| rng.next() % n;
        for round in 0..60 {
            let dir = Dir::new();
            let db = Db::open(&path_for(&dir.0, "a")).unwrap();
            let mut c = conf(1 + rnd(4) as usize);
            c.subs.pop();
            // What each has seen up to: its last id, counting the missed.
            let mut seen: BTreeMap<String, i64> = BTreeMap::from([("web".into(), 0)]);
            let mut last = 0;
            for _ in 0..150 {
                match rnd(5) {
                    0 | 1 => last = *say(&db, &c, 1 + rnd(5) as usize).last().unwrap(),
                    2 if last > 0 => {
                        let id = rnd(3).to_string();
                        if tx(&db, || join(&db, "room", &id)) {
                            seen.entry(format!("room{id}")).or_insert(last);
                        }
                    }
                    3 if last > 0 && rnd(3) == 0 => {
                        let id = rnd(3).to_string();
                        tx(&db, || leave(&db, "room", &id));
                        seen.remove(&format!("room{id}"));
                    }
                    _ => {
                        let all = out(&db);
                        if all.is_empty() {
                            continue;
                        }
                        let (job, who, ids, missed) = all[rnd(all.len() as u64) as usize].clone();
                        let ok = rnd(4) > 0;
                        // (One sent before it left, and maybe came back.)
                        let current: bool = db.hosted(|c| c.prepare("SELECT 1 FROM _combd_subs WHERE job = ?")?.exists([job])).unwrap();
                        if ok && current {
                            let at = seen.get_mut(&who).unwrap();
                            assert_eq!(ids[0], *at + missed + 1, "round {round}: {who}");
                            assert!(ids.windows(2).all(|w| w[1] == w[0] + 1));
                            *at = *ids.last().unwrap();
                        }
                        over(&db, &c, job, ok);
                    }
                }
            }
            while let Some((job, ..)) = out(&db).first().cloned() {
                over(&db, &c, job, true);
            }
            if last > 0 {
                assert!(places(&db).unwrap().iter().all(|p| p.done == last && p.job == 0), "round {round}: someone's left behind");
                assert_eq!(db.hosted(|c| c.query_row("SELECT n FROM _combd_sums", [], |r| r.get::<_, i64>(0))).unwrap(), 0);
            }
        }
    }
}
