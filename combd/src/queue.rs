//! Queues: messages kept until a consumer has done them, in Cloudflare's
//! shape. A queue is one object (`builtin.rs`). A consumer, a process of the
//! app, gets a batch, a `QUEUE` request:
//!
//! ```json
//! {"queue": "mail", "messages": [{"id": 7, "time": 1766560000000, "attempts": 1, "body": ...}]}
//! ```
//!
//! A 2xx answer says they're done, but for those it lists to try again:
//! `{"retry": [{"id": 7, "delay_ms": 5000}]}`. Any other answer, or none, and
//! the whole batch comes again. A message out of tries goes to the
//! `dead_letter_queue`, or is dropped, and the log says so.
//!
//! A batch is a durable send (`jobs.rs`): counted in a commit before it
//! goes, and sent again if its answer is lost. So a message is done at least
//! once, and a consumer can see one twice; its `id` is the same.

use crate::builtin::{Ask, Kind};
use crate::host::{now_ms, HostState};
use crate::manifest::Process;
use crate::store::Db;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

/// The most waiting in one queue, in messages and in bytes.
const MAX_WAITING: i64 = 1_000_000;
const MAX_BYTES: i64 = 1 << 30;
/// The most in one request to `put`, and the biggest message (as JSON).
pub const MAX_PUT: usize = 100;
pub const MAX_BODY: usize = 128 << 10;
/// A batch is one message to its consumer: under a durable send's 1 MB,
/// with room for its quotes (its body is JSON in JSON).
const BATCH_BYTES: usize = 400 << 10;
const MAX_DELAY: u64 = 366 * 24 * 3600 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Cfg {
    pub name: String,
    pub consumer: String,
    /// `max_batch_size`.
    pub size: usize,
    /// `max_batch_timeout`, in ms: how long a batch that isn't full waits.
    pub timeout: i64,
    /// `max_retries`: tries after the first.
    pub retries: u32,
    /// `retry_delay`, in ms.
    pub delay: i64,
    /// `max_concurrency`: batches at work at once.
    pub at_once: usize,
    /// `dead_letter_queue`.
    pub dead: Option<String>,
}

/// The settings are Cloudflare's, by name and unit (times in seconds).
/// `consumer` and `dead_letter_queue` are the manifest's to check: they name
/// processes (`manifest::from_tree`).
pub const KIND: Kind = Kind {
    name: "combd:queue",
    settings: r#"
        consumer = { type = "string" }
        max_batch_size = { type = "int", min = 1, max = 100, default = 10 }
        max_batch_timeout = { type = "int", min = 0, max = 60, default = 5 }
        max_retries = { type = "int", min = 0, max = 100, default = 3 }
        retry_delay = { type = "int", min = 0, max = 43200, default = 0 }
        max_concurrency = { type = "int", min = 1, max = 250, default = 10 }
        "dead_letter_queue?" = { type = "string" }
    "#,
    config,
    check: |c| cfg(c).map(|_| ()),
    run,
};

fn config(_: &std::path::Path, name: &str, p: &Process) -> Result<(Vec<u8>, u32), String> {
    let s = |k: &str| p.settings.get(k).cloned().unwrap_or_default();
    let all = ["consumer", "max_batch_size", "max_batch_timeout", "max_retries", "retry_delay", "max_concurrency", "dead_letter_queue"];
    let mut v: serde_json::Map<String, Value> = all.iter().map(|k| (k.to_string(), s(k))).collect();
    v.insert("name".into(), name.into());
    Ok((Value::Object(v).to_string().into_bytes(), 0))
}

fn cfg(config: &[u8]) -> Result<Cfg, String> {
    let v: Value = serde_json::from_slice(config).map_err(|_| "queue: bad config")?;
    let n = |k: &str, max: u64| v[k].as_u64().filter(|n| *n <= max).ok_or(format!("queue: bad {k}"));
    let s = |k: &str| v[k].as_str().map(String::from);
    Ok(Cfg {
        name: s("name").ok_or("queue: no name")?,
        consumer: s("consumer").ok_or("queue: no consumer")?,
        size: n("max_batch_size", 100)?.max(1) as usize,
        timeout: n("max_batch_timeout", 60)? as i64 * 1000,
        retries: n("max_retries", 100)? as u32,
        delay: n("retry_delay", 43_200)? as i64 * 1000,
        at_once: n("max_concurrency", 250)?.max(1) as usize,
        dead: s("dead_letter_queue"),
    })
}

