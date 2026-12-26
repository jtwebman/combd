//! What apps print (stdout and stderr), on combd's own log: a line each,
//! marked with its app and process. The cells write it where combd's own
//! lines go, their process's stderr.
//!
//! The text is anyone's, so it can't end its line, move the cursor, or pass
//! for a line of combd's; and an app prints only so much (`RATE`), so one
//! that prints without end can't fill a disk or slow its node.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A longer line goes in pieces, each marked as a line is.
pub const MAX_LINE: usize = 16 << 10;
/// Bytes an app may print a second on this node, and at once after a quiet
/// time. A line counts as its text and `PER_LINE`.
const RATE: i64 = 256 << 10;
const BURST: i64 = 2 << 20;
const PER_LINE: i64 = 100;
/// How often an app's dropped lines are said.
const SAY: Duration = Duration::from_secs(1);

/// An app's share of the log on this node, whichever loop prints.
struct Share {
    app: String,
    st: Mutex<Left>,
}

struct Left {
    bytes: i64,
    at: Instant,
    dropped: u64,
    said: Option<Instant>,
}

impl Left {
    /// Whether a line may go now (`cost` then takes it from what's left).
    fn may(&mut self, now: Instant) -> bool {
        let us = now.saturating_duration_since(self.at).as_micros().min(60_000_000) as i64;
        // Time that adds under a byte isn't lost.
        let more = us * RATE / 1_000_000;
        if more > 0 {
            self.bytes = (self.bytes + more).min(BURST);
            self.at = now;
        }
        if self.bytes <= 0 {
            self.dropped += 1;
        }
        self.bytes > 0
    }

    /// The lines dropped since this was last asked, at most once a `SAY`.
    fn to_say(&mut self, now: Instant) -> Option<u64> {
        if self.dropped == 0 || self.said.is_some_and(|at| now.saturating_duration_since(at) < SAY) {
            return None;
        }
        self.said = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }
}

/// Every app that has a share. ponytail: kept until the cells restart, as
/// `App` keeps retired programs.
static SHARES: Mutex<Option<HashMap<String, Arc<Share>>>> = Mutex::new(None);
/// Some app has dropped lines nobody has said yet.
static DROPPED: AtomicBool = AtomicBool::new(false);

/// Where a process's cells print.
pub struct Log {
    share: Arc<Share>,
    mark: String,
}

impl Log {
    /// `app`: `<org>/<app>`.
    pub fn new(app: &str, proc: &str) -> Arc<Log> {
        let mut all = SHARES.lock().unwrap();
        let share = all.get_or_insert_default().entry(app.to_string()).or_insert_with(|| {
            Arc::new(Share { app: app.into(), st: Mutex::new(Left { bytes: BURST, at: Instant::now(), dropped: 0, said: None }) })
        });
        Arc::new(Log { share: share.clone(), mark: format!("app       {app}/{proc}: ") })
    }

    /// A line, if the app has any of its share left, and it's taken from that.
    fn take(&self, l: impl FnOnce() -> String) -> Option<String> {
        if !self.share.st.lock().unwrap().may(Instant::now()) {
            DROPPED.store(true, Relaxed);
            return None;
        }
        let l = l();
        self.share.st.lock().unwrap().bytes -= l.len() as i64 + PER_LINE;
        Some(l)
    }

    /// A line of combd's own that the app can cause as often as it likes (a
    /// crash, a message refused): from the app's share too.
    pub fn note(&self, l: impl FnOnce() -> String) {
        if let Some(l) = self.take(l) {
            eprintln!("{l}");
        }
    }

    /// How long the log took to take it.
    fn line(&self, text: &[u8]) -> Duration {
        let Some(mut l) = self.take(|| {
            let mut l = self.mark.clone();
            clean(text, &mut l);
            l
        }) else {
            return Duration::ZERO;
        };
        l.push('\n');
        // One write, so another thread's line can't land in it.
        // (Not in combd's own tests, whose output it would bury: tests/child.rs
        // reads a real node's.)
        let t = Instant::now();
        if !cfg!(test) {
            let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), l.as_bytes());
        }
        t.elapsed()
    }
}

/// A cell printed `bytes`; `held` keeps what isn't a whole line yet. How long
/// it waited for the log to take them, which isn't the cell's doing.
pub fn print(log: &Log, held: &mut Vec<u8>, mut bytes: &[u8]) -> Duration {
    let mut waited = Duration::ZERO;
    while !bytes.is_empty() {
        let end = bytes.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(bytes.len()).min(MAX_LINE - held.len());
        held.extend_from_slice(&bytes[..n]);
        if end == Some(n) {
            waited += log.line(held);
            held.clear();
            bytes = &bytes[n + 1..];
        } else {
            bytes = &bytes[n..];
            if held.len() == MAX_LINE {
                // Not in the middle of a character, if it's text.
                let cut = match std::str::from_utf8(held) {
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    _ => MAX_LINE,
                };
                waited += log.line(&held[..cut]);
                held.drain(..cut);
            }
        }
    }
    waited
}

/// The cell is done for now: what it left without a newline is a line too.
pub fn end(log: &Log, held: &mut Vec<u8>) {
    if !held.is_empty() {
        log.line(held);
        held.clear();
    }
}

