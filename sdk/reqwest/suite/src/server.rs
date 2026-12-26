//! The server both ask: it says what it was sent, and answers in every way a
//! server can, well or not.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

const HELLO: &str = "hello, hello, hello, packed";
// HELLO, by gzip, zlib, and brotli.
const GZIP: &[u8] = include_bytes!("hello.gz");
const ZLIB: &[u8] = include_bytes!("hello.zz");
const BROTLI: &[u8] = include_bytes!("hello.br");

pub fn serve(ports: [u16; 2]) {
    // One that takes connections, and never says a word.
    let _silent = TcpListener::bind("127.0.0.1:19475").expect("its port");
    let all: Vec<_> = ports.iter().map(|p| TcpListener::bind(("127.0.0.1", *p)).expect("its port")).collect();
    println!("serving");
    let run = |l: TcpListener| for c in l.incoming().flatten() { std::thread::spawn(|| talk(c)); };
    let all: Vec<_> = all.into_iter().map(|l| std::thread::spawn(move || run(l))).collect();
    all.into_iter().for_each(|t| t.join().unwrap());
}

/// Requests on one connection, until it's done with.
fn talk(c: TcpStream) -> Option<()> {
    c.set_nodelay(true).ok()?;
    let (mut r, mut w) = (BufReader::new(c.try_clone().ok()?), c);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut words = line.split_whitespace();
        let (method, path) = (words.next()?.to_string(), words.next()?.to_string());
        let mut headers = BTreeMap::<String, Vec<String>>::new();
        loop {
            let mut h = String::new();
            r.read_line(&mut h).ok()?;
            let Some((k, v)) = h.trim_end().split_once(':') else { break };
            headers.entry(k.to_lowercase()).or_default().push(v.trim().into());
        }
        let one = |k: &str| headers.get(k).map(|v| v[0].clone());
        if one("expect").is_some() {
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").ok()?;
        }
        let (route, query) = path.split_once('?').unwrap_or((&path, ""));
        let mut body = vec![];
        // /early says no before the body is read.
        if route != "/early" {
            if one("transfer-encoding").is_some() {
                loop {
                    let mut n = String::new();
                    if r.read_line(&mut n).unwrap_or(0) == 0 {
                        return note(route, "broke off");
                    }
                    let n = u64::from_str_radix(n.trim(), 16).ok()?;
                    if (&mut r).take(n).read_to_end(&mut body).unwrap_or(0) as u64 != n {
                        return note(route, "broke off");
                    }
                    r.read_line(&mut String::new()).ok()?;
                    if n == 0 {
                        break;
                    }
                }
            } else {
                let n = one("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
                if (&mut r).take(n).read_to_end(&mut body).unwrap_or(0) as u64 != n {
                    return note(route, "broke off");
                }
            }
        }
        let mut say = |status: &str, extra: &str, body: &[u8]| {
            let mut all = format!("HTTP/1.1 {status}\r\n{extra}content-length: {}\r\n\r\n", body.len()).into_bytes();
            if method != "HEAD" {
                all.extend(body);
            }
            w.write_all(&all).ok()
        };
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        let parts: Vec<_> = route[1..].split('/').collect();
        match parts[0] {
            // What it was sent, in words.
            "echo" => {
                let mut text = format!("{method} {path}\n");
                for (k, v) in &headers {
                    text += &format!("{k}: {}\n", v.join(" | "));
                }
                match std::str::from_utf8(&body) {
                    Ok(b) if b.len() < 2000 => text += &format!("\n{b}"),
                    _ => text += &format!("\n{} bytes, summing to {}", body.len(), sum(&body)),
                }
                say("200 OK", "content-type: text/plain\r\n", text.as_bytes())?
            }
            "status" => say(&http::StatusCode::from_bytes(parts[1].as_bytes()).ok()?.to_string(), "", if parts[1] == "204" { b"" } else { b"said" })?,
            "worded" => say("404 Gone fishing", "", b"")?,
            // To `query`, by /to/STATUS.
            "to" => say(&format!("{} X", parts[1]), &format!("location: {query}\r\n"), b"it moved")?,
            "lost" => say("302 X", "", b"where to?")?,
            "loop" => say("302 X", &format!("location: /loop/{}\r\n", parts[1].parse::<u32>().ok()? + 1), b"")?,
            "wait" => {
                wait(parts[1].parse().ok()?);
                say("200 OK", "", b"at last")?
            }
            "json" => say("200 OK", "content-type: application/json\r\n", br#"{"name":"ann","n":3}"#)?,
            "latin" => say("200 OK", "content-type: text/plain; charset=iso-8859-1\r\n", b"caf\xe9")?,
            "bytes" => say("200 OK", "", &vec![7; parts[1].parse().ok()?])?,
            "headers" => say("200 OK", "x-a: 1\r\nX-B: two\r\nx-a: 3\r\nx-c: caf\u{e9}\r\n", b"")?,
            "cookies" => say("200 OK", "set-cookie: a=1; Path=/; HttpOnly; Max-Age=60\r\nset-cookie: b=2; Path=/echo; SameSite=Lax\r\nset-cookie: far=3; Domain=example.com\r\n", b"")?,
            "eat" => say("200 OK", "set-cookie: a=; Max-Age=0; Path=/\r\n", b"")?,
            "cookie-to" => say("302 X", "location: /echo\r\nset-cookie: c=4; Path=/\r\n", b"")?,
            "packed" => {
                let (name, b) = match parts[1] {
                    "gzip" => ("gzip", GZIP),
                    "deflate" => ("deflate", ZLIB),
                    "br" => ("br", BROTLI),
                    "short" => ("gzip", &GZIP[..GZIP.len() - 12]),
                    "bad" => ("gzip", HELLO.as_bytes()),
                    "none" => ("gzip", &b""[..]),
                    _ => ("zip", HELLO.as_bytes()),
                };
                say("200 OK", &format!("content-encoding: {name}\r\n"), b)?
            }
            "early" => {
                say("413 X", "connection: close\r\n", b"too much")?;
                // (It reads on for a bit, so what it said isn't lost.)
                r.get_ref().set_read_timeout(Some(Duration::from_millis(300))).ok()?;
                std::io::copy(&mut r, &mut std::io::sink()).ok();
                return None;
            }
            // In chunks, `n` of them, `ms` apart; then its end, or none.
            "chunks" | "cut" => {
                w.write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n").ok()?;
                for i in 0..parts[1].parse::<u32>().ok()? {
                    w.write_all(format!("8\r\npart {i:03}\r\n").as_bytes()).ok()?;
                    wait(parts[2].parse().ok()?);
                }
                if parts[0] == "cut" {
                    return None;
                }
                w.write_all(b"0\r\n\r\n").ok()?;
            }
            "short" => {
                w.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nnot all of it").ok()?;
                return None;
            }
            "to-the-end" => {
                w.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nuntil it closes").ok()?;
                return None;
            }
            "nothing" => return None,
            "garbage" => {
                w.write_all(b"SSH-2.0-OpenSSH_9.9\r\n\r\n").ok()?;
                return None;
            }
            // What became of the last body sent to /noted/NAME.
            "note" => {
                wait(200);
                let n = NOTES.lock().unwrap().remove(parts[1]).unwrap_or("nothing");
                say("200 OK", "", n.as_bytes())?
            }
            "noted" => {
                note(route, "whole");
                say("200 OK", "", b"")?
            }
            _ => say("404 X", "", b"no such page")?,
        }
        if one("connection").is_some_and(|c| c == "close") {
            return None;
        }
    }
}

static NOTES: std::sync::Mutex<BTreeMap<String, &'static str>> = std::sync::Mutex::new(BTreeMap::new());

fn note(route: &str, what: &'static str) -> Option<()> {
    let name = route.strip_prefix("/noted/")?;
    NOTES.lock().unwrap().insert(name.into(), what);
    None
}

fn sum(b: &[u8]) -> u64 {
    b.iter().fold(7, |n, b| n.wrapping_mul(31).wrapping_add(*b as u64))
}
