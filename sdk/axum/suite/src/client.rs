//! A plain client, on a socket of its own, so that nothing between hides how
//! an answer came: its headers, its end, and when.

use axum_suite::{pattern, Sum};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

struct Site {
    at: SocketAddr,
    under: &'static str,
}

/// An answer, once it's over.
struct Answer {
    head: Vec<String>,
    body: Vec<u8>,
    /// It ended as its headers said it would.
    whole: bool,
    /// How long the first of the body, and the last, took.
    first: Duration,
    last: Duration,
}

/// Those that say when, or by whom, and not what.
const SKIP: [&str; 3] = ["date", "connection", "server"];

impl Answer {
    /// (Without its words, which HTTP/2 doesn't have either: combd says OK
    /// after every one.)
    fn status(&self) -> &str {
        self.head.first().and_then(|l| l.split(' ').nth(1)).unwrap_or("nothing")
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.head.iter().find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
    }
    fn text(&self) -> String {
        let body = match std::str::from_utf8(&self.body) {
            Ok(text) if text.len() <= 3000 => text.to_string(),
            _ => {
                let mut sum = Sum::new();
                sum.add(&self.body);
                sum.to_string()
            }
        };
        format!("{body}{}", if self.whole { "" } else { " (cut off)" })
    }
    fn all(&self) -> String {
        let mut head: Vec<&str> = self.head.iter().skip(1).map(|l| l.as_str()).filter(|l| !SKIP.iter().any(|s| l.starts_with(s))).collect();
        head.sort();
        format!("{}\n{}\n\n{}", self.status(), head.join("\n"), self.text())
    }
}

/// Read one answer. (`head_only`: to a HEAD.)
fn read(s: &mut TcpStream, head_only: bool) -> Answer {
    read_on(s, head_only, vec![])
}

fn read_on(s: &mut TcpStream, head_only: bool, mut raw: Vec<u8>) -> Answer {
    let t = Instant::now();
    let mut a = Answer { head: vec![], body: vec![], whole: false, first: t.elapsed(), last: t.elapsed() };
    let mut piece = vec![0; 64 << 10];
    let mut more = |raw: &mut Vec<u8>, s: &mut TcpStream| match s.read(&mut piece) {
        Ok(n) if n > 0 => {
            raw.extend_from_slice(&piece[..n]);
            true
        }
        _ => false,
    };
    let end = loop {
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if !more(&mut raw, s) {
            return a;
        }
    };
    // Latin-1, to see each byte.
    let line = |l: &[u8]| l.iter().map(|&b| b as char).collect::<String>();
    a.head = raw[..end].split(|&b| b == b'\n').map(|l| line(l).trim_end().to_string()).collect();
    if a.status() == "100" {
        return read_on(s, head_only, raw.split_off(end + 4));
    }
    raw.drain(..end + 4);
    a.first = t.elapsed();
    let length = a.header("content-length").map(|n| n.parse::<usize>().unwrap());
    let none = head_only || ["101", "204", "304"].contains(&a.status());
    if none {
        a.whole = true;
    } else if a.header("transfer-encoding").is_some() {
        while !a.whole {
            let Some(i) = raw.windows(2).position(|w| w == b"\r\n") else {
                if !more(&mut raw, s) {
                    break;
                }
                continue;
            };
            let n = usize::from_str_radix(&line(&raw[..i]), 16).unwrap();
            if raw.len() < i + 4 + n {
                if !more(&mut raw, s) {
                    break;
                }
                continue;
            }
            a.body.extend_from_slice(&raw[i + 2..i + 2 + n]);
            raw.drain(..i + 4 + n);
            a.whole = n == 0;
        }
    } else {
        while raw.len() < length.unwrap_or(usize::MAX) && more(&mut raw, s) {}
        a.whole = length.is_none_or(|n| n == raw.len());
        a.body = raw;
    }
    a.last = t.elapsed();
    a
}

