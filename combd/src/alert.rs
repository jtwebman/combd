//! Alerts: `combd watch` tells someone when a node stops answering.
//!
//! Cron runs it every minute on each node. A node watches the one after it
//! (`COMBD_PUBLIC_URLS`; a node alone watches itself), from outside the
//! serving process, so a combd that can't start is still seen. Three
//! misses in a row is down: an alert then, one every hour while it lasts,
//! and one when the node answers again. (2026-11: a fleet whose nodes
//! couldn't start was down for 11 days, and nothing said so.)
//!
//! It also looks at the certificate the node serves: an alert 21 days before
//! it ends, one a day after that, a louder one at 7 days, and one when a new
//! one is there. (The arena's is renewed by hand.)
//!
//! Where alerts go: the file named by `COMBD_ALERTS` (it holds keys: mode
//! 600), one place a line, `#` for comments:
//!
//! ```text
//! forwardemail <api key> <from> <to>
//! slack <webhook url>
//! pagerduty <routing key>
//! webhook <url>
//! ```
//!
//! `combd watch test` sends a test alert to each. Without `COMBD_ALERTS`,
//! `combd watch` does nothing.

use crate::admin::fetch;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::{CertificateError, RootCertStore};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Misses in a row before a node is down: a restart for an update is one.
const MISSES: u32 = 3;
/// How often to say it's still down.
const AGAIN_S: u64 = 3600;
/// How long an alert may take to send. (Longer in the tests, as
/// `s3::CONNECT` is.)
const SEND: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });
const DAY_S: u64 = 86_400;
/// A certificate this near its end: say so, then again every day.
const CERT_SOON_S: u64 = 21 * DAY_S;
/// This near, it's urgent: say so at once, louder.
const CERT_URGENT_S: u64 = 7 * DAY_S;

#[derive(Debug, PartialEq)]
pub enum Sink {
    ForwardEmail { key: String, from: String, to: String },
    Slack(String),
    PagerDuty(String),
    Webhook(String),
}

pub struct Alert {
    /// The same for a node's down and its up: PagerDuty closes by it.
    pub key: String,
    pub up: bool,
    /// Not down yet, but it will be (a certificate near its end).
    pub warning: bool,
    pub subject: String,
    pub text: String,
}

pub fn parse(file: &str) -> Result<Vec<Sink>, String> {
    let mut out = vec![];
    for l in file.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let w: Vec<&str> = l.split_whitespace().collect();
        let url = |u: &str| if u.starts_with("https://") || u.starts_with("http://") { Ok(u.to_string()) } else { Err(format!("{}: want a URL, not {u:?}", w[0])) };
        out.push(match w[..] {
            ["forwardemail", key, from, to] => Sink::ForwardEmail { key: key.into(), from: from.into(), to: to.into() },
            ["slack", u] => Sink::Slack(url(u)?),
            ["pagerduty", key] => Sink::PagerDuty(key.into()),
            ["webhook", u] => Sink::Webhook(url(u)?),
            // Not the line: it may hold a key.
            _ => return Err(format!("{}: want `forwardemail <key> <from> <to>`, `slack <url>`, `pagerduty <key>`, or `webhook <url>`", w[0])),
        });
    }
    if out.is_empty() {
        return Err("no place to send alerts".into());
    }
    Ok(out)
}

