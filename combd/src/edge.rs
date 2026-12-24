//! What the edge does with an answer because of how it was asked for: a HEAD
//! has no body, a copy the client still has is a 304, and a range is a part.
//! Decided here with no I/O, for static files and cells' whole answers alike
//! (a stream's cell sees the headers, and decides for itself).

use std::ops::Range;

/// How the request on a connection was asked.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Asked {
    pub get: bool,
    pub head: bool,
    pub none_match: Option<String>,
    pub range: Option<String>,
    pub if_range: Option<String>,
}

/// How an answer goes out.
#[derive(Debug, PartialEq)]
pub struct Shape {
    pub status: u16,
    /// `content-length`, unless this kind of answer has none.
    pub length: Option<usize>,
    pub content_range: Option<String>,
    /// The part of the body to send.
    pub send: Range<usize>,
}

/// `etag`: the answer's. `ranges`: parts of it may be asked for. `len`: its
/// body's.
pub fn shape(asked: &Asked, status: u16, etag: Option<&str>, ranges: bool, len: usize) -> Shape {
    // 1xx isn't an answer.
    let status = if status < 200 { 500 } else { status };
    let none = |status| Shape { status, length: None, content_range: None, send: 0..0 };
    let whole = Shape { status, length: Some(len), content_range: None, send: if asked.head { 0..0 } else { 0..len } };
    if matches!(status, 204 | 304) {
        return none(status);
    }
    if status != 200 || !(asked.get || asked.head) {
        return whole;
    }
    if let (Some(e), Some(have)) = (etag, &asked.none_match) {
        // (Weakly: `W/"x"` and `"x"` are the same thing to look at.)
        let bare = |t: &str| t.trim().trim_start_matches("W/").to_string();
        if have.trim() == "*" || have.split(',').any(|t| bare(t) == bare(e)) {
            return none(304);
        }
    }
    let Some(r) = asked.range.as_deref().filter(|_| ranges && asked.get) else { return whole };
    // `if-range`: only of the very same bytes. A date can't promise that here.
    if let Some(i) = &asked.if_range {
        if i.starts_with("W/") || etag != Some(i.trim()) {
            return whole;
        }
    }
    match range(r, len) {
        Asks::All => whole,
        Asks::Part(p) => Shape { status: 206, length: Some(p.len()), content_range: Some(format!("bytes {}-{}/{len}", p.start, p.end - 1)), send: p },
        Asks::Nothing => Shape { status: 416, length: Some(0), content_range: Some(format!("bytes */{len}")), send: 0..0 },
    }
}

#[derive(Debug, PartialEq)]
enum Asks {
    /// Not a range we take (several, another unit, nonsense): all of it, as
    /// RFC 9110 has it.
    All,
    /// Never empty.
    Part(Range<usize>),
    /// One that's past the end.
    Nothing,
}

fn range(s: &str, len: usize) -> Asks {
    let n = |s: &str| (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().unwrap_or(usize::MAX));
    let Some((a, b)) = s.trim().strip_prefix("bytes=").and_then(|r| r.split_once('-')) else { return Asks::All };
    let part = match (a.trim(), b.trim()) {
        ("", b) => n(b).map(|last| (len.saturating_sub(last), len)),
        (a, "") => n(a).map(|a| (a, len)),
        (a, b) => n(a).zip(n(b)).filter(|(a, b)| a <= b).map(|(a, b)| (a, b.saturating_add(1).min(len))),
    };
    match part {
        None => Asks::All,
        Some((a, b)) if a < b => Asks::Part(a..b),
        Some(_) => Asks::Nothing,
    }
}

/// A request's headers as a cell reads them, a `<name>: <value>` a line, the
/// name in lower case. Not those about the connection, which is combd's. What
/// combd itself says goes in `combd-...`, and a client can't.
pub fn headers(hs: &[httparse::Header], peer: Option<std::net::IpAddr>, tls: bool) -> String {
    let mut out = String::new();
    if let Some(ip) = peer {
        out += &format!("combd-client-ip: {}\n", ip.to_canonical());
    }
    out += if tls { "combd-scheme: https\n" } else { "combd-scheme: http\n" };
    for h in hs {
        let n = h.name.to_ascii_lowercase();
        // (`_` too: some read `combd_client_ip` as the same name.)
        if hop(&n) || n.replace('_', "-").starts_with("combd-") {
            continue;
        }
        // As text: some of the host's own events are read as such.
        let v = String::from_utf8_lossy(h.value);
        out += &format!("{n}: {}\n", v.trim());
    }
    out
}