impl Site {
    fn open(&self) -> TcpStream {
        let s = TcpStream::connect(self.at).unwrap();
        // (However busy the machine: 15 MB in a cell can take a while.)
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s.set_nodelay(true).unwrap();
        s
    }
    fn send(&self, method: &str, path: &str, headers: &str) -> TcpStream {
        let mut s = self.open();
        write!(s, "{method} {}{path} HTTP/1.1\r\nhost: suite.localhost\r\n{headers}\r\n", self.under).unwrap();
        s
    }
    fn ask(&self, method: &str, path: &str, headers: &str, body: impl AsRef<[u8]>) -> Answer {
        let body = body.as_ref();
        let length = if body.is_empty() { String::new() } else { format!("content-length: {}\r\n", body.len()) };
        let mut s = self.send(method, path, &format!("{headers}{length}"));
        // (One that's refused may close before it has read it all.)
        let _ = s.write_all(body);
        read(&mut s, method == "HEAD")
    }
    fn get(&self, path: &str) -> Answer {
        self.ask("GET", path, "", "")
    }
    fn log(&self) -> String {
        self.get("/log").text()
    }
    /// The log, once `what` is in it, or if that doesn't come.
    fn log_with(&self, what: &str) -> String {
        let (t, mut all) = (Instant::now(), self.log());
        while !all.contains(what) && t.elapsed() < Duration::from_secs(3) {
            pause(20);
            all += &self.log();
        }
        all
    }
}

