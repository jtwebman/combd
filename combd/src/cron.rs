//! Cron schedules, `minute hour day month weekday`, in UTC: what a time
//! matches, and the next time one does.
//!
//! A field is `*`, a value, a range (`1-5`), a step (`*/15`, `10-40/10`,
//! `5/20`: from 5 on), or a list of those. Months and weekdays also go by
//! name (`jan`, `mon`), and Sunday is 0 or 7. As in every cron, when both
//! the day and the weekday are given, either one matching will do.
//!
//! An app's schedules are kept by one object (`beat`), so a time comes once
//! in a fleet, whatever node dies. A run is a durable send (`jobs.rs`) to its
//! process, a `CRON` request; while that's on its way, it's still running,
//! and the next one waits. Times missed while everything was down, or while a
//! run took too long, come to one run.

use crate::builtin::{Ask, Kind};
use crate::host::{now_ms, HostState};
use crate::manifest::Process;
use crate::store::Db;
use rusqlite::params;

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// The longest gap between two times of a schedule that has any: February
/// 29, across a century that isn't a leap year (2096 to 2104).
const FAR: i64 = 8 * 366 + 1;

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// Tries after a run that failed: 1, 2, and 4 s later.
const RETRIES: u32 = 3;
/// A run's still going and its next is due: look again this much later.
const AGAIN: i64 = 5_000;

/// The process that keeps an app's schedules, there if it has any: no
/// process of the app's own can have the name. Its `Process::cron` has them
/// all, each after its process's name.
pub const PROC: &str = "~cron";

pub const KIND: Kind = Kind { name: "combd:cron", settings: "", config, check: |c| entries(c).map(|_| ()), run };

fn config(_: &std::path::Path, _: &str, p: &Process) -> Result<(Vec<u8>, u32), String> {
    Ok((p.cron.join("\n").into_bytes(), 0))
}

fn entries(config: &[u8]) -> Result<Vec<Entry>, String> {
    let text = std::str::from_utf8(config).map_err(|_| "cron: not text")?;
    text.lines()
        .map(|l| {
            let (proc, cron) = l.split_once(' ').ok_or("cron: no schedule")?;
            Schedule::parse(cron)?;
            Ok(Entry { proc: proc.into(), cron: cron.into() })
        })
        .collect()
}

/// Its alarm, a deploy or a node's start (`START`), or a run given up on.
fn run(st: &mut HostState, config: &[u8], ask: &Ask) -> Result<Vec<u8>, String> {
    if ask.method == "UNSENT" {
        let v: serde_json::Value = serde_json::from_slice(ask.body).unwrap_or_default();
        eprintln!("cron: {} of {} failed {} times, the last with {} {}", v["body"].as_str().unwrap_or(""), v["to"].as_str().unwrap_or(""), v["tries"], v["status"], v["error"].as_str().unwrap_or(""));
    }
    let db = st.db.clone().ok_or("cron: no storage")?;
    let (had, wake) = {
        let db = db.lock().unwrap();
        (db.alarm(), beat(&db, &entries(config)?, now_ms())?)
    };
    // (An alarm that fired is gone, so its next is always set.)
    if had != wake {
        st.set_alarm(wake)?;
    }
    Ok(b"200 {}".to_vec())
}

/// One schedule of one process.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub proc: String,
    pub cron: String,
}