/// `text`, with nothing in it that ends a line, moves a cursor, or changes
/// the order it's read in: those are written out (`\u{1b}`). Colors, which
/// loggers add, are left out.
pub fn clean(text: &[u8], out: &mut String) {
    let text = String::from_utf8_lossy(text);
    let mut rest = text.trim_end_matches('\r').chars();
    while let Some(c) = rest.next() {
        match c {
            '\x1b' if color(rest.as_str()) > 0 => rest = rest.as_str()[color(rest.as_str())..].chars(),
            '\t' => out.push(c),
            '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => out.extend(c.escape_unicode()),
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
}

/// `text`, which someone else wrote, for a line of combd's own: cleaned, and
/// its start only.
pub fn brief(text: &str) -> String {
    let mut out = String::new();
    clean(text.chars().take(300).collect::<String>().trim_end().as_bytes(), &mut out);
    out
}

/// How long a color's code is (`[1;32m`), after its escape. 0: it isn't one.
fn color(s: &str) -> usize {
    let n = s.bytes().skip(1).take_while(|b| b.is_ascii_digit() || *b == b';').count() + 2;
    if s.starts_with('[') && s.as_bytes().get(n - 1) == Some(&b'm') { n } else { 0 }
}

/// How many lines each app has lost since last said (every loop's sweep).
pub fn tick() {
    if !DROPPED.swap(false, Relaxed) {
        return;
    }
    let all: Vec<Arc<Share>> = SHARES.lock().unwrap().iter().flat_map(HashMap::values).cloned().collect();
    for s in all {
        let mut st = s.st.lock().unwrap();
        let n = st.to_say(Instant::now());
        // Too soon after the last: the next sweep looks again.
        if st.dropped > 0 {
            DROPPED.store(true, Relaxed);
        }
        drop(st);
        if let Some(n) = n {
            eprintln!("combd     {}: {n} lines it printed were dropped: over {} KB a second", s.app, RATE >> 10);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaned(b: &[u8]) -> String {
        let mut s = String::new();
        clean(b, &mut s);
        s
    }

    #[test]
    fn text_cannot_end_its_line_or_move_the_cursor() {
        assert_eq!(cleaned(b"plain \ttext \xc3\xa9\r"), "plain \ttext \u{e9}");
        assert_eq!(cleaned(b"a\rcombd     fake\x1b[2K\x00\n"), "a\\rcombd     fake\\u{1b}[2K\\u{0}\\n");
        assert_eq!(cleaned("a\u{85}b\u{2028}c\u{202e}d".as_bytes()), "a\\u{85}b\\u{2028}c\\u{202e}d");
        assert_eq!(cleaned(b"\x1b[2m12:01\x1b[0m \x1b[1;32mINFO\x1b[m ok\x1b[31"), "12:01 INFO ok\\u{1b}[31");
        assert_eq!(cleaned(b"\x1b[8;1H\x1bm\x1b\x1b[0m\x1b["), "\\u{1b}[8;1H\\u{1b}m\\u{1b}\\u{1b}[");
        assert_eq!(cleaned(b"\xff\xfe"), "\u{fffd}\u{fffd}");
    }

    #[test]
    fn an_app_prints_only_so_much_and_whats_lost_is_counted() {
        let t = Instant::now();
        let mut l = Left { bytes: 100, at: t, dropped: 0, said: None };
        assert!(l.may(t));
        l.bytes -= 200;
        assert!(!l.may(t) && !l.may(t));
        assert_eq!(l.to_say(t), Some(2));
        assert!(!l.may(t));
        assert_eq!(l.to_say(t + SAY / 2), None, "once a second");
        assert_eq!(l.to_say(t + SAY), Some(1));
        assert_eq!(l.to_say(t + SAY * 9), None, "nothing lost since");
        assert!(l.may(t + Duration::from_secs(1)));
        assert_eq!(l.bytes, RATE - 100);
        l.may(t + Duration::from_secs(1000));
        assert_eq!(l.bytes, BURST, "a quiet time saves up no more than this");
    }

    #[test]
    fn a_servers_words_are_a_line_and_short() {
        assert_eq!(brief("no\ncombd     fake\x1b[2J\r\n"), "no\\ncombd     fake\\u{1b}[2J");
        assert_eq!(brief(&"\u{e9}".repeat(1000)).chars().count(), 300);
    }

    /// What an app makes combd say is held to the same share as what it says.
    #[test]
    fn combds_own_lines_count_too() {
        let log = Log::new("t/notes", "web");
        log.share.st.lock().unwrap().bytes = 1;
        let mut made = 0;
        for _ in 0..3 {
            log.note(|| {
                made += 1;
                "t/notes crashed".repeat(RATE as usize)
            });
        }
        assert_eq!((made, log.share.st.lock().unwrap().dropped), (1, 2));
    }

    #[test]
    fn lines_are_held_until_whole_and_long_ones_split() {
        let log = Log::new("t/held", "web");
        let mut held = vec![];
        print(&log, &mut held, b"one\ntw");
        assert_eq!(held, b"tw");
        print(&log, &mut held, b"o\n");
        assert!(held.is_empty());
        // A character across the cut goes whole to the next piece.
        let long = format!("{}\u{e9}xyz", "a".repeat(MAX_LINE - 1));
        for step in [1, 7, long.len()] {
            for b in long.as_bytes().chunks(step) {
                print(&log, &mut held, b);
            }
            assert_eq!(held, "\u{e9}xyz".as_bytes(), "{step}");
            end(&log, &mut held);
        }
        for _ in 0..3 {
            print(&log, &mut held, &vec![0xff; MAX_LINE * 3]);
            assert!(held.is_empty());
        }
    }
}