impl Sink {
    fn name(&self) -> &'static str {
        match self {
            Sink::ForwardEmail { .. } => "forwardemail",
            Sink::Slack(_) => "slack",
            Sink::PagerDuty(_) => "pagerduty",
            Sink::Webhook(_) => "webhook",
        }
    }

    /// The POST that tells this place: (url, headers, body).
    fn request(&self, a: &Alert) -> (String, String, String) {
        let severity = if a.warning { "warning" } else { "critical" };
        let json_to = |url: &str, v: serde_json::Value| (url.to_string(), "content-type: application/json\r\n".to_string(), v.to_string());
        match self {
            Sink::ForwardEmail { key, from, to } => {
                let enc = |s: &str| crate::s3::enc(s, false);
                let head = format!("authorization: Basic {}\r\ncontent-type: application/x-www-form-urlencoded\r\n", crate::ws::base64(format!("{key}:").as_bytes()));
                ("https://api.forwardemail.net/v1/emails".into(), head, format!("from={}&to={}&subject={}&text={}", enc(from), enc(to), enc(&a.subject), enc(&a.text)))
            }
            Sink::Slack(url) => json_to(url, json!({ "text": format!("*{}*\n{}", a.subject, a.text) })),
            Sink::PagerDuty(key) => json_to(
                "https://events.pagerduty.com/v2/enqueue",
                json!({
                    "routing_key": key,
                    "event_action": if a.up { "resolve" } else { "trigger" },
                    "dedup_key": a.key,
                    "payload": { "summary": a.subject, "source": a.key, "severity": severity, "custom_details": { "text": a.text } },
                }),
            ),
            Sink::Webhook(url) => json_to(url, json!({ "key": a.key, "state": if a.up { "up" } else { "down" }, "severity": severity, "subject": a.subject, "text": a.text })),
        }
    }

    fn send(&self, a: &Alert) -> Result<(), String> {
        let (url, headers, body) = self.request(a);
        match fetch("POST", &url, &headers, body.as_bytes(), SEND)? {
            (200..=299, _) => Ok(()),
            (status, body) => Err(format!("HTTP {status}: {}", body.chars().take(200).collect::<String>())),
        }
    }
}

/// Send `a` everywhere. True if it reached at least one place.
pub fn tell<'a>(sinks: impl IntoIterator<Item = &'a Sink>, a: &Alert) -> bool {
    let mut told = false;
    for s in sinks {
        match s.send(a) {
            Ok(()) => told = true,
            Err(e) => eprintln!("combd     watch: {} didn't take the alert: {e}", s.name()),
        }
    }
    told
}