/// `POST /` puts messages in, `GET /` says how many there are. The rest is
/// the host's: a batch's answer, or that it had none, and the alarm.
fn run(st: &mut HostState, config: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    let c = cfg(config)?;
    let now = now_ms();
    let db = st.db.clone().ok_or("queue: no storage")?;
    let (had, wake, answer) = {
        let db = db.lock().unwrap();
        let id = || ask.path.trim_start_matches('/').parse().unwrap_or(0);
        let answer = match ask.method {
            "POST" => match put(&db, ask.body, now)? {
                Put::Ids(ids) => format!("200 {}", json!({ "ids": ids })),
                Put::Bad(why) => return Ok(format!("400 {}", json!({ "error": why })).into_bytes()),
                Put::Full => return Ok(b"507 {\"error\":\"the queue is full\"}".to_vec()),
            },
            "GET" => {
                let (n, bytes) = sums(&db)?;
                format!("200 {}", json!({ "messages": n, "bytes": bytes }))
            }
            "ANSWERED" => {
                answered(&db, &c, id(), Some(ask.body), now)?;
                "200 {}".into()
            }
            "UNSENT" => {
                let v: Value = serde_json::from_slice(ask.body).unwrap_or_default();
                if v["method"] == "QUEUE" {
                    answered(&db, &c, id(), None, now)?;
                } else {
                    eprintln!("queue {:?}: a message for its dead_letter_queue couldn't be sent: {} {}", c.name, v["status"], v["error"].as_str().unwrap_or(""));
                }
                "200 {}".into()
            }
            "ALARM" => "200 {}".into(),
            _ => return Ok(b"405 {\"error\":\"POST messages, or GET how many there are\"}".to_vec()),
        };
        (db.alarm(), beat(&db, &c, now)?, answer)
    };
    if had != wake {
        st.set_alarm(wake)?;
    }
    Ok(answer.into_bytes())
}

fn sql(e: rusqlite::Error) -> String {
    format!("queue: {e}")
}

/// The tables, once.
fn tables(db: &Db) -> Result<(), String> {
    let has: i64 = db.hosted(|c| c.query_row("SELECT count(*) FROM sqlite_schema WHERE name = '_combd_queue'", [], |r| r.get(0))).map_err(sql)?;
    if has > 0 {
        return Ok(());
    }
    // `batch`: the send it's out with, 0 for none. `_combd_sums` has what's
    // kept, as counting a big queue at each message would not do.
    db.hosted_write(|c| {
        c.execute_batch(
            "CREATE TABLE _combd_queue (id INTEGER PRIMARY KEY AUTOINCREMENT, due INTEGER NOT NULL, at INTEGER NOT NULL, tries INTEGER NOT NULL, batch INTEGER NOT NULL, body TEXT NOT NULL);
             CREATE INDEX _combd_queue_due ON _combd_queue (batch, due, id);
             CREATE TABLE _combd_sums (one INTEGER PRIMARY KEY CHECK (one = 1), n INTEGER NOT NULL, bytes INTEGER NOT NULL);
             INSERT INTO _combd_sums VALUES (1, 0, 0);
             CREATE TRIGGER _combd_queue_in AFTER INSERT ON _combd_queue BEGIN UPDATE _combd_sums SET n = n + 1, bytes = bytes + length(new.body); END;
             CREATE TRIGGER _combd_queue_out AFTER DELETE ON _combd_queue BEGIN UPDATE _combd_sums SET n = n - 1, bytes = bytes - length(old.body); END;",
        )
    })
    .map_err(sql)
}

/// How many wait or are at work, and their bytes.
pub fn sums(db: &Db) -> Result<(i64, i64), String> {
    tables(db)?;
    db.hosted(|c| c.query_row("SELECT n, bytes FROM _combd_sums", [], |r| Ok((r.get(0)?, r.get(1)?)))).map_err(sql)
}

/// What a request to put messages got.
#[derive(Debug, PartialEq)]
pub enum Put {
    Ids(Vec<i64>),
    /// Refused, all of them: the request is wrong.
    Bad(String),
    /// Refused, all of them: the queue is full.
    Full,
}

