//! What passes between the edge and a cell: a request (`CellReq`) and its
//! answer (`Reply`). Bodies are bytes, any bytes.
//!
//! An answer's status, headers, and body are fields of their own, so a body
//! can't be taken for headers. On the line and on the wire they're one run
//! of bytes (`Reply::pack`), the same as before 0.2, so nodes of both
//! versions understand each other while a fleet updates.

/// A request as a cell reads it: `<kind> <METHOD> <path>[ <body>]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CellReq(pub Vec<u8>);

impl CellReq {
    /// `line`, then the body if there is one.
    pub fn new(line: String, body: &[u8]) -> CellReq {
        let mut b = line.into_bytes();
        if !body.is_empty() {
            b.reserve_exact(1 + body.len());
            b.push(b' ');
            b.extend_from_slice(body);
        }
        CellReq(b)
    }

    pub fn starts_with(&self, s: &str) -> bool {
        self.0.starts_with(s.as_bytes())
    }

    /// What's after `s`, if it starts with it and the rest is text (what the
    /// host's own events are).
    pub fn after(&self, s: &str) -> Option<&str> {
        std::str::from_utf8(self.0.strip_prefix(s.as_bytes())?).ok()
    }

    /// `GET`, `ALARM`, `WSMSG`...
    pub fn method(&self) -> &str {
        self.0.split(|&b| b == b' ').nth(1).and_then(|m| std::str::from_utf8(m).ok()).unwrap_or("")
    }

    /// As text, for a module that doesn't say it takes bytes: what isn't
    /// UTF-8 is replaced (as every request's was before 0.2).
    pub fn into_text(self) -> CellReq {
        match String::from_utf8(self.0) {
            Ok(s) => CellReq(s.into_bytes()),
            Err(e) => CellReq(String::from_utf8_lossy(e.as_bytes()).into_owned().into_bytes()),
        }
    }
}

impl From<String> for CellReq {
    fn from(s: String) -> CellReq {
        CellReq(s.into_bytes())
    }
}

impl From<&str> for CellReq {
    fn from(s: &str) -> CellReq {
        CellReq(s.as_bytes().to_vec())
    }
}

/// An answer. `head` is its headers, a `<name>: <value>` a line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Reply {
        Reply { status, head: String::new(), body: body.into() }
    }

    /// The host's own answer with headers (a cell's go through `from_cell`).
    pub fn with_head(status: u16, head: &str, body: impl Into<Vec<u8>>) -> Reply {
        Reply { status, head: head.into(), body: body.into() }
    }

    /// A cell's answer: `<code> <body>`, or with headers,
    /// `<code>\n<name>: <value>\n...\n\n<body>`. Only safe headers get
    /// through: never one that frames the message (`content-length`,
    /// `connection`...), so a cell can't split a response.
    pub fn from_cell(mut a: Vec<u8>) -> Reply {
        let status = status_of(&a);
        if a.get(3) != Some(&b'\n') {
            a.drain(..a.len().min(4));
            return Reply { status, head: String::new(), body: a };
        }
        let end = a[4..].windows(2).position(|w| w == b"\n\n").map(|i| 4 + i);
        let head = safe_head(&String::from_utf8_lossy(&a[4..end.unwrap_or(a.len())]));
        a.drain(..end.map_or(a.len(), |i| i + 2));
        Reply { status, head, body: a }
    }

    /// Everything but the status, as one run of bytes: the body, or
    /// `\0<headers>\0<body>`. A body that begins with a `\0` of its own goes
    /// behind empty headers, or it would be read as some.
    pub fn pack(&self, out: &mut Vec<u8>) {
        if !self.head.is_empty() || self.body.first() == Some(&0) {
            out.push(0);
            out.extend_from_slice(self.head.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(&self.body);
    }

    pub fn packed(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.head.len() + self.body.len() + 2);
        self.pack(&mut v);
        v
    }

    pub fn unpack(status: u16, packed: &[u8]) -> Reply {
        let (head, body) = parts(packed);
        Reply { status, head: head.into(), body: body.to_vec() }
    }

    /// `unpack`, for what the cells' process says: it runs anyone's code, so
    /// its headers are checked again here.
    pub fn unpack_checked(status: u16, packed: &[u8]) -> Reply {
        let (head, body) = parts(packed);
        Reply { status, head: safe_head(head), body: body.to_vec() }
    }
}

/// The host's own answers, which are text: `(500, "{...}")`.
impl<B: Into<Vec<u8>>> From<(u16, B)> for Reply {
    fn from((status, body): (u16, B)) -> Reply {
        Reply::new(status, body)
    }
}

/// The status a cell's answer begins with (500 if it has none).
pub fn status_of(a: &[u8]) -> u16 {
    a.get(..3).and_then(|c| std::str::from_utf8(c).ok()).and_then(|c| c.parse().ok()).unwrap_or(500)
}

/// A packed answer's headers and body, where they lie.
pub fn parts(packed: &[u8]) -> (&str, &[u8]) {
    let split = packed.strip_prefix(b"\0").and_then(|r| Some(r.split_at(r.iter().position(|&b| b == 0)?)));
    match split.and_then(|(head, body)| Some((std::str::from_utf8(head).ok()?, &body[1..]))) {
        Some((head, body)) => (head, body),
        None => ("", packed),
    }
}

/// Only the headers a cell may set, tidied, a line each.
pub fn safe_head(head: &str) -> String {
    head.lines().filter_map(safe_header).collect::<Vec<_>>().join("\n")
}