/// What a watcher remembers between runs. All 0: the node is up.
#[derive(Debug, Default, PartialEq, Clone, Copy)]
struct State {
    /// Checks missed in a row.
    misses: u32,
    /// When the first of them was (Unix seconds).
    since: u64,
    /// When we last said it's down (0: not yet).
    told: u64,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum What {
    Down,
    Still,
    Up,
}

/// One check's result: the new state, and what to say, if anything. The
/// caller sets `told` once a Down or Still is sent, and keeps the old state
/// if an Up isn't, so either is tried again on the next run.
fn step(st: State, ok: bool, now: u64) -> (State, Option<What>) {
    if ok {
        return (State::default(), (st.told > 0).then_some(What::Up));
    }
    let st = State { misses: st.misses + 1, since: if st.misses == 0 { now } else { st.since }, told: st.told };
    let what = match st.told {
        _ if st.misses < MISSES => None,
        0 => Some(What::Down),
        t if now.saturating_sub(t) >= AGAIN_S => Some(What::Still),
        _ => None,
    };
    (st, what)
}

/// What a watcher remembers of a certificate near its end between runs.
/// All 0: it's good for a while.
#[derive(Debug, Default, PartialEq, Clone, Copy)]
struct Cert {
    /// When we last said it's near (Unix seconds; 0: not yet).
    told: u64,
    /// We said it's urgent.
    urgent: bool,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Near {
    Soon,
    Urgent,
    Renewed,
}

/// A certificate that ends at `ends`: what to say, if anything, and the
/// state once it's said. (If it isn't sent, the caller keeps the old state,
/// so it's tried again on the next run.)
fn cert_step(was: Cert, ends: u64, now: u64) -> Option<(Cert, Near)> {
    let left = ends.saturating_sub(now);
    if left > CERT_SOON_S {
        return (was.told > 0).then_some((Cert::default(), Near::Renewed));
    }
    let urgent = left <= CERT_URGENT_S;
    let due = was.told == 0 || (urgent && !was.urgent) || now.saturating_sub(was.told) >= DAY_S;
    due.then_some((Cert { told: now, urgent }, if urgent { Near::Urgent } else { Near::Soon }))
}

/// When the certificate served at `url` ends (Unix seconds): the last moment
/// its chain is good, checked against `roots` as any client would. `None`: a
/// plain http URL has none.
fn cert_ends(url: &str, roots: Arc<RootCertStore>, t: Duration) -> Result<Option<u64>, String> {
    let (mut s, tls, host, _) = crate::admin::dial(url, t)?;
    if !tls {
        return Ok(None);
    }
    let e = |e: &dyn std::fmt::Display| format!("{url}: {e}");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = WebPkiServerVerifier::builder_with_provider(roots.clone(), provider.clone()).build().map_err(|x| e(&x))?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().map_err(|x| e(&x))?.with_root_certificates(roots).with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(|x| e(&x))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(cfg), name.clone()).map_err(|x| e(&x))?;
    while conn.is_handshaking() {
        if let Err(x) = conn.complete_io(&mut s) {
            // Ended already: the refusal says when.
            return x.get_ref().and_then(|x| x.downcast_ref()).and_then(ended).map(Some).ok_or_else(|| e(&x));
        }
    }
    let (cert, rest) = conn.peer_certificates().and_then(|c| c.split_first()).ok_or_else(|| e(&"no certificate"))?;
    // Checked as if it were long past, it's refused, with when it ended.
    // Then as of that moment: something it hangs from may end before it.
    let mut at = u64::MAX;
    loop {
        match verifier.verify_server_cert(cert, rest, &name, &[], UnixTime::since_unix_epoch(Duration::from_secs(at))) {
            Ok(_) => return Ok(Some(at)),
            Err(x) => at = ended(&x).filter(|&t| t < at).ok_or_else(|| e(&x))?,
        }
    }
}

/// When the certificate `e` refuses ended, if that's why.
fn ended(e: &rustls::Error) -> Option<u64> {
    match e {
        rustls::Error::InvalidCertificate(CertificateError::ExpiredContext { not_after, .. }) => Some(not_after.as_secs()),
        _ => None,
    }
}

/// The certificate node `n` serves at `url`: say when it's near its end, and
/// when it's renewed. One that can't be read says nothing: the node doesn't
/// answer then either, and that has its own alert.
fn watch_cert(sinks: &[Sink], me: u32, n: u32, url: &str, state: &Path, now: u64) -> Result<(), String> {
    let Ok(Some(ends)) = cert_ends(url, Arc::new(crate::s3::roots()), Duration::from_secs(5)) else { return Ok(()) };
    let was = std::fs::read_to_string(state).ok().and_then(|s| {
        let (told, urgent) = s.trim().split_once(' ')?;
        Some(Cert { told: told.parse().ok()?, urgent: urgent == "1" })
    });
    let was = was.unwrap_or_default();
    let Some((st, near)) = cert_step(was, ends, now) else { return Ok(()) };
    if tell_cert(sinks, me, n, url, was, near, ends, now) {
        std::fs::write(state, format!("{} {}\n", st.told, st.urgent as u8)).map_err(|e| format!("{}: {e}", state.display()))?;
    }
    Ok(())
}

/// Say it. True if it reached at least one place.
#[allow(clippy::too_many_arguments)]
fn tell_cert(sinks: &[Sink], me: u32, n: u32, url: &str, was: Cert, near: Near, ends: u64, now: u64) -> bool {
    let when = if ends > now { format!("ends in {}", lasted(ends - now)) } else { format!("ended {} ago", lasted(now - ends)) };
    let then = "Once it ends, browsers and other clients refuse the node. This comes every day until a new one is there.";
    let (subject, text) = match near {
        Near::Soon => (format!("combd: node {n}'s certificate {when}"), format!("The certificate {url} serves {when}. {then} Seen from node {me}.")),
        Near::Urgent => (format!("combd: URGENT: node {n}'s certificate {when}"), format!("The certificate {url} serves {when}. Renew it now. {then} Seen from node {me}.")),
        Near::Renewed => (format!("combd: node {n} has a new certificate"), format!("The certificate {url} serves now {when}. Seen from node {me}.")),
    };
    // Urgent has its own key: PagerDuty keeps an open incident's urgency,
    // so the same one would stay a warning.
    let key = |urgent: bool| format!("combd node {n} {url} certificate{}", if urgent { ", urgent" } else { "" });
    let up = near == Near::Renewed;
    let urgent = near == Near::Urgent || (up && was.urgent);
    let a = Alert { key: key(urgent), up, warning: !urgent, subject, text };
    let told = tell(sinks, &a);
    // And the first one, opened while it was only near, closes with it.
    if told && up && was.urgent {
        tell(sinks.iter().filter(|s| matches!(s, Sink::PagerDuty(_))), &Alert { key: key(false), ..a });
    }
    told
}

fn lasted(s: u64) -> String {
    let (n, unit) = match s {
        0..=5399 => ((s / 60).max(1), "minute"),
        5400..=172_799 => ((s + 1800) / 3600, "hour"),
        _ => ((s + 43_200) / 86_400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// `combd watch`: check the node after this one, and its certificate, and
/// say what changed.
pub fn watch(test: bool) -> Result<(), String> {
    let Ok(file) = std::env::var("COMBD_ALERTS") else {
        return if test { Err("set COMBD_ALERTS to the file that says where alerts go".into()) } else { Ok(()) };
    };
    let sinks = parse(&std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?).map_err(|e| format!("{file}: {e}"))?;
    let me: u32 = std::env::var("COMBD_NODE").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    if test {
        let a = Alert { key: format!("combd test from node {me}"), up: false, warning: false, subject: format!("combd: a test alert from node {me}"), text: "Sent by `combd watch test`. Nothing is down.".into() };
        let bad: Vec<String> = sinks.iter().filter_map(|s| s.send(&a).err().map(|e| format!("{}: {e}", s.name()))).collect();
        // PagerDuty opened an incident for it: close it.
        let _ = tell(sinks.iter().filter(|s| matches!(s, Sink::PagerDuty(_))), &Alert { up: true, ..a });
        return if bad.is_empty() { Ok(println!("combd     watch: the test alert went everywhere")) } else { Err(bad.join("; ")) };
    }
    let cfg = crate::http::Config::from_env();
    let (n, url) = cfg.public.range(me + 1..).next().or(cfg.public.iter().next()).ok_or("no node to watch: set COMBD_PUBLIC_URLS")?;
    let url = url.trim_end_matches('/');
    let state = cfg.data.join("watch");
    let was = std::fs::read_to_string(&state).ok().and_then(|s| {
        let mut w = s.split_whitespace().map(str::parse::<u64>);
        Some(State { misses: w.next()?.ok()? as u32, since: w.next()?.ok()?, told: w.next()?.ok()? })
    });
    let was = was.unwrap_or_default();
    let now = crate::host::now_ms() as u64 / 1000;
    let (ok, why) = match fetch("GET", &format!("{url}/_combd/ping"), "", b"", Duration::from_secs(5)) {
        Ok((200, _)) => (true, String::new()),
        Ok((status, _)) => (false, format!("HTTP {status}")),
        Err(e) => (false, e),
    };
    let (mut st, what) = step(was, ok, now);
    if let Some(what) = what {
        let down = lasted(now.saturating_sub(was.since.max(st.since)));
        let (subject, text) = match what {
            What::Down => (format!("combd: node {n} is down"), format!("{url} has not answered for {down} ({why}). Seen from node {me}. This comes every hour until it answers.")),
            What::Still => (format!("combd: node {n} is still down, {down}"), format!("{url} has not answered for {down} ({why}). Seen from node {me}.")),
            What::Up => (format!("combd: node {n} is back up"), format!("{url} answers again, after {down}. Seen from node {me}.")),
        };
        match (tell(&sinks, &Alert { key: format!("combd node {n} {url}"), up: ok, warning: false, subject, text }), ok) {
            (true, false) => st.told = now,
            (false, true) => st = was,
            _ => {}
        }
    }
    if st != was {
        std::fs::write(&state, format!("{} {} {}\n", st.misses, st.since, st.told)).map_err(|e| format!("{}: {e}", state.display()))?;
    }
    watch_cert(&sinks, me, *n, url, &cfg.data.join("watch-cert"), now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Down after three misses, again each hour, up once, and nothing for a
    /// blip; an alert that didn't go out is tried again.
    #[test]
    fn down_hourly_and_up() {
        let mut st = State::default();
        let mut said = vec![];
        // (seconds, did the node answer, did the alert go out)
        let runs = [(0, false, true), (60, false, true), (120, false, false), (180, false, true), (240, false, true), (3720, false, true), (3780, false, true), (7380, false, true), (7440, true, false), (7500, true, true), (7560, true, true), (7620, false, true), (7680, true, true)];
        for (now, ok, sent) in runs {
            let was = st;
            let (next, what) = step(st, ok, now);
            st = next;
            if let Some(w) = what {
                said.push((now, w, sent));
                match (sent, ok) {
                    (true, false) => st.told = now,
                    (false, true) => st = was,
                    _ => {}
                }
            }
        }
        use What::*;
        assert_eq!(said, [(120, Down, false), (180, Down, true), (3780, Still, true), (7380, Still, true), (7440, Up, false), (7500, Up, true)]);
        assert_eq!(st, State::default());
    }

    #[test]
    fn the_file_and_each_request() {
        let sinks = parse("# where alerts go\nforwardemail k3y alerts@example.com me@example.com\n\nslack https://hooks.slack.com/services/T/B/x\npagerduty r0ute\nwebhook http://10.0.0.5/hook\n").unwrap();
        assert_eq!(sinks.len(), 4);
        for bad in ["", "# nothing", "slack hooks.slack.com/x", "email a b c", "forwardemail k3y from"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(!parse("forwardemail s3cret from").unwrap_err().contains("s3cret"), "a bad line's key isn't printed");
        let a = Alert { key: "combd node 1 https://n1".into(), up: false, warning: false, subject: "combd: node 1 is down".into(), text: "no answer & more".into() };
        let (url, head, body) = sinks[0].request(&a);
        assert_eq!(url, "https://api.forwardemail.net/v1/emails");
        assert!(head.contains("authorization: Basic azN5Og==\r\n"), "{head}");
        assert_eq!(body, "from=alerts%40example.com&to=me%40example.com&subject=combd%3A%20node%201%20is%20down&text=no%20answer%20%26%20more");
        let json = |i: usize, a: &Alert| serde_json::from_str::<serde_json::Value>(&sinks[i].request(a).2).unwrap();
        assert_eq!(json(1, &a)["text"], "*combd: node 1 is down*\nno answer & more");
        assert_eq!((json(2, &a)["event_action"].as_str(), json(2, &a)["routing_key"].as_str()), (Some("trigger"), Some("r0ute")));
        assert_eq!((json(2, &a)["payload"]["severity"].as_str(), json(3, &a)["severity"].as_str()), (Some("critical"), Some("critical")));
        let a = Alert { warning: true, ..a };
        assert_eq!((json(2, &a)["payload"]["severity"].as_str(), json(3, &a)["severity"].as_str()), (Some("warning"), Some("warning")));
        let up = Alert { up: true, ..a };
        assert_eq!(json(2, &up)["event_action"], "resolve");
        assert_eq!(json(2, &up)["dedup_key"], "combd node 1 https://n1");
        assert_eq!(json(3, &up)["state"], "up");
    }

    /// A webhook really gets the POST, and an answer that isn't 2xx is a failure.
    #[test]
    fn a_webhook_gets_it() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/hook", l.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let mut got = vec![];
            for status in ["200 OK", "500 No"] {
                let (mut s, _) = l.accept().unwrap();
                let mut buf = vec![];
                let mut b = [0u8; 4096];
                // The head, then as much body as its content-length says.
                loop {
                    let n = s.read(&mut b).unwrap();
                    assert!(n > 0, "it closed before its body was all here");
                    buf.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                        if body.len() >= len {
                            got.push(text);
                            break;
                        }
                    }
                }
                s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno").as_bytes()).unwrap();
            }
            got
        });
        let a = Alert { key: "k".into(), up: false, warning: false, subject: "s".into(), text: "t".into() };
        let sinks = [Sink::Webhook(url)];
        assert!(tell(&sinks, &a));
        assert!(!tell(&sinks, &a), "a 500 isn't told");
        let got = t.join().unwrap();
        assert!(got[0].starts_with("POST /hook HTTP/1.1\r\n") && got[0].contains("content-type: application/json\r\n") && got[0].ends_with(r#""text":"t"}"#), "{}", got[0]);
    }

    /// 21 days before it ends, then daily; at 7 days at once, then daily;
    /// after its end too; and once when it's renewed. What isn't sent is
    /// tried again.
    #[test]
    fn a_certificate_near_its_end() {
        use Near::*;
        let (day, ends) = (DAY_S, 100 * DAY_S);
        let mut st = Cert::default();
        let mut said = vec![];
        // (now, when the one it serves ends, did the alert go out)
        let runs = [
            (78 * day, ends, true),
            (79 * day, ends, false),
            (79 * day + 60, ends, true),
            (79 * day + 120, ends, true),
            (80 * day, ends, true),
            (80 * day + 60, ends, true),
            (92 * day + 3600, ends, true),
            (93 * day, ends, false),
            (93 * day + 60, ends, true),
            (93 * day + 120, ends, true),
            (94 * day + 60, ends, true),
            (101 * day, ends, true),
            (101 * day + 60, 190 * day, false),
            (101 * day + 120, 190 * day, true),
            (101 * day + 180, 190 * day, true),
        ];
        for (now, ends, sent) in runs {
            if let Some((next, near)) = cert_step(st, ends, now) {
                said.push((now, near, sent));
                if sent {
                    st = next;
                }
            }
        }
        let want = [
            (79 * day, Soon, false),
            (79 * day + 60, Soon, true),
            (80 * day + 60, Soon, true),
            (92 * day + 3600, Soon, true),
            (93 * day, Urgent, false),
            (93 * day + 60, Urgent, true),
            (94 * day + 60, Urgent, true),
            (101 * day, Urgent, true),
            (101 * day + 60, Renewed, false),
            (101 * day + 120, Renewed, true),
        ];
        assert_eq!(said, want);
        assert_eq!(st, Cert::default());
    }

    /// A server with a certificate from its own CA: (its URL, the CA as roots).
    /// `days`: when its certificate, and the CA between it and the root, end,
    /// in days from now. It takes one connection.
    fn serves(days: (i64, i64)) -> (String, Arc<RootCertStore>) {
        let ends = |d: i64| (std::time::SystemTime::now() + Duration::from_secs(400 * DAY_S) - Duration::from_secs(((400 - d) as u64) * DAY_S)).into();
        let ca = || {
            let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            (p, rcgen::KeyPair::generate().unwrap())
        };
        let (mut root, root_key) = ca();
        root.distinguished_name.push(rcgen::DnType::CommonName, "root");
        let root = root.self_signed(&root_key).unwrap();
        let (mut mid, mid_key) = ca();
        mid.distinguished_name.push(rcgen::DnType::CommonName, "between");
        mid.not_after = ends(days.1);
        let mid = mid.signed_by(&mid_key, &root, &root_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        leaf.not_after = ends(days.0);
        let leaf = leaf.signed_by(&key, &mid, &mid_key).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(root.der().clone()).unwrap();
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone(), mid.der().clone()], rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into())
            .unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/x", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut c = rustls::ServerConnection::new(Arc::new(cfg)).unwrap();
            while c.is_handshaking() && c.complete_io(&mut s).is_ok() {}
        });
        (url, Arc::new(roots))
    }

    /// The end is the served chain's own, near or past, whichever of its
    /// certificates ends first; one no root vouches for is refused.
    #[test]
    fn when_a_served_certificate_ends() {
        let t = Duration::from_secs(60);
        let left = |days| {
            let (url, roots) = serves(days);
            let ends = cert_ends(&url, roots, t).unwrap().unwrap() as i64;
            (ends - (crate::host::now_ms() / 1000) as i64 + DAY_S as i64 / 2).div_euclid(DAY_S as i64)
        };
        assert_eq!(left((15, 300)), 15);
        assert_eq!(left((90, 5)), 5, "the one between ends first");
        assert_eq!(left((-3, 300)), -3, "ended already");
        let (url, _) = serves((90, 300));
        let (_, other) = serves((90, 300));
        assert!(cert_ends(&url, other, t).is_err(), "another CA's");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_eq!(cert_ends(&format!("http://{}", l.local_addr().unwrap()), Arc::new(RootCertStore::empty()), t), Ok(None), "plain http has none");
    }

    /// PagerDuty's two incidents (near, urgent) are told apart, and a
    /// renewal says so once elsewhere.
    #[test]
    fn a_certificates_alerts() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sinks = [Sink::Webhook(format!("http://{}/hook", l.local_addr().unwrap()))];
        let t = std::thread::spawn(move || {
            (0..3)
                .map(|_| {
                    let (mut s, _) = l.accept().unwrap();
                    let (mut buf, mut b) = (String::new(), [0u8; 4096]);
                    while !buf.ends_with('}') {
                        let n = s.read(&mut b).unwrap();
                        assert!(n > 0, "it closed before its body was all here");
                        buf.push_str(&String::from_utf8_lossy(&b[..n]));
                    }
                    s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").unwrap();
                    serde_json::from_str::<serde_json::Value>(buf.split_once("\r\n\r\n").unwrap().1).unwrap()
                })
                .collect::<Vec<_>>()
        });
        let day = DAY_S;
        let near = Cert { told: 1, urgent: false };
        assert!(tell_cert(&sinks, 0, 1, "https://n1", Cert::default(), Near::Soon, 120 * day, 100 * day));
        assert!(tell_cert(&sinks, 0, 1, "https://n1", near, Near::Urgent, 120 * day, 121 * day));
        assert!(tell_cert(&sinks, 0, 1, "https://n1", Cert { urgent: true, ..near }, Near::Renewed, 210 * day, 121 * day));
        let got = t.join().unwrap();
        let of = |i: usize| ["key", "state", "severity", "subject"].map(|k| got[i][k].as_str().unwrap().to_string());
        assert_eq!(of(0), ["combd node 1 https://n1 certificate", "down", "warning", "combd: node 1's certificate ends in 20 days"]);
        assert_eq!(of(1), ["combd node 1 https://n1 certificate, urgent", "down", "critical", "combd: URGENT: node 1's certificate ended 24 hours ago"]);
        assert_eq!(of(2), ["combd node 1 https://n1 certificate, urgent", "up", "critical", "combd: node 1 has a new certificate"]);
    }

    #[test]
    fn how_long() {
        assert_eq!([lasted(20), lasted(170), lasted(3600), lasted(7300), lasted(11 * 86_400 + 5000)], ["1 minute", "2 minutes", "60 minutes", "2 hours", "11 days"]);
    }
}