/// `{"messages": [{"body": <any JSON>, "delay_ms": 0}]}`: each one's body, as
/// text, and its delay, if it says; or what's wrong. (A topic's too.)
pub fn bodies(body: &[u8]) -> Result<Vec<(String, Option<i64>)>, String> {
    let bad = |s: String| Err(s);
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return bad("want JSON: {\"messages\": [{\"body\"}]}".into()) };
    let Some(all) = v["messages"].as_array().filter(|a| !a.is_empty() && a.len() <= MAX_PUT) else { return bad(format!("\"messages\": want a list of 1 to {MAX_PUT}")) };
    let mut rows = vec![];
    for (i, m) in all.iter().enumerate() {
        let Some(b) = m.get("body") else { return bad(format!("messages[{i}]: no \"body\"")) };
        let text = b.to_string();
        if text.len() > MAX_BODY {
            return bad(format!("messages[{i}]: {} KB: at most {} KB", text.len() >> 10, MAX_BODY >> 10));
        }
        let Some(delay) = delay(m) else { return bad(format!("messages[{i}].delay_ms: a whole number, up to {MAX_DELAY}")) };
        rows.push((text, delay));
    }
    Ok(rows)
}

/// All of them, or none.
pub fn put(db: &Db, body: &[u8], now: i64) -> Result<Put, String> {
    let rows = match bodies(body) {
        Ok(rows) => rows,
        Err(why) => return Ok(Put::Bad(why)),
    };
    let (n, bytes) = sums(db)?;
    if n + rows.len() as i64 > MAX_WAITING || bytes + rows.iter().map(|r| r.0.len() as i64).sum::<i64>() > MAX_BYTES {
        return Ok(Put::Full);
    }
    db.hosted_write(|c| {
        let mut st = c.prepare_cached("INSERT INTO _combd_queue (due, at, tries, batch, body) VALUES (?, ?, 0, 0, ?)")?;
        rows.iter().map(|(text, delay)| st.insert(params![now + delay.unwrap_or(0), now, text])).collect()
    })
    .map(Put::Ids)
    .map_err(sql)
}

/// `Some(None)`: it says none. `None`: not a delay.
fn delay(m: &Value) -> Option<Option<i64>> {
    match &m["delay_ms"] {
        Value::Null => Some(None),
        d => d.as_u64().filter(|d| *d <= MAX_DELAY).map(|d| Some(d as i64)),
    }
}