/// Whatever woke the object, in its transaction: keep to `all` (what this
/// version of the app has), send what's due, and say when to look again.
/// A schedule that's new starts now: its past times aren't missed ones.
pub fn beat(db: &Db, all: &[Entry], now: i64) -> Result<Option<i64>, String> {
    let sql = |e: rusqlite::Error| format!("cron: {e}");
    let has = db.hosted(|c| c.query_row("SELECT count(*) FROM sqlite_schema WHERE name = '_combd_cron'", [], |r| r.get::<_, i64>(0))).map_err(sql)? > 0;
    if !has {
        db.hosted_write(|c| c.execute_batch("CREATE TABLE _combd_cron (proc TEXT NOT NULL, cron TEXT NOT NULL, next INTEGER NOT NULL, job INTEGER NOT NULL, PRIMARY KEY (proc, cron)) WITHOUT ROWID")).map_err(sql)?;
    }
    let mut had: Vec<(Entry, i64, i64)> = db
        .hosted(|c| c.prepare("SELECT proc, cron, next, job FROM _combd_cron")?.query_map([], |r| Ok((Entry { proc: r.get(0)?, cron: r.get(1)? }, r.get(2)?, r.get(3)?)))?.collect())
        .map_err(sql)?;
    for (e, ..) in had.iter().filter(|(e, ..)| !all.contains(e)) {
        db.hosted_write(|c| c.execute("DELETE FROM _combd_cron WHERE proc = ? AND cron = ?", params![e.proc, e.cron])).map_err(sql)?;
    }
    had.retain(|(e, ..)| all.contains(e));
    let mut wake: Option<i64> = None;
    for e in all {
        let after = |t: i64| Schedule::parse(&e.cron)?.next(t).ok_or(format!("{:?}: no such day", e.cron));
        let old = had.iter().find(|(x, ..)| x == e).map(|&(_, next, job)| (next, job));
        let (mut next, mut job) = match old {
            Some(o) => o,
            None => (after(now)?, 0),
        };
        let mut look = next;
        if next <= now {
            if db.job_waits(job).map_err(sql)? {
                look = now + AGAIN;
            } else {
                let body = serde_json::json!({ "cron": e.cron, "time": next }).to_string();
                let msg = serde_json::json!({ "to": e.proc, "method": "CRON", "path": "/", "body": body, "max_retries": RETRIES });
                // `None`: no room, which takes more schedules than there can be.
                job = db.job_add(msg.to_string().as_bytes(), now).map_err(sql)?.map_or(0, |id| id as i64);
                next = after(now)?;
                look = next;
            }
        }
        if old != Some((next, job)) {
            db.hosted_write(|c| c.execute("INSERT OR REPLACE INTO _combd_cron VALUES (?, ?, ?, ?)", params![e.proc, e.cron, next, job])).map_err(sql)?;
        }
        wake = Some(wake.map_or(look, |w| w.min(look)));
    }
    Ok(wake)
}

/// A bit for each value a field matches.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// Both the day and the weekday are given: either will do.
    either: bool,
}

impl Schedule {
    pub fn parse(text: &str) -> Result<Schedule, String> {
        let f: Vec<&str> = text.split_ascii_whitespace().collect();
        let [m, h, d, mo, w] = f[..] else {
            return Err(format!("{text:?}: want five fields: minute hour day month weekday"));
        };
        let weekdays = field("weekday", w, 0, 7, &DAYS, 0)?;
        let s = Schedule {
            minutes: field("minute", m, 0, 59, &[], 0)?,
            hours: field("hour", h, 0, 23, &[], 0)?,
            days: field("day", d, 1, 31, &[], 0)?,
            months: field("month", mo, 1, 12, &MONTHS, 1)?,
            weekdays: (weekdays | weekdays >> 7) & 0x7f,
            either: !d.starts_with('*') && !w.starts_with('*'),
        };
        // `0 0 30 2 *`: said now, not never.
        s.next(0).ok_or(format!("{text:?}: no such day"))?;
        Ok(s)
    }

    fn on_day(&self, day: i64) -> bool {
        let (_, month, dom) = civil(day);
        let has = |set: u64, n: i64| set >> n & 1 == 1;
        let (d, w) = (has(self.days, dom), has(self.weekdays, (day + 4).rem_euclid(7)));
        has(self.months, month) && if self.either { d || w } else { d && w }
    }

    /// The first time after `after` (ms since the epoch), on the minute.
    pub fn next(&self, after: i64) -> Option<i64> {
        let from = (after.div_euclid(MINUTE) + 1) * MINUTE;
        let first = from.div_euclid(DAY);
        for day in first..=first + FAR {
            if !self.on_day(day) {
                continue;
            }
            let start = if day == first { from.rem_euclid(DAY) / MINUTE } else { 0 };
            for h in (start / 60..24).filter(|h| self.hours >> h & 1 == 1) {
                let m0 = if h == start / 60 { start % 60 } else { 0 };
                if let Some(m) = (m0..60).find(|m| self.minutes >> m & 1 == 1) {
                    return Some(day * DAY + (h * 60 + m) * MINUTE);
                }
            }
        }
        None
    }
}

fn field(what: &str, text: &str, min: u32, max: u32, names: &[&str], base: u32) -> Result<u64, String> {
    let bad = |why: &str| format!("{what} {text:?}: {why}");
    let value = |s: &str| -> Result<u32, String> {
        if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(s)) {
            return Ok(i as u32 + base);
        }
        // Digits alone: `parse` takes a `+` too.
        let n = s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse::<u32>().ok()).flatten();
        n.filter(|n| (min..=max).contains(n)).ok_or_else(|| bad(&format!("want {min} to {max}")))
    };
    let mut set = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, Some(s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse::<u32>().ok()).flatten().filter(|s| (1..=max).contains(s)).ok_or_else(|| bad("a step is a number from 1"))?)),
            None => (part, None),
        };
        let (lo, hi) = match (range, range.split_once('-')) {
            // Not 7 as well as 0: a step would count Sunday twice.
            ("*", _) => (min, if what == "weekday" { 6 } else { max }),
            (_, Some((a, b))) => (value(a)?, value(b)?),
            (v, None) => (value(v)?, if step.is_some() { max } else { value(v)? }),
        };
        if lo > hi {
            return Err(bad("a range goes from low to high"));
        }
        for n in (lo..=hi).step_by(step.unwrap_or(1) as usize) {
            set |= 1 << n;
        }
    }
    Ok(set)
}