/// A header a cell may set, tidied, or `None`.
fn safe_header(l: &str) -> Option<String> {
    let (n, v) = l.split_once(':')?;
    let (n, v) = (n.trim().to_ascii_lowercase(), v.trim());
    let allowed = matches!(n.as_str(), "content-type" | "cache-control" | "location" | "set-cookie" | "etag" | "last-modified" | "vary") || n.starts_with("access-control-");
    let named = n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (allowed && named && !v.contains(['\r', '\n', '\0'])).then(|| format!("{n}: {v}"))
}

/// Several requests (or answers) as one, for `handle_batch`: each is its
/// length in bytes, a newline, then itself.
pub fn frame<P: AsRef<[u8]>>(parts: &[P]) -> Vec<u8> {
    let mut b = Vec::with_capacity(parts.iter().map(|p| p.as_ref().len() + 8).sum());
    for p in parts {
        b.extend_from_slice(p.as_ref().len().to_string().as_bytes());
        b.push(b'\n');
        b.extend_from_slice(p.as_ref());
    }
    b
}

/// `frame` undone: exactly `n` parts, or why not.
pub fn unframe(b: &[u8], n: usize) -> Result<Vec<Vec<u8>>, String> {
    let mut parts = Vec::with_capacity(n);
    let mut rest = b;
    while !rest.is_empty() {
        let at = rest.iter().position(|&b| b == b'\n').ok_or("handle_batch: an answer without its length")?;
        let len: usize = std::str::from_utf8(&rest[..at]).ok().and_then(|l| l.parse().ok()).ok_or("handle_batch: a bad length")?;
        let after = &rest[at + 1..];
        parts.push(after.get(..len).ok_or("handle_batch: an answer shorter than its length")?.to_vec());
        rest = &after[len..];
    }
    if parts.len() != n {
        return Err(format!("handle_batch: {} answers for {n} requests", parts.len()));
    }
    Ok(parts)
}

impl AsRef<[u8]> for CellReq {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever a cell answers, only the allowed headers come out, and its
    /// body is its body: one that looks like the packed headers (`\0...\0`)
    /// too. (An app echoing `\0content-length: 0\0HTTP/1.1 200...` once let
    /// its visitor write headers, and split the response.)
    #[test]
    fn a_body_never_becomes_headers() {
        let bodies: [&[u8]; 9] = [b"\0set-cookie: a=b\0hi", b"\0content-length: 0\0HTTP/1.1 200 OK\r\n\r\nx", b"\0", b"\0\0", b"\0\0a\0b", b"a\0b\0", b"", b"\xff\xfe\0", b"\n\nx"];
        for body in bodies {
            for (head, kept) in [
                ("200 ", ""),
                ("200\n\n\n", ""),
                ("200\ncontent-length: 1\n\n", ""),
                ("200\netag: x\n\n", "etag: x"),
                ("200\naccess-control-a\0b: x\naccess-control-a\rb: x\n\n", ""),
            ] {
                // `\n` then `\n\n` ends the headers one earlier than meant.
                if head == "200\n\n\n" && body.starts_with(b"\n") {
                    continue;
                }
                let r = Reply::from_cell([head.as_bytes(), body].concat());
                assert_eq!((r.status, r.head.as_str(), &r.body[..]), (200, kept, body), "{head:?}");
                assert_eq!(parts(&r.packed()), (kept, body), "packed: {head:?} {body:?}");
                assert_eq!(Reply::unpack(200, &r.packed()), r);
                assert_eq!(Reply::unpack_checked(200, &r.packed()), r);
            }
        }
    }

    /// The same for answers made of the pieces that could confuse it, and
    /// for packed bytes the cells' process could send itself: every header
    /// that comes out is one we allow, on one line.
    #[test]
    fn no_answer_gets_another_header_out() {
        let pieces: [&[u8]; 15] = [b"\0", b"\n", b"\r", b":", b" ", b"\n\n", b"etag", b"access-control-", b"content-length", b"set-cookie", b"x", b"200", b"\0\0", "é".as_bytes(), b"\xff"];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..200_000 {
            let mut a = vec![];
            for _ in 0..12 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                a.extend_from_slice(pieces[seed as usize % pieces.len()]);
            }
            let given = Reply::from_cell([b"200", &a[..]].concat());
            assert_eq!(Reply::unpack(200, &given.packed()), given, "{a:?}");
            for r in [given, Reply::unpack_checked(200, &a), Reply::unpack_checked(200, &[b"\0", &a[..]].concat())] {
                for h in r.head.lines() {
                    let (n, v) = h.split_once(": ").unwrap_or_else(|| panic!("{a:?} let out {h:?}"));
                    let known = ["etag", "set-cookie"].contains(&n) || n.starts_with("access-control-");
                    assert!(known && !h.contains(|c: char| c == '\r' || c == '\n' || c == '\0'), "{a:?} let out {n:?}: {v:?}");
                }
            }
        }
    }

    #[test]
    fn requests_keep_their_bytes_or_become_text() {
        let r = CellReq::new("api POST /x".into(), b"a\xff\0");
        assert_eq!(r.0, b"api POST /x a\xff\0");
        assert_eq!((r.method(), r.after("api POST ")), ("POST", None));
        assert_eq!(r.into_text().0, "api POST /x a\u{fffd}\0".as_bytes());
        assert_eq!(CellReq::new("api GET /".into(), b"").0, b"api GET /");
    }

    #[test]
    fn a_batch_carries_bytes() {
        let parts: [&[u8]; 3] = [b"\xff\n5\n", b"", b"200 \0"];
        assert_eq!(unframe(&frame(&parts), 3).unwrap(), parts);
    }
}