/// Batch `job` was answered: with a 2xx and this body, or not (`None`).
pub fn answered(db: &Db, cfg: &Cfg, job: i64, ok: Option<&[u8]>, now: i64) -> Result<(), String> {
    tables(db)?;
    // An answer that isn't JSON (`ok`, or nothing) lists none to try again.
    let v: Value = ok.and_then(|b| serde_json::from_slice(b).ok()).unwrap_or_default();
    // (The first, if it names one twice.)
    let mut said = std::collections::HashMap::new();
    for m in v["retry"].as_array().into_iter().flatten() {
        if let Some(id) = m["id"].as_i64() {
            said.entry(id).or_insert(m);
        }
    }
    let again = |id: i64| -> Option<i64> {
        if ok.is_none() {
            return Some(cfg.delay);
        }
        let m = said.get(&id)?;
        Some(delay(m).flatten().unwrap_or(cfg.delay))
    };
    let rows: Vec<(i64, u32)> = db.hosted(|c| c.prepare_cached("SELECT id, tries FROM _combd_queue WHERE batch = ? ORDER BY id")?.query_map([job], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).map_err(sql)?;
    for (id, tries) in rows {
        match again(id) {
            Some(delay) if tries <= cfg.retries => {
                db.hosted_write(|c| c.execute("UPDATE _combd_queue SET batch = 0, due = ? WHERE id = ?", [now + delay, id])).map_err(sql)?;
            }
            gone => {
                if gone.is_some() {
                    bury(db, cfg, id, tries, now)?;
                }
                db.hosted_write(|c| c.execute("DELETE FROM _combd_queue WHERE id = ?", [id])).map_err(sql)?;
            }
        }
    }
    Ok(())
}

const BEHIND: &str = "queue: its dead_letter_queue is behind";

/// Out of tries.
fn bury(db: &Db, cfg: &Cfg, id: i64, tries: u32, now: i64) -> Result<(), String> {
    let Some(dead) = &cfg.dead else {
        eprintln!("queue {:?}: message {id} dropped after {tries} tries (no dead_letter_queue)", db.path());
        return Ok(());
    };
    let body: String = db.hosted(|c| c.query_row("SELECT body FROM _combd_queue WHERE id = ?", [id], |r| r.get(0))).map_err(sql)?;
    let body: Value = serde_json::from_str(&body).unwrap_or_default();
    let put = json!({ "messages": [{ "body": body }] }).to_string();
    let msg = json!({ "to": dead, "method": "POST", "path": "/", "body": put, "max_retries": 1000 });
    // Too many on their way already: this fails, and the batch's answer
    // comes again, so it isn't lost.
    db.job_add(msg.to_string().as_bytes(), now).map_err(sql)?.map(|_| ()).ok_or(BEHIND.into())
}

/// Send what's ready, as many batches as may be at work, and say when to
/// look again. At the end of every request.
pub fn beat(db: &Db, cfg: &Cfg, now: i64) -> Result<Option<i64>, String> {
    tables(db)?;
    // A batch whose send is over, and whose answer never got here (the
    // object crashed on it, over and over): its messages are out no more.
    let outs: Vec<i64> = db.hosted(|c| c.prepare_cached("SELECT DISTINCT batch FROM _combd_queue WHERE batch > 0")?.query_map([], |r| r.get(0))?.collect()).map_err(sql)?;
    let mut wake = None;
    for job in outs {
        if !db.job_waits(job).map_err(sql)? {
            match answered(db, cfg, job, None, now) {
                // What's left of it is looked at again.
                Err(e) if e == BEHIND => wake = Some(now + 5000),
                r => r?,
            }
        }
    }
    let mut out: usize = db.hosted(|c| c.query_row("SELECT count(DISTINCT batch) FROM _combd_queue WHERE batch > 0", [], |r| r.get::<_, i64>(0))).map_err(sql)? as usize;
    while out < cfg.at_once {
        let mut ready: Vec<(i64, i64, i64, u32, String)> = vec![];
        let mut bytes = 0;
        let full = db
            .hosted(|c| {
                let mut st = c.prepare_cached("SELECT id, due, at, tries, body FROM _combd_queue WHERE batch = 0 AND due <= ? ORDER BY due, id")?;
                let mut rows = st.query([now])?;
                while let Some(r) = rows.next()? {
                    let body: String = r.get(4)?;
                    bytes += body.len();
                    if !ready.is_empty() && bytes > BATCH_BYTES {
                        return Ok(true);
                    }
                    ready.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, body));
                    if ready.len() == cfg.size {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .map_err(sql)?;
        let next: Option<i64> = match ready.first() {
            // Not full: it goes once its first has waited long enough.
            Some(first) if !full && first.1 + cfg.timeout > now => Some(first.1 + cfg.timeout),
            Some(_) => None,
            None => db.hosted(|c| c.query_row("SELECT min(due) FROM _combd_queue WHERE batch = 0", [], |r| r.get(0)).optional()).map_err(sql)?.flatten(),
        };
        if ready.is_empty() || next.is_some() {
            // One that's due later may fill it: look then too.
            let later: Option<i64> = db.hosted(|c| c.query_row("SELECT min(due) FROM _combd_queue WHERE batch = 0 AND due > ?", [now], |r| r.get(0))).map_err(sql)?;
            wake = wake.into_iter().chain(next).chain(later).min();
            break;
        }
        let messages: Vec<Value> = ready.iter().map(|(id, _, at, tries, body)| json!({ "id": id, "time": at, "attempts": tries + 1, "body": serde_json::from_str::<Value>(body).unwrap_or_default() })).collect();
        let body = json!({ "queue": cfg.name, "messages": messages }).to_string();
        // Its own retries, not the send's: each of its messages counts them.
        let msg = json!({ "to": cfg.consumer, "method": "QUEUE", "path": "/", "body": body, "max_retries": 0, "tell": true });
        let Some(job) = db.job_add(msg.to_string().as_bytes(), now).map_err(sql)? else {
            // Too many on their way, dead letters: their answers don't come here.
            wake = Some(now + 5000);
            break;
        };
        db.hosted_write(|c| {
            let mut st = c.prepare_cached("UPDATE _combd_queue SET batch = ?, tries = tries + 1 WHERE id = ?")?;
            ready.iter().try_for_each(|r| st.execute([job as i64, r.0]).map(|_| ()))
        })
        .map_err(sql)?;
        out += 1;
    }
    // (With as many batches out as may be, an answer is what comes next.)
    Ok(wake)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{path_for, tempdir::Dir};
    use std::collections::{BTreeMap, BTreeSet};

    fn cfg() -> Cfg {
        Cfg { name: "q".into(), consumer: "work".into(), size: 3, timeout: 1000, retries: 2, delay: 0, at_once: 2, dead: None }
    }

    fn tx<T>(db: &Db, f: impl FnOnce() -> Result<T, String>) -> T {
        db.begin().unwrap();
        let r = f().unwrap();
        db.commit().unwrap();
        r
    }

    /// `beat`, and the alarm, as `run` does.
    fn beat_to(db: &Db, c: &Cfg, now: i64) -> Result<(), String> {
        let wake = beat(db, c, now)?;
        db.set_alarm(wake).map_err(sql)
    }

    fn putting(db: &Db, c: &Cfg, now: i64, bodies: &[Value]) -> Vec<i64> {
        let all: Vec<Value> = bodies.iter().map(|b| json!({ "body": b })).collect();
        tx(db, || {
            let Put::Ids(ids) = put(db, json!({ "messages": all }).to_string().as_bytes(), now)? else { panic!() };
            beat_to(db, c, now).map(|()| ids)
        })
    }

    /// The batches on their way: job, and each message's id and attempts.
    fn out(db: &Db) -> BTreeMap<i64, Vec<(i64, u64)>> {
        let rows: Vec<(i64, Vec<u8>)> = db.hosted(|c| c.prepare("SELECT id, msg FROM _combd_out ORDER BY id")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
        rows.into_iter()
            .filter_map(|(id, m)| {
                let v: Value = serde_json::from_slice(&m).unwrap();
                assert!(m.len() < crate::jobs::MAX_MSG);
                (v["method"] == "QUEUE").then(|| {
                    let b: Value = serde_json::from_str(v["body"].as_str().unwrap()).unwrap();
                    (id, b["messages"].as_array().unwrap().iter().map(|m| (m["id"].as_i64().unwrap(), m["attempts"].as_u64().unwrap())).collect())
                })
            })
            .collect()
    }

    /// The consumer's answer, as the host hands it on.
    fn answer(db: &Db, c: &Cfg, job: i64, ok: Option<Value>, now: i64) {
        tx(db, || {
            crate::jobs::settle(db, &crate::jobs::done(job as u64, 200, ""), now).unwrap();
            answered(db, c, job, ok.map(|v| v.to_string()).as_deref().map(str::as_bytes), now)?;
            beat_to(db, c, now)
        });
    }

    #[test]
    fn batches_fill_or_time_out() {
        let dir = Dir::new();
        let (db, c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), cfg());
        assert_eq!(putting(&db, &c, 100, &[json!(1), json!({ "a": "é\"" })]), [1, 2]);
        assert_eq!((out(&db).len(), db.alarm()), (0, Some(1100)), "not full, and not waited long enough");
        putting(&db, &c, 200, &[json!(3), json!(4)]);
        assert_eq!(out(&db), BTreeMap::from([(1, vec![(1, 1), (2, 1), (3, 1)])]), "full");
        assert_eq!(db.alarm(), Some(1200), "the fourth's time");
        tx(&db, || beat_to(&db, &c, 1200));
        assert_eq!(out(&db)[&2], [(4, 1)]);
        // Two at once is the most: the rest wait for an answer.
        putting(&db, &c, 1300, &[json!(5), json!(6), json!(7)]);
        assert_eq!((out(&db).len(), db.alarm()), (2, None));
        answer(&db, &c, 1, Some(Value::Null), 1400);
        assert_eq!(out(&db)[&3], [(5, 1), (6, 1), (7, 1)]);
        assert_eq!(sums(&db).unwrap().0, 4, "1, 2 and 3 are done");
    }

    /// Its dead letters have nowhere to go, and are as many as may wait: the
    /// queue looks again by itself, as their answers don't come to it.
    #[test]
    fn a_queue_behind_on_its_dead_looks_again() {
        let dir = Dir::new();
        let (db, mut c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), cfg());
        (c.dead, c.retries) = (Some("lost".into()), 0);
        putting(&db, &c, 0, &[json!("a"), json!("b"), json!("c")]);
        tx(&db, || {
            while db.job_add(b"{}", 1 << 50).map_err(sql)?.is_some() {}
            Ok(())
        });
        // Its batch is over, and the answer never came: all three are to be
        // buried, and there's room for only the one the batch had.
        tx(&db, || {
            crate::jobs::settle(&db, &crate::jobs::done(1, 200, ""), 10).unwrap();
            beat_to(&db, &c, 10)
        });
        assert_eq!((sums(&db).unwrap().0, db.alarm()), (2, Some(5010)), "one went, two wait");
        // And one that has nothing out, and no room for its batch.
        tx(&db, || {
            db.hosted_write(|c| c.execute("DELETE FROM _combd_queue", [])).map_err(sql)?;
            let Put::Ids(_) = put(&db, br#"{"messages":[{"body":1},{"body":2},{"body":3}]}"#, 20)? else { panic!() };
            beat_to(&db, &c, 20)
        });
        assert_eq!(db.alarm(), Some(5020));
        tx(&db, || {
            db.hosted_write(|c| c.execute("DELETE FROM _combd_out", [])).map_err(sql)?;
            beat_to(&db, &c, 5020)
        });
        assert_eq!(out(&db).len(), 1, "there's room, and it goes");
    }

    #[test]
    fn each_message_is_done_or_tried_again() {
        let dir = Dir::new();
        let (db, mut c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), cfg());
        c.dead = Some("lost".into());
        putting(&db, &c, 0, &[json!("a"), json!("b"), json!("c")]);
        // The second, in a while; the others are done. An id it doesn't have changes nothing.
        answer(&db, &c, 1, Some(json!({ "retry": [{ "id": 2, "delay_ms": 5000 }, { "id": 99 }] })), 10);
        assert_eq!((sums(&db).unwrap().0, db.alarm()), (1, Some(5010)));
        tx(&db, || beat_to(&db, &c, 6010));
        assert_eq!(out(&db), BTreeMap::from([(2, vec![(2, 2)])]));
        // A failure is all of it again: its last try, and then it's buried.
        answer(&db, &c, 2, None, 6020);
        tx(&db, || beat_to(&db, &c, 7020));
        assert_eq!(out(&db), BTreeMap::from([(3, vec![(2, 3)])]));
        answer(&db, &c, 3, None, 7030);
        assert_eq!((sums(&db).unwrap(), db.alarm()), ((0, 0), None));
        let m: Vec<u8> = db.hosted(|c| c.query_row("SELECT msg FROM _combd_out", [], |r| r.get(0))).unwrap();
        let v: Value = serde_json::from_slice(&m).unwrap();
        assert_eq!((v["to"].as_str(), v["body"].as_str()), (Some("lost"), Some("{\"messages\":[{\"body\":\"b\"}]}")));
        // A late answer, to a batch that's long over.
        answer(&db, &c, 1, None, 8000);
        assert_eq!(sums(&db).unwrap().0, 0);
    }

    #[test]
    fn a_bad_put_keeps_nothing() {
        let dir = Dir::new();
        let db = Db::open(&path_for(&dir.0, "a")).unwrap();
        let big = "x".repeat(MAX_BODY);
        let many: Vec<Value> = (0..=MAX_PUT).map(|_| json!({ "body": 1 })).collect();
        db.begin().unwrap();
        for bad in [json!([]), json!({}), json!({ "messages": [] }), json!({ "messages": many }), json!({ "messages": [{ "body": 1 }, {}] }), json!({ "messages": [{ "body": big }] }), json!({ "messages": [{ "body": 1, "delay_ms": -1 }] }), json!({ "messages": [{ "body": 1, "delay_ms": "5" }] })] {
            assert!(matches!(put(&db, bad.to_string().as_bytes(), 0).unwrap(), Put::Bad(_)));
        }
        assert!(matches!(put(&db, b"\xff", 0).unwrap(), Put::Bad(_)));
        assert_eq!(sums(&db).unwrap(), (0, 0));
        db.hosted_write(|c| c.execute("UPDATE _combd_sums SET n = ?", [MAX_WAITING])).unwrap();
        assert_eq!(put(&db, b"{\"messages\":[{\"body\":1}]}", 0).unwrap(), Put::Full);
    }

    /// Big ones: a batch stops short of what a send can carry, even if every
    /// byte takes two more in JSON.
    #[test]
    fn a_batch_fits_in_a_send() {
        let dir = Dir::new();
        let (db, mut c) = (Db::open(&path_for(&dir.0, "a")).unwrap(), cfg());
        c.size = 100;
        for _ in 0..8 {
            putting(&db, &c, 0, &[json!("\"".repeat(60 << 10))]);
        }
        tx(&db, || beat_to(&db, &c, 5000));
        let sent: usize = out(&db).values().map(Vec::len).sum();
        assert!(out(&db).len() == 2 && sent >= 6, "{:?}", out(&db));
    }

    /// At random: messages in, batches answered every way, time passing.
    /// Each message ends done or buried, once, after no more tries than it
    /// may have, and no batch has one that another has.
    #[test]
    fn every_message_ends_once() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..40 {
            let dir = Dir::new();
            let db = Db::open(&path_for(&dir.0, "a")).unwrap();
            let c = Cfg { size: 1 + rnd(5) as usize, at_once: 1 + rnd(3) as usize, retries: rnd(3) as u32, delay: rnd(300) as i64, dead: Some("lost".into()), ..cfg() };
            let (mut now, mut all, mut done) = (0, BTreeSet::new(), BTreeSet::new());
            for step in 0..400 {
                now += rnd(400) as i64;
                let batches = out(&db);
                let ids: Vec<i64> = batches.values().flatten().map(|m| m.0).collect();
                assert_eq!(ids.len(), ids.iter().collect::<BTreeSet<_>>().len(), "round {round}: in two batches");
                assert!(batches.len() <= c.at_once && batches.values().all(|b| b.len() <= c.size && b.iter().all(|m| m.1 <= c.retries as u64 + 1)));
                assert!(ids.iter().all(|i| !done.contains(i)), "round {round}: done, and sent again");
                match rnd(4) {
                    0 if step < 250 => all.extend(putting(&db, &c, now, &(0..1 + rnd(4)).map(|i| json!(i)).collect::<Vec<_>>())),
                    1 | 2 if !batches.is_empty() => {
                        let (&job, msgs) = batches.iter().nth(rnd(batches.len() as u64) as usize).unwrap();
                        if rnd(4) == 0 {
                            answer(&db, &c, job, None, now);
                        } else {
                            let again: Vec<i64> = msgs.iter().map(|m| m.0).filter(|_| rnd(4) == 0).collect();
                            done.extend(msgs.iter().map(|m| m.0).filter(|i| !again.contains(i)));
                            answer(&db, &c, job, Some(json!({ "retry": again.iter().map(|i| json!({ "id": i })).collect::<Vec<_>>() })), now);
                        }
                    }
                    _ if db.alarm().is_some_and(|t| t <= now) => tx(&db, || beat_to(&db, &c, now)),
                    _ => {}
                }
            }
            // Answer the rest, going only by the alarm: nothing's stranded.
            for _ in 0..2000 {
                if let Some((&job, msgs)) = out(&db).iter().next() {
                    done.extend(msgs.iter().map(|m| m.0));
                    answer(&db, &c, job, Some(json!({})), now);
                } else if let Some(t) = db.alarm() {
                    now = now.max(t);
                    tx(&db, || beat_to(&db, &c, now));
                } else {
                    break;
                }
            }
            assert_eq!(sums(&db).unwrap(), (0, 0), "round {round}: stranded");
            let buried: i64 = db.hosted(|c| c.query_row("SELECT count(*) FROM _combd_out", [], |r| r.get(0))).unwrap_or(0);
            assert_eq!(done.len() + buried as usize, all.len(), "round {round}");
        }
    }
}
