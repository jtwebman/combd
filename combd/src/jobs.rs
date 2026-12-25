//! Durable sends (`send_durable`): a message an object keeps with its own
//! writes, and sends until it's answered with a 2xx. `spec/Jobs.tla` is the
//! model, and what it rests on:
//! - A message leaves with the answer of the request that committed it, so
//!   only once that state can't be lost (the output gate). So does every
//!   retry: it's counted in a commit first.
//! - Ids count up and are never used twice. A message carries its sender's
//!   `low`, read in that same commit: every id under it is finished.
//! - A receiving object notes the id in the commit that did the work, and
//!   its answer waits for that commit, as all do. A repeat gets a 200 and
//!   runs nothing. Ids under the highest `low` seen needn't be kept.
//!
//! A worker has no storage to note ids in: it may see a message twice, and
//! has `combd-message-id` to tell by.
//!
//! What's due wakes the object as its alarm does (`Db::wake`), so the alarm
//! index, on one node or in a fleet's bucket, finds messages of an object
//! that's nowhere in memory.

use crate::app::App;
use crate::host::WsOut;
use crate::msg::CellReq;
use crate::store::Db;
use rusqlite::{params, OptionalExtension};

/// A message, as big as a `send`'s.
pub const MAX_MSG: usize = 1 << 20;
/// Messages one object may have on their way.
const MAX_WAITING: i64 = 10_000;
/// How many go with one commit, and about how many bytes. The rest are due
/// at once, and go with the next.
const AT_ONCE: usize = 100;
const BYTES_AT_ONCE: usize = 4 << 20;
/// Tries after the first, if the message doesn't say (`max_retries`): with
/// the waits doubling from 1 s to 5 minutes, about an hour.
const RETRIES: u32 = 20;
const MAX_RETRIES: u64 = 1000;
/// Past its last try, how often an object may crash on being told so.
const TELLS: u32 = 10;
/// The longest a message may wait to go first (`delay_ms`): a year.
const MAX_DELAY: u64 = 366 * 24 * 3600 * 1000;

/// A message on its way out.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: u64,
    pub low: u64,
    /// This one included.
    pub tries: u32,
    pub msg: Vec<u8>,
}

impl Job {
    /// Its request's headers. (From outside, no `combd-...` gets in.)
    pub fn head(&self, from: &str) -> String {
        format!("combd-message-id: {}\ncombd-message-from: {from}\ncombd-message-low: {}\ncombd-message-try: {}\n", self.id, self.low, self.tries)
    }
}

/// Which message a request is, as its receiver notes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub from: String,
    pub id: i64,
    pub low: i64,
}

/// `None`: not a durable send.
pub fn note_of(req: &CellReq) -> Option<Note> {
    let head = req.head()?.strip_prefix("combd-message-id: ")?;
    let mut lines = head.split('\n');
    let id = lines.next()?.parse().ok()?;
    let from = lines.next()?.strip_prefix("combd-message-from: ")?.to_string();
    let low = lines.next()?.strip_prefix("combd-message-low: ")?.parse().ok()?;
    Some(Note { from, id, low })
}

fn backoff(tries: u32) -> i64 {
    (1000i64 << tries.saturating_sub(1).min(20)).min(300_000)
}

/// When a new message first goes; or what's wrong with it, said now, not an
/// hour later.
pub fn first_due(msg: &[u8], now: i64) -> Result<i64, String> {
    let v: serde_json::Value = serde_json::from_slice(msg).map_err(|_| "send_durable: want JSON: {\"to\", \"method\", \"path\", \"body\"}")?;
    // To itself: no process to name, and no `callers` to be in.
    if v["self"] == true && !(v["to"].is_null() && v["id"].is_null()) || v["self"] != true && !v["to"].is_string() {
        return Err("send_durable: name the process, \"to\", or for this object itself, \"self\": true".into());
    }
    if !v["tell"].is_null() {
        return Err("send_durable: nobody waits for an answer: have the receiver send a message back".into());
    }
    let n = |k: &str, max: u64| match &v[k] {
        serde_json::Value::Null => Ok(None),
        x => x.as_u64().filter(|n| *n <= max).map(Some).ok_or(format!("send_durable: {k}: a whole number, up to {max}")),
    };
    n("max_retries", MAX_RETRIES)?;
    Ok(now + n("delay_ms", MAX_DELAY)?.unwrap_or(0) as i64)
}