/// Is it about the connection, or how a message is framed on it? Neither a
/// cell's to read nor to say.
pub fn hop(name: &str) -> bool {
    matches!(name, "connection" | "keep-alive" | "transfer-encoding" | "te" | "trailer" | "upgrade" | "expect" | "http2-settings") || name.starts_with("proxy-") || name.starts_with("sec-websocket-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(range: &str) -> Asked {
        Asked { get: true, range: Some(range.into()), ..Asked::default() }
    }

    #[test]
    fn ranges() {
        for (r, want) in [
            ("bytes=0-0", Some(0..1)),
            ("bytes=2-4", Some(2..5)),
            ("bytes=2-", Some(2..10)),
            ("bytes=-3", Some(7..10)),
            ("bytes=-99", Some(0..10)),
            ("bytes=9-99999999999999999999999", Some(9..10)),
        ] {
            let s = shape(&get(r), 200, None, true, 10);
            let want = want.unwrap();
            assert_eq!((s.status, s.length, s.content_range), (206, Some(want.len()), Some(format!("bytes {}-{}/10", want.start, want.end - 1))), "{r}");
            assert_eq!(s.send, want, "{r}");
        }
        for r in ["bytes=10-", "bytes=99-100", "bytes=-0", "bytes=99999999999999999999999-"] {
            let s = shape(&get(r), 200, None, true, 10);
            assert_eq!((s.status, s.length, s.content_range.as_deref(), s.send), (416, Some(0), Some("bytes */10"), 0..0), "{r}");
        }
        for r in ["bytes=4-2", "bytes=0-1,3-4", "bytes=", "bytes=-", "bytes=+1-2", "bytes=a-b", "items=0-1", "0-1"] {
            assert_eq!(shape(&get(r), 200, None, true, 10).status, 200, "{r}");
        }
        assert_eq!(shape(&get("bytes=0-0"), 200, None, true, 0).status, 416, "nothing to give a part of");
        // Only of a GET's 200 that takes them.
        assert_eq!(shape(&get("bytes=0-0"), 200, None, false, 10).status, 200);
        assert_eq!(shape(&get("bytes=0-0"), 404, None, true, 10), Shape { status: 404, length: Some(10), content_range: None, send: 0..10 });
        assert_eq!(shape(&Asked { get: false, ..get("bytes=0-0") }, 200, None, true, 10).status, 200);
        // Of the same bytes as the part the client has.
        for (i, st) in [("\"a\"", 206), ("\"b\"", 200), ("W/\"a\"", 200), ("Wed, 21 Oct 2015 07:28:00 GMT", 200)] {
            assert_eq!(shape(&Asked { if_range: Some(i.into()), ..get("bytes=0-0") }, 200, Some("\"a\""), true, 10).status, st, "{i}");
        }
    }

    #[test]
    fn a_copy_that_is_still_good() {
        let ask = |m: &str| Asked { get: true, none_match: Some(m.into()), ..Asked::default() };
        for (m, st) in [("\"a\"", 304), ("W/\"a\"", 304), ("\"x\", \"a\"", 304), ("*", 304), ("\"x\"", 200), ("a", 200), ("", 200)] {
            assert_eq!(shape(&ask(m), 200, Some("\"a\""), false, 10).status, st, "{m}");
        }
        assert_eq!(shape(&ask("*"), 200, None, false, 10).status, 200, "it has no tag");
        assert_eq!(shape(&ask("\"a\""), 500, Some("\"a\""), false, 10).status, 500);
        assert_eq!(shape(&Asked { get: false, ..ask("\"a\"") }, 200, Some("\"a\""), false, 10).status, 200, "a POST's answer");
        assert_eq!(shape(&Asked { range: Some("bytes=0-0".into()), ..ask("\"a\"") }, 200, Some("\"a\""), true, 10).status, 304, "before any range");
    }

    #[test]
    fn a_head_and_an_empty_answer_have_no_body() {
        let head = Asked { head: true, range: Some("bytes=0-0".into()), ..Asked::default() };
        assert_eq!(shape(&head, 200, None, true, 10), Shape { status: 200, length: Some(10), content_range: None, send: 0..0 });
        assert_eq!(shape(&head, 404, None, true, 10).send, 0..0);
        for st in [204, 304] {
            assert_eq!(shape(&Asked::default(), st, None, true, 10), Shape { status: st, length: None, content_range: None, send: 0..0 });
        }
        assert_eq!(shape(&Asked::default(), 101, None, true, 10).status, 500);
    }

    #[test]
    fn a_client_cant_speak_for_combd() {
        let h = |name, value: &'static [u8]| httparse::Header { name, value };
        let hs = [h("Cookie", b" a=b "), h("Combd-Client-IP", b"6.6.6.6"), h("COMBD_client_ip", b"6.6.6.6"), h("Connection", b"close"), h("Proxy-Authorization", b"x"), h("Sec-WebSocket-Key", b"x"), h("X-A", b"\xff"), h("Cookie", b"c=d")];
        let ip = "::ffff:1.2.3.4".parse().unwrap();
        assert_eq!(headers(&hs, Some(ip), true), "combd-client-ip: 1.2.3.4\ncombd-scheme: https\ncookie: a=b\nx-a: \u{fffd}\ncookie: c=d\n");
    }
}