/// A day since the epoch as (year, month, day). Howard Hinnant's
/// `civil_from_days`.
pub fn civil(day: i64) -> (i64, i64, i64) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `2026-12-24 07:15` as ms.
    fn at(s: &str) -> i64 {
        let n: Vec<i64> = s.split(['-', ' ', ':']).map(|x| x.parse().unwrap()).collect();
        let day = (0..200_000).find(|&d| civil(d) == (n[0], n[1], n[2])).unwrap();
        day * DAY + (n[3] * 60 + n[4]) * MINUTE
    }

    fn entry(proc: &str, cron: &str) -> Entry {
        Entry { proc: proc.into(), cron: cron.into() }
    }

    /// One `beat`, as a request: what it sent (process, schedule, time), by
    /// id, and the alarm it left.
    fn beat_at(db: &Db, all: &[Entry], now: i64) -> (Vec<(i64, String, String, i64)>, Option<i64>, bool) {
        let most = |c: &rusqlite::Connection| c.query_row("SELECT coalesce(max(id), 0) FROM _combd_out", [], |r| r.get::<_, i64>(0));
        let before = db.hosted(most).unwrap_or(0);
        db.begin().unwrap();
        let wake = beat(db, all, now).unwrap();
        let wrote = db.commit().unwrap();
        let sent = db.hosted(|c| c.prepare("SELECT id, msg FROM _combd_out WHERE id > ? ORDER BY id")?.query_map([before], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?.collect::<Result<Vec<_>, _>>());
        let sent = sent.unwrap_or_default().into_iter().map(|(id, m)| {
            let v: serde_json::Value = serde_json::from_slice(&m).unwrap();
            let b: serde_json::Value = serde_json::from_str(v["body"].as_str().unwrap()).unwrap();
            assert_eq!((v["method"].as_str(), v["max_retries"].as_u64()), (Some("CRON"), Some(3)));
            (id, v["to"].as_str().unwrap().into(), b["cron"].as_str().unwrap().into(), b["time"].as_i64().unwrap())
        });
        (sent.collect(), wake, wrote)
    }

    fn answered(db: &Db, id: i64) {
        db.begin().unwrap();
        crate::jobs::settle(db, &crate::jobs::done(id as u64, 200, ""), 0).unwrap();
        db.commit().unwrap();
    }

    #[test]
    fn once_each_time_and_never_over_itself() {
        let dir = crate::store::tempdir::Dir::new();
        let db = Db::open(&crate::store::path_for(&dir.0, "a")).unwrap();
        let all = [entry("api", "*/10 * * * *"), entry("mail", "0 3 * * *")];
        let t = |s: &str| at(&format!("2026-12-24 {s}"));
        // New: nothing's due yet, and asking again changes nothing.
        assert_eq!(beat_at(&db, &all, t("02:55")), (vec![], Some(t("03:00")), true));
        assert_eq!(beat_at(&db, &all, t("02:56")), (vec![], Some(t("03:00")), false));
        // Both are due. Then neither, though they're asked at once.
        let (sent, alarm, _) = beat_at(&db, &all, t("03:00"));
        assert_eq!(sent, [(1, "api".into(), "*/10 * * * *".into(), t("03:00")), (2, "mail".into(), "0 3 * * *".into(), t("03:00"))]);
        assert_eq!(alarm, Some(t("03:10")));
        assert_eq!(beat_at(&db, &all, t("03:00")).0, []);
        // The first still runs at its next time, and the one after: it waits.
        assert_eq!(beat_at(&db, &all, t("03:10")), (vec![], Some(t("03:10") + AGAIN), false));
        assert_eq!(beat_at(&db, &all, t("03:20")).0, []);
        // It's done: the times it ran over are one run, late.
        answered(&db, 1);
        let (sent, alarm, _) = beat_at(&db, &all, t("03:21"));
        assert_eq!((sent, alarm), (vec![(3, "api".into(), "*/10 * * * *".into(), t("03:10"))], Some(t("03:30"))));
        answered(&db, 2);
        answered(&db, 3);
        // Down for two days: one run each, then on as before.
        let back = at("2026-12-26 11:11");
        let (sent, alarm, _) = beat_at(&db, &all, back);
        assert_eq!((sent.len(), alarm), (2, Some(at("2026-12-26 11:20"))));
        // A deploy drops one and brings another, whose past isn't missed.
        let new = [all[1].clone(), entry("api", "0 11 * * *")];
        assert_eq!(beat_at(&db, &new, back), (vec![], Some(at("2026-12-27 03:00")), true));
        assert_eq!(beat_at(&db, &[], back), (vec![], None, true));
    }

    #[test]
    fn days_are_the_calendars() {
        // Every day of 400 years follows the one before it.
        let (mut y, mut m, mut d) = (1970, 1, 1);
        for day in 0..146_097 {
            assert_eq!(civil(day), (y, m, d));
            let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
            let len = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][m as usize - 1];
            (y, m, d) = if d < len { (y, m, d + 1) } else if m < 12 { (y, m + 1, 1) } else { (y + 1, 1, 1) };
        }
    }

    #[test]
    fn the_next_time() {
        // 2026-12-24 is a Thursday.
        for (cron, after, next) in [
            ("* * * * *", "2026-12-24 07:15", "2026-12-24 07:16"),
            ("*/15 * * * *", "2026-12-24 07:15", "2026-12-24 07:30"),
            ("5/20 * * * *", "2026-12-24 07:46", "2026-12-24 08:05"),
            ("0 3 * * *", "2026-12-24 03:00", "2026-12-25 03:00"),
            ("30 9 * * mon-fri", "2026-12-25 09:30", "2026-12-28 09:30"),
            ("0 0 * * 7", "2026-12-24 00:00", "2026-12-27 00:00"),
            ("0 0 * * SUN", "2026-12-24 00:00", "2026-12-27 00:00"),
            ("0 0 1 jan,jul *", "2026-12-24 00:00", "2027-01-01 00:00"),
            ("0 0 31 * *", "2027-01-31 00:00", "2027-03-31 00:00"),
            ("0 0 29 2 *", "2026-12-24 00:00", "2028-02-29 00:00"),
            ("0 0 29 2 *", "2096-02-29 00:00", "2104-02-29 00:00"),
            // Either: the 1st, or a Friday.
            ("0 0 1 * fri", "2026-12-24 00:00", "2026-12-25 00:00"),
            ("0 0 1 * fri", "2027-01-29 00:00", "2027-02-01 00:00"),
            ("59 23 31 12 *", "2026-12-31 23:59", "2027-12-31 23:59"),
        ] {
            assert_eq!(Schedule::parse(cron).unwrap().next(at(after)), Some(at(next)), "{cron} after {after}");
        }
        // Seconds into a minute: the next whole one.
        assert_eq!(Schedule::parse("* * * * *").unwrap().next(at("2026-12-24 07:15") + 59_999), Some(at("2026-12-24 07:16")));
    }

    /// `next` skips nothing: checked against looking at each minute.
    #[test]
    fn nothing_is_skipped() {
        let slow = |s: &Schedule, after: i64| {
            (after.div_euclid(MINUTE) + 1..).map(|m| m * MINUTE).find(|t| {
                let m = t.rem_euclid(DAY) / MINUTE;
                s.on_day(t.div_euclid(DAY)) && s.hours >> (m / 60) & 1 == 1 && s.minutes >> (m % 60) & 1 == 1
            })
        };
        for cron in ["7,11 */5 * * *", "59 23 * * 1-5", "0 0 1,15 * *", "*/7 22-23 * * sat", "30 0 */9 * *", "0 12 13 * fri"] {
            let s = Schedule::parse(cron).unwrap();
            let mut t = at("2027-02-20 11:58");
            for _ in 0..60 {
                let n = s.next(t).unwrap();
                assert_eq!(Some(n), slow(&s, t), "{cron} after {t}");
                t = n;
            }
        }
    }

    #[test]
    fn a_bad_schedule_is_refused() {
        for bad in ["", "* * * *", "* * * * * *", "60 * * * *", "* 24 * * *", "* * 0 * *", "* * 32 * *", "* * * 13 *", "* * * * 8", "5-1 * * * *", "*/0 * * * *", "*/99 * * * *", "+5 * * * *", "-1 * * * *", "1, * * * *", ", * * * *", "a * * * *", "* * * mon *", "1-2-3 * * * *", "1/2/3 * * * *", "99999999999 * * * *", "0 0 30 2 *", "0 0 31 4,6,9,11 *", "@daily"] {
            assert!(Schedule::parse(bad).is_err(), "{bad:?}");
        }
    }
}