/// The request that tells an object how its message went.
pub fn done(id: u64, status: u16, why: &str) -> CellReq {
    CellReq::new(format!("do JOBDONE /{id}"), format!("{status} {why}").as_bytes())
}

pub enum Settled {
    /// Off the list, or due again later: the cell has nothing to do.
    Kept,
    /// Out of tries: off the list, if the cell takes this request. And its
    /// row (`job_put`), for one that takes it in several stretches.
    GivenUp(CellReq, Row),
    /// The same, with what it was answered: for combd's own objects, whose
    /// messages ask for it (`"tell"`).
    Answered(CellReq),
}

/// A message on the list: its id, its tries, and itself.
pub type Row = (i64, u32, Vec<u8>);

/// A message was answered (`done`). In the open transaction.
pub fn settle(db: &Db, req: &CellReq, now: i64) -> rusqlite::Result<Settled> {
    let id: i64 = req.after("do JOBDONE /").and_then(|r| r.split(' ').next()).and_then(|i| i.parse().ok()).unwrap_or(0);
    let said = String::from_utf8_lossy(req.body()).into_owned();
    let (status, why) = said.split_once(' ').unwrap_or((&said, ""));
    let status: u16 = status.parse().unwrap_or(0);
    // Gone: a late answer to one that's finished.
    let Some((tries, msg)) = db.job(id)? else { return Ok(Settled::Kept) };
    let mut v: serde_json::Value = serde_json::from_slice(&msg).unwrap_or_default();
    if (200..300).contains(&status) {
        db.job_drop(id)?;
        return Ok(if v["tell"] == true { Settled::Answered(CellReq::new(format!("do ANSWERED /{id}"), why.as_bytes())) } else { Settled::Kept });
    }
    let most = v["max_retries"].as_u64().map_or(RETRIES, |n| n as u32);
    if tries <= most {
        db.job_due(id, now + backoff(tries))?;
        return Ok(Settled::Kept);
    }
    db.job_drop(id)?;
    if tries > most + TELLS {
        eprintln!("object {:?}: message {id} dropped: it couldn't be sent, and the object crashed on being told so {TELLS} times", db.path());
        return Ok(Settled::Kept);
    }
    v["status"] = status.into();
    v["error"] = why.into();
    v["tries"] = tries.into();
    Ok(Settled::GivenUp(CellReq::new(format!("do UNSENT /{id}"), v.to_string().as_bytes()), (id, tries, msg)))
}

/// Just before an object's commit: note the messages it did (`done`), and
/// count and take what's due, to go out once the commit is safe. Whether it
/// has messages at all. An error ends the transaction, so the commit that
/// follows fails: what a message did never lands without its note.
pub fn commit(db: &Db, done: impl IntoIterator<Item = Note>, app: &App, proc: usize, out: &mut Vec<WsOut>) -> bool {
    let r = (|| {
        for n in done {
            db.job_note(&n)?;
        }
        let now = crate::host::now_ms();
        if !db.job_next().is_some_and(|t| t <= now) {
            return Ok(());
        }
        let low = db.job_low()?;
        let mut bytes = 0;
        for (id, tries, msg) in db.jobs_due(now, AT_ONCE)? {
            bytes += msg.len();
            if bytes > BYTES_AT_ONCE && bytes > msg.len() {
                break;
            }
            // No answer by then (its node died): it goes again.
            db.job_tried(id, now + lease(app, proc, &msg) + backoff(tries + 1))?;
            out.push(WsOut::Job(Job { id: id as u64, low: low as u64, tries: tries + 1, msg }));
        }
        Ok::<_, rusqlite::Error>(())
    })();
    if let Err(e) = r {
        eprintln!("object {:?}: its messages: {e}", db.path());
        db.rollback();
    }
    db.has_jobs()
}