fn chunk(s: &mut TcpStream, b: &[u8]) -> std::io::Result<()> {
    s.write_all(format!("{:x}\r\n", b.len()).as_bytes())?;
    s.write_all(b)?;
    s.write_all(b"\r\n")
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub fn all(at: SocketAddr) {
    for under in ["", "/whole"] {
        let site = Site { at, under };
        for (name, case) in CASES {
            // (The name on each line, so that a line in a diff says where it's from.)
            for l in case(&site).lines() {
                println!("{}{name} | {l}", if under.is_empty() { "" } else { "whole, " });
            }
        }
    }
}

type Case = fn(&Site) -> String;

const CASES: &[(&str, Case)] = &[
    ("two at once, first of all", |s| {
        std::thread::scope(|t| {
            let all: Vec<_> = (0..2).map(|_| t.spawn(|| s.get("/hello").text())).collect();
            all.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>().join(" ")
        })
    }),
    ("text", |s| s.get("/hello").all()),
    ("json", |s| s.get("/json").all()),
    ("json, posted", |s| s.ask("POST", "/json", "content-type: application/json\r\n", r#"{"id":1,"name":"bob"}"#).all()),
    ("json, broken", |s| s.ask("POST", "/json", "content-type: application/json\r\n", r#"{"id":1,"#).all()),
    ("json, a field short", |s| s.ask("POST", "/json", "content-type: application/json\r\n", r#"{"id":1}"#).all()),
    ("json, of no type", |s| s.ask("POST", "/json", "", r#"{"id":1}"#).all()),
    ("form", |s| s.ask("POST", "/form", "content-type: application/x-www-form-urlencoded\r\n", "id=3&name=a%20b%26c").all()),
    ("query", |s| s.get("/query?id=3&name=a%20b%C3%A9+c").all()),
    ("query, a field short", |s| s.get("/query?id=3").all()),
    ("path", |s| s.get("/path/12/a%20b%2Fc").all()),
    ("path, not a number", |s| s.get("/path/x/y").all()),
    ("path, with odd characters", |s| s.get("/path/1/a\"b{c}|d").all()),
    ("not found", |s| s.get("/nothing").all()),
    ("wrong method", |s| s.ask("DELETE", "/json", "", "").all()),
    ("head", |s| s.ask("HEAD", "/json", "", "").all()),
    ("headers", |s| s.ask("GET", "/headers", "X-One: 1\r\nx-two:  a b \r\nx-one: 2\r\ncookie: a=1; b=2\r\nX-Request-Id: mine\r\n", "").all()),
    ("headers, forged", |s| s.ask("GET", "/ip", "combd-client-ip: 6.6.6.6\r\n", "").all()),
    ("headers, not text", |s| {
        let mut c = s.open();
        c.write_all(format!("GET {}/headers HTTP/1.1\r\nhost: suite.localhost\r\nx-raw: caf", s.under).as_bytes()).unwrap();
        c.write_all(b"\xe9\r\n\r\n").unwrap();
        read(&mut c, false).all()
    }),
    ("headers, set", |s| s.get("/set").all()),
    ("status 204", |s| s.get("/status/204").all()),
    ("status 418", |s| s.get("/status/418").all()),
    ("redirect", |s| s.get("/go").all()),
    ("etag", |s| s.ask("GET", "/etag", "if-none-match: \"v1\"\r\n", "").all()),
    ("cors, asked first", |s| s.ask("OPTIONS", "/json", "origin: https://shop.example\r\naccess-control-request-method: PUT\r\n", "").all()),
    ("cors", |s| s.ask("GET", "/hello", "origin: https://shop.example\r\n", "").all()),
    ("middleware, refused", |s| format!("{}\n{}", s.get("/admin").all(), s.log())),
    ("middleware", |s| s.ask("GET", "/admin", "authorization: admin\r\n", "").all()),
    ("size", |s| s.ask("POST", "/size", "", "12345").text()),
    ("upload", |s| s.ask("PUT", "/upload", "", (0..100).flat_map(pattern).collect::<Vec<_>>()).all()),
    ("upload, of nothing", |s| s.ask("PUT", "/upload", "content-length: 0\r\n", "").all()),
    ("upload, in chunks", |s| {
        let mut c = s.send("PUT", "/upload", "transfer-encoding: chunked\r\n");
        let sent = (0..10).try_for_each(|i| chunk(&mut c, &pattern(i))).and_then(|()| chunk(&mut c, b""));
        let a = read(&mut c, false);
        format!("{}\n{}", sent.is_ok(), a.all())
    }),
    ("upload, in parts", |s| {
        let part = |head: &str, body: &str| format!("--X\r\ncontent-disposition: form-data; {head}\r\n\r\n{body}\r\n");
        let body = format!("{}{}--X--\r\n", part("name=\"title\"", "a cat"), part("name=\"photo\"; filename=\"cat.png\"", &"p".repeat(200_000)));
        s.ask("POST", "/multipart", "content-type: multipart/form-data; boundary=X\r\n", body).text()
    }),
    ("upload, asked first", |s| s.ask("PUT", "/upload", "expect: 100-continue\r\n", "abc").all()),
    ("upload, cut off", |s| {
        let mut c = s.send("PUT", "/upload", "content-length: 100000\r\n");
        c.write_all(&pattern(0)).unwrap();
        pause(100);
        let _ = c.shutdown(Shutdown::Both);
        s.log_with("cut off")
    }),
    ("upload, cut off in a chunk", |s| {
        let mut c = s.send("PUT", "/upload", "transfer-encoding: chunked\r\n");
        c.write_all(b"5\r\nhello\r\n5\r\nhe").unwrap();
        pause(100);
        let _ = c.shutdown(Shutdown::Both);
        s.log_with("cut off")
    }),
    ("bytes, over axum's own 2 MB", |s| s.ask("POST", "/bytes", "", vec![b'x'; (2 << 20) + 1]).status().into()),
    ("bytes, no limit", |s| s.ask("POST", "/unlimited", "", vec![b'x'; (3 << 20) + 1]).all()),
    ("limit, by its length", |s| s.ask("POST", "/limited", "", vec![b'x'; 1001]).all()),
    ("limit, in chunks", |s| {
        let mut c = s.send("POST", "/limited", "transfer-encoding: chunked\r\n");
        let _ = chunk(&mut c, &[b'x'; 900]);
        pause(100);
        let _ = chunk(&mut c, &[b'x'; 900]).and_then(|()| chunk(&mut c, b""));
        let a = read(&mut c, false);
        format!("{}\n{}", a.status(), s.log())
    }),
    ("echo", |s| s.ask("POST", "/echo", "", pattern(3)).all()),
    ("echo, as it's sent", |s| {
        let mut c = s.send("POST", "/echo", "transfer-encoding: chunked\r\n");
        let mut got = vec![0; 4096];
        let mut said = String::new();
        for i in 0..3 {
            if chunk(&mut c, format!("[{i}]").as_bytes()).is_err() {
                return "refused".into();
            }
            // It's back before the next is sent.
            let t = Instant::now();
            while !said.contains(&format!("[{i}]")) {
                match c.read(&mut got) {
                    Ok(n) if n > 0 && t.elapsed() < Duration::from_secs(60) => said += &String::from_utf8_lossy(&got[..n]),
                    _ => return format!("{i} didn't come back: {}", said.lines().next().unwrap_or("nothing")),
                }
            }
        }
        chunk(&mut c, b"").unwrap();
        while !said.ends_with("0\r\n\r\n") {
            let n = c.read(&mut got).unwrap();
            assert!(n > 0, "{said}");
            said += &String::from_utf8_lossy(&got[..n]);
        }
        "all three, one at a time".into()
    }),
    ("big", |s| format!("{}\n{}", s.get("/big/4096").all(), s.log())),
    ("big, zipped", |s| {
        let a = s.ask("GET", "/zip/64", "accept-encoding: gzip\r\n", "");
        format!("{}\n{}", a.all(), s.log())
    }),
    ("bigger than fits", |s| format!("{}\n{}", s.get("/big/20480").all(), s.log())),
    ("big, and nobody reads", |s| {
        let c = s.send("GET", "/big/65536", "");
        pause(300);
        // Others don't wait for it, or this would never have its answer.
        let other = s.get("/hello").text();
        let before = s.log();
        drop(c);
        let after = if before.is_empty() { s.log_with("is over") } else { s.log() };
        format!("{other} [{before}] [{after}]")
    }),
    ("big, read slowly", |s| {
        let mut c = s.send("GET", "/big/8192", "");
        pause(700);
        let a = read(&mut c, false);
        format!("{}\n{}", a.all(), s.log())
    }),
    ("slowly", |s| {
        let a = s.get("/slowly");
        format!("{}\nas it's made: {}", a.all(), a.first + Duration::from_millis(300) < a.last)
    }),
    ("broken in the middle", |s| s.get("/broken").all()),
    ("broken soon", |s| s.get("/broken-soon").all()),
    ("broken at once", |s| s.get("/broken-first").all()),
    ("server-sent events", |s| s.get("/sse").all()),
    ("the client goes away from an endless answer", |s| {
        let mut c = s.send("GET", "/endless", "");
        // (Held whole, it never comes.)
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = [0; 100];
        let some = c.read(&mut got).is_ok_and(|n| n > 0);
        pause(200);
        drop(c);
        format!("{some} {}", s.log_with("dropped"))
    }),
    ("the client goes away before the answer", |s| {
        let c = s.send("GET", "/hang", "");
        pause(200);
        drop(c);
        s.log_with("is over")
    }),
    ("a time limit", |s| format!("{}\n{}", s.get("/late").all(), s.log())),
    ("a panic", |s| {
        let a = s.get("/panic").all();
        format!("{a}\nand then: {}", s.get("/hello").all())
    }),
    ("news between two requests", |s| {
        let mut c = s.send("GET", "/news", "");
        s.log_with("listens");
        let heard = [s.ask("POST", "/news", "", "hi").text(), s.ask("POST", "/news", "", "bye").text()];
        format!("{heard:?} {}", read(&mut c, false).all())
    }),
    ("a timer that requests share", |s| {
        // Some give up on it, and one after them must still get it.
        let all: Vec<_> = (0..20).map(|_| s.get("/beat").text()).collect();
        format!("{}", all.windows(2).any(|w| w[0] == "not yet" && w[1] == "beat"))
    }),
    ("a body that another request reads", |s| {
        let mut c = s.send("GET", "/desk", "");
        s.log_with("waits");
        let mut mine = s.send("POST", "/desk", "content-length: 6\r\n");
        mine.write_all(b"secret").unwrap();
        format!("{} {}", read(&mut c, false).text(), read(&mut mine, false).status())
    }),
    ("a task after the answer", |s| {
        let a = s.ask("POST", "/after", "", "").text();
        format!("{a}, {}", s.log_with("went on"))
    }),
    ("a task that waits for another request after the answer", |s| {
        let a = s.ask("POST", "/after/wait", "", "").text();
        pause(100);
        s.ask("POST", "/news", "", "hi");
        format!("{a}, {}", s.log_with("is over"))
    }),
    ("two on one connection", |s| {
        let mut c = s.send("GET", "/hello", "");
        let a = read(&mut c, false).text();
        write!(c, "GET {}/json HTTP/1.1\r\nhost: suite.localhost\r\n\r\n", s.under).unwrap();
        format!("{a} {}", read(&mut c, false).text())
    }),
    ("a websocket", |s| s.ask("GET", "/ws", "connection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n", "").all()),
    ("a websocket's page, asked plainly", |s| s.get("/ws").all()),
    ("tokio", |s| s.get("/tasks").text()),
];