/// How long its call may take (`start_call`).
fn lease(app: &App, proc: usize, msg: &[u8]) -> i64 {
    let v: serde_json::Value = serde_json::from_slice(msg).unwrap_or_default();
    let to = if v["self"] == true { Some(proc).filter(|p| *p < app.procs.len()) } else { app.procs.get(proc).zip(v["to"].as_str()).and_then(|(p, to)| app.proc_in(p.tenant, to)) };
    let most = to.map_or(30_000, |t| app.procs[t].timeout.as_millis() as u64);
    v["timeout_ms"].as_u64().map_or(most, |ms| ms.min(most)) as i64
}

/// The tables. They're made at the first message: most objects have none,
/// and pay nothing.
impl Db {
    fn has(&self, table: &str) -> bool {
        self.look(table).unwrap_or(false)
    }

    fn look(&self, table: &str) -> rusqlite::Result<bool> {
        self.hosted(|c| c.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?")?.exists([table]))
    }

    /// Asked after every request, so a no is kept: only `job_add` makes the
    /// table. (A yes isn't: that may be undone. Nor is an error.)
    pub fn has_jobs(&self) -> bool {
        if !self.maybe_jobs.get() {
            return false;
        }
        let has = self.look("_combd_out");
        self.maybe_jobs.set(!matches!(has, Ok(false)));
        has.unwrap_or(false)
    }

    /// A new message, in the open transaction: its id. `None`: too many wait.
    pub fn job_add(&self, msg: &[u8], due: i64) -> rusqlite::Result<Option<u64>> {
        self.maybe_jobs.set(true);
        self.hosted_write(|c| {
            // The next id is kept, not read off the rows left: those go.
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS _combd_out (id INTEGER PRIMARY KEY, due INTEGER NOT NULL, tries INTEGER NOT NULL, msg BLOB NOT NULL);
                 CREATE INDEX IF NOT EXISTS _combd_out_due ON _combd_out (due);
                 CREATE TABLE IF NOT EXISTS _combd_next (one INTEGER PRIMARY KEY CHECK (one = 1), id INTEGER NOT NULL);
                 INSERT OR IGNORE INTO _combd_next VALUES (1, 1);",
            )?;
            if c.query_row("SELECT count(*) FROM _combd_out", [], |r| r.get::<_, i64>(0))? >= MAX_WAITING {
                return Ok(None);
            }
            let id: i64 = c.query_row("SELECT id FROM _combd_next", [], |r| r.get(0))?;
            c.execute("UPDATE _combd_next SET id = id + 1", [])?;
            c.execute("INSERT INTO _combd_out VALUES (?, ?, 0, ?)", params![id, due, msg])?;
            Ok(Some(id as u64))
        })
    }

    /// Take back a message that hasn't gone yet. `false`: it has, or is over.
    pub fn job_cancel(&self, id: i64) -> rusqlite::Result<bool> {
        if !self.has_jobs() {
            return Ok(false);
        }
        self.hosted_write(|c| c.execute("DELETE FROM _combd_out WHERE id = ? AND tries = 0", [id])).map(|n| n > 0)
    }

    /// When the next one is due.
    pub fn job_next(&self) -> Option<i64> {
        if !self.has_jobs() {
            return None;
        }
        self.hosted(|c| c.prepare_cached("SELECT min(due) FROM _combd_out")?.query_row([], |r| r.get(0))).ok().flatten()
    }

    fn job_low(&self) -> rusqlite::Result<i64> {
        self.hosted(|c| c.query_row("SELECT coalesce((SELECT min(id) FROM _combd_out), (SELECT id FROM _combd_next))", [], |r| r.get(0)))
    }

    fn jobs_due(&self, now: i64, most: usize) -> rusqlite::Result<Vec<(i64, u32, Vec<u8>)>> {
        // One row at a time off the index: the bytes cap may stop it early.
        self.hosted(|c| {
            let mut st = c.prepare_cached("SELECT id, tries, msg FROM _combd_out WHERE due <= ? ORDER BY due, id LIMIT ?")?;
            let mut rows = st.query(params![now, most as i64])?;
            let (mut all, mut bytes) = (vec![], 0);
            while let Some(r) = rows.next()? {
                let msg: Vec<u8> = r.get(2)?;
                bytes += msg.len();
                all.push((r.get(0)?, r.get(1)?, msg));
                if bytes > BYTES_AT_ONCE {
                    break;
                }
            }
            Ok(all)
        })
    }

    /// Is that message still on its way (or waiting for its next try)?
    pub fn job_waits(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self.has_jobs() && self.hosted(|c| c.prepare_cached("SELECT 1 FROM _combd_out WHERE id = ?")?.exists([id]))?)
    }

    fn job(&self, id: i64) -> rusqlite::Result<Option<(u32, Vec<u8>)>> {
        if !self.has_jobs() {
            return Ok(None);
        }
        self.hosted(|c| c.query_row("SELECT tries, msg FROM _combd_out WHERE id = ?", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional())
    }

    /// Back on the list, as it was.
    pub fn job_put(&self, (id, tries, msg): &Row, due: i64) -> rusqlite::Result<usize> {
        self.hosted_write(|c| c.execute("INSERT INTO _combd_out VALUES (?, ?, ?, ?)", params![id, due, tries, msg]))
    }

    pub fn job_drop(&self, id: i64) -> rusqlite::Result<usize> {
        self.hosted_write(|c| c.execute("DELETE FROM _combd_out WHERE id = ?", [id]))
    }

    fn job_due(&self, id: i64, due: i64) -> rusqlite::Result<usize> {
        self.hosted_write(|c| c.execute("UPDATE _combd_out SET due = ? WHERE id = ?", [due, id]))
    }

    fn job_tried(&self, id: i64, due: i64) -> rusqlite::Result<usize> {
        self.hosted_write(|c| c.execute("UPDATE _combd_out SET tries = tries + 1, due = ? WHERE id = ?", [due, id]))
    }

    /// Has this object done that message?
    pub fn job_seen(&self, n: &Note) -> rusqlite::Result<bool> {
        if !self.has("_combd_done") {
            return Ok(false);
        }
        self.hosted(|c| {
            let low: Option<i64> = c.query_row("SELECT id FROM _combd_low WHERE sender = ?", [&n.from], |r| r.get(0)).optional()?;
            Ok(low.is_some_and(|l| n.id < l) || c.prepare_cached("SELECT 1 FROM _combd_done WHERE sender = ? AND id = ?")?.exists(params![n.from, n.id])?)
        })
    }

    /// It has now. Its sender's finished ones needn't be kept any more.
    fn job_note(&self, n: &Note) -> rusqlite::Result<()> {
        self.hosted_write(|c| {
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS _combd_done (sender TEXT NOT NULL, id INTEGER NOT NULL, PRIMARY KEY (sender, id)) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS _combd_low (sender TEXT PRIMARY KEY, id INTEGER NOT NULL) WITHOUT ROWID;",
            )?;
            c.execute("INSERT OR IGNORE INTO _combd_done VALUES (?, ?)", params![n.from, n.id])?;
            c.execute("INSERT INTO _combd_low VALUES (?1, ?2) ON CONFLICT (sender) DO UPDATE SET id = max(id, ?2)", params![n.from, n.low])?;
            c.execute("DELETE FROM _combd_done WHERE sender = ?1 AND id < (SELECT id FROM _combd_low WHERE sender = ?1)", [&n.from])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{path_for, tempdir::Dir};
    use std::path::{Path, PathBuf};

    fn req(from: &str, j: &Job) -> CellReq {
        CellReq::with_head("do POST /x".into(), &j.head(from), b"hi")
    }

    fn sent(out: Vec<WsOut>) -> Vec<Job> {
        out.into_iter().map(|o| if let WsOut::Job(j) = o { j } else { panic!("{o:?}") }).collect()
    }

    #[test]
    fn a_message_says_which_it_is() {
        let j = Job { id: 7, low: 5, tries: 1, msg: vec![] };
        assert_eq!(note_of(&req("o/a/p/x y", &j)), Some(Note { from: "o/a/p/x y".into(), id: 7, low: 5 }));
        for r in ["do POST /x", "do POST /x combd-message-id: 1", "do POST /x\ncookie: a\n\n", "do POST /x\ncombd-message-id: x\n\n", "do POST /x\ncombd-message-id: 1\n\n"] {
            assert_eq!(note_of(&r.into()), None, "{r}");
        }
    }

    #[test]
    fn a_bad_message_is_refused_at_once() {
        for bad in ["", "[]", "{}", r#"{"to":1}"#, r#"{"to":"a","delay_ms":-1}"#, r#"{"to":"a","delay_ms":99999999999999}"#, r#"{"to":"a","max_retries":1001}"#, r#"{"to":"a","max_retries":"3"}"#, r#"{"to":"a","tell":true}"#, r#"{"to":"a","self":true}"#, r#"{"self":1}"#, r#"{"self":true,"id":"x"}"#] {
            assert!(first_due(bad.as_bytes(), 5).is_err(), "{bad}");
        }
        assert_eq!(first_due(br#"{"to":"a","delay_ms":10}"#, 5), Ok(15));
        assert_eq!(first_due(br#"{"self":true}"#, 5), Ok(5));
        assert_eq!((backoff(1), backoff(2), backoff(9), backoff(u32::MAX)), (1000, 2000, 256_000, 300_000));
    }

    #[test]
    fn messages_wait_and_wake_and_are_given_up_on() {
        let dir = Dir::new();
        let db = Db::open(&path_for(&dir.0, "a")).unwrap();
        assert!(!db.has_jobs() && db.wake().is_none());
        db.begin().unwrap();
        assert_eq!(db.job_add(br#"{"to":"b","max_retries":1}"#, 50).unwrap(), Some(1));
        db.rollback();
        assert!(!db.has_jobs(), "a failed request sends nothing");
        db.begin().unwrap();
        assert_eq!(db.job_add(br#"{"to":"b","max_retries":1}"#, 50).unwrap(), Some(1));
        db.set_alarm(Some(70)).unwrap();
        assert!(db.commit().unwrap());
        assert_eq!((db.wake(), db.alarm()), (Some(50), Some(70)));
        let app = App::empty();
        for tries in 1..=2 {
            db.begin().unwrap();
            let mut out = vec![];
            assert!(commit(&db, None, &app, 0, &mut out));
            assert!(db.job_next().unwrap() > crate::host::now_ms(), "not again until its answer is late");
            db.commit().unwrap();
            let out = sent(out);
            assert_eq!((out.len(), out[0].id, out[0].low, out[0].tries), (1, 1, 1, tries));
            db.begin().unwrap();
            let r = settle(&db, &done(1, 503, "no \"b\" yet"), 60).unwrap();
            db.commit().unwrap();
            match (tries, r) {
                (1, Settled::Kept) => assert_eq!(db.job_next(), Some(1060)),
                (2, Settled::GivenUp(tell, _)) => {
                    let v: serde_json::Value = serde_json::from_slice(tell.body()).unwrap();
                    assert_eq!((tell.method(), &v["status"], &v["error"], &v["tries"], &v["to"]), ("UNSENT", &503.into(), &"no \"b\" yet".into(), &2.into(), &"b".into()));
                }
                _ => panic!("try {tries}"),
            }
        }
        assert_eq!((db.job_next(), db.wake()), (None, Some(70)));
        // A late answer, and one that makes no sense, change nothing.
        db.begin().unwrap();
        for r in [done(1, 200, ""), "do JOBDONE /x".into(), "do JOBDONE ".into(), "do JOBDONE /-1 200".into()] {
            assert!(matches!(settle(&db, &r, 0).unwrap(), Settled::Kept));
        }
        // An id is never used again.
        assert_eq!(db.job_add(b"{}", 0).unwrap(), Some(2));
        assert_eq!(db.job_low().unwrap(), 2);
        db.commit().unwrap();
    }

    #[test]
    fn work_never_lands_without_its_note() {
        let dir = Dir::new();
        let db = Db::open(&path_for(&dir.0, "a")).unwrap();
        db.begin().unwrap();
        // Something's wrong with the table the note goes in.
        db.hosted_write(|c| c.execute_batch("CREATE TABLE _combd_done (x)")).unwrap();
        db.commit().unwrap();
        db.begin().unwrap();
        db.hosted_write(|c| c.execute_batch("CREATE TABLE work (x)")).unwrap();
        commit(&db, Some(Note { from: "a".into(), id: 1, low: 1 }), &App::empty(), 0, &mut vec![]);
        assert!(db.commit().is_err() && !db.has("work"));
    }

    #[test]
    fn a_commit_takes_so_many() {
        let dir = Dir::new();
        let db = Db::open(&path_for(&dir.0, "a")).unwrap();
        db.begin().unwrap();
        for _ in 0..150 {
            db.job_add(b"{}", 0).unwrap();
        }
        for want in [100, 50, 0] {
            let mut out = vec![];
            commit(&db, None, &App::empty(), 0, &mut out);
            assert_eq!(out.len(), want);
        }
        for _ in 0..6 {
            db.job_add(&[b' '; 1 << 20], 0).unwrap();
        }
        let mut n = vec![];
        for _ in 0..2 {
            let mut out = vec![];
            commit(&db, None, &App::empty(), 0, &mut out);
            n.push(out.len());
        }
        assert_eq!(n, [4, 2], "4 MB at once");
        for _ in 156..MAX_WAITING {
            assert!(db.job_add(b"{}", 1).unwrap().is_some());
        }
        assert_eq!(db.job_add(b"{}", 1).unwrap(), None);
    }

    /// An object that can lose what isn't proven: its files, copied at each
    /// proof, are what a crash goes back to.
    struct Obj {
        dir: Dir,
        db: Option<Db>,
        proofs: u32,
        /// What the commits since the last proof let out.
        held: Vec<WsOut>,
    }

    impl Obj {
        fn new() -> Obj {
            let mut o = Obj { dir: Dir::new(), db: None, proofs: 0, held: vec![] };
            o.db = Some(Db::open(&o.at()).unwrap());
            let db = o.db.as_ref().unwrap();
            db.begin().unwrap();
            db.hosted_write(|c| c.execute_batch("CREATE TABLE did (msg TEXT PRIMARY KEY, n INTEGER)")).unwrap();
            db.commit().unwrap();
            o.prove();
            o
        }
        fn at(&self) -> PathBuf {
            path_for(&self.dir.0, &format!("live{}", self.proofs))
        }
        fn safe(&self) -> PathBuf {
            path_for(&self.dir.0, "safe")
        }
        fn copy(from: &Path, to: &Path) {
            for ext in ["", "-wal"] {
                let f = |p: &Path| format!("{}{ext}", p.display());
                let _ = std::fs::remove_file(f(to));
                let _ = std::fs::copy(f(from), f(to));
            }
        }
        fn prove(&mut self) -> Vec<WsOut> {
            Obj::copy(&self.at(), &self.safe());
            std::mem::take(&mut self.held)
        }
        fn crash(&mut self) {
            self.held.clear();
            self.db = None;
            self.proofs += 1; // a new name: the old one's -shm is stale
            Obj::copy(&self.safe(), &self.at());
            self.db = Some(Db::open(&self.at()).unwrap());
        }
        fn did(&self) -> std::collections::BTreeMap<String, i64> {
            self.db.as_ref().unwrap().hosted(|c| c.prepare("SELECT msg, n FROM did")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap()
        }
    }

    /// `spec/Jobs.tla`, walked at random on the real tables: messages and
    /// answers lost, repeated, and late; crashes on both sides. No message
    /// does its work twice, and one its sender heard was done has done it.
    #[test]
    fn nothing_is_lost_or_done_twice() {
        let (app, mut told_all, mut repeats) = (App::empty(), 0, 0);
        for seed in 0..60u64 {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut rnd = |n: usize| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) as usize % n
            };
            let (mut a, mut b) = (Obj::new(), Obj::new());
            let (mut net, mut answers, mut told) = (Vec::<Job>::new(), Vec::<u64>::new(), vec![]);
            let (mut held, mut made) = (Vec::<u64>::new(), 0);
            for _ in 0..150 {
                match rnd(12) {
                    0 | 1 => {
                        // A new message, and all that wait are due.
                        made += 1;
                        let db = a.db.as_ref().unwrap();
                        db.begin().unwrap();
                        db.job_add(format!("{{\"to\":\"b\",\"max_retries\":3,\"n\":{made}}}").as_bytes(), 0).unwrap();
                        db.hosted_write(|c| c.execute("UPDATE _combd_out SET due = 0", [])).unwrap();
                        commit(db, None, &app, 0, &mut a.held);
                        db.commit().unwrap();
                    }
                    2 | 3 => net.extend(sent(a.prove())),
                    4..=6 if !net.is_empty() => {
                        // One arrives (and may again).
                        let j = net[rnd(net.len())].clone();
                        let n = note_of(&req("a", &j)).unwrap();
                        let db = b.db.as_ref().unwrap();
                        db.begin().unwrap();
                        if db.job_seen(&n).unwrap() {
                            repeats += 1;
                        } else {
                            db.hosted_write(|c| c.execute("INSERT INTO did VALUES (?, 1) ON CONFLICT DO UPDATE SET n = n + 1", [String::from_utf8(j.msg).unwrap()])).unwrap();
                            commit(db, Some(n), &app, 0, &mut vec![]);
                        }
                        db.commit().unwrap();
                        held.push(j.id);
                    }
                    7 | 8 => {
                        b.prove();
                        answers.append(&mut held);
                    }
                    9 | 10 if !answers.is_empty() => {
                        let id = answers[rnd(answers.len())];
                        let ok = rnd(3) > 0;
                        let db = a.db.as_ref().unwrap();
                        db.begin().unwrap();
                        let was = db.job(id as i64).unwrap();
                        settle(db, &done(id, if ok { 200 } else { 0 }, ""), 0).unwrap();
                        db.commit().unwrap();
                        told.extend(was.filter(|_| ok).map(|(_, m)| String::from_utf8(m).unwrap()));
                    }
                    11 if rnd(2) == 0 => a.crash(),
                    11 => {
                        held.clear();
                        b.crash();
                    }
                    _ => {}
                }
                let did = b.did();
                assert!(did.values().all(|n| *n == 1), "seed {seed}: twice: {did:?}");
                assert!(told.iter().all(|m| did.contains_key(m)), "seed {seed}: lost: told {told:?}, did {did:?}");
            }
            told_all += told.len();
        }
        assert!(told_all > 200 && repeats > 200, "{told_all} done, {repeats} repeats: it hardly tried");
    }
}
