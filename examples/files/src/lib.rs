//! files: uploads and downloads of any size (`combd_sdk::stream`). See
//! combd.toml.
//!
//!   PUT /files/<name>      an upload, checked as it arrives
//!   GET /files             what's been uploaded, or a 304 if that hasn't changed
//!   GET /rows.csv?n=<n>    a download, made as it goes

use combd_sdk::{call, cell, json, sql, stream, Request, Response, Value};
use std::fmt::Write;

const MAX_ROWS: u64 = 10_000_000;

fn handle(req: Request) -> Response {
    if req.kind == "do" {
        return list(req);
    }
    match (req.method, req.route()) {
        ("PUT", p) if p.len() > "/files/".len() && p.starts_with("/files/") => upload(&p["/files/".len()..]),
        ("GET", "/files") => {
            let list = tell("GET", Value::Null);
            let mut crc = Crc::new();
            crc.add(&list.body);
            let tag = format!("\"{:08x}\"", crc.end());
            // (A process whose answers aren't streams just gives its `etag`:
            // combd does this part.)
            if list.status == 200 && req.header("if-none-match") == Some(&tag) {
                return Response::text(304, "").header("etag", &tag);
            }
            list.header("etag", &tag)
        }
        ("GET", "/rows.csv") => rows(req.query("n").and_then(|n| n.parse().ok()).unwrap_or(1000)),
        _ => Response::text(404, "PUT /files/<name>, GET /files, or GET /rows.csv?n=1000\n"),
    }
}

fn upload(name: &str) -> Response {
    let (mut size, mut crc) = (0u64, Crc::new());
    loop {
        match stream::read() {
            Ok(Some(bytes)) => {
                size += bytes.len() as u64;
                crc.add(&bytes);
            }
            Ok(None) => break,
            // Cut off: it isn't the whole file, so it isn't listed.
            Err(stream::Gone) => return Response::text(400, "the upload was cut off\n"),
        }
    }
    tell("PUT", json!({ "name": name, "size": size, "crc32": format!("{:08x}", crc.end()) }))
}

fn rows(n: u64) -> Response {
    if n > MAX_ROWS {
        return Response::text(400, "10000000 rows at most\n");
    }
    let mut out = stream::start(Response::bytes(200, "text/csv; charset=utf-8", "n,square\n"));
    let mut some = String::new();
    for i in 1..=n {
        let _ = writeln!(some, "{i},{}", i * i);
        if some.len() > 32 << 10 || i == n {
            if out.write(some.as_bytes()).is_err() {
                break; // nobody's there to read the rest
            }
            some.clear();
        }
    }
    out.done()
}

/// Ask the object that keeps the list.
fn tell(method: &str, body: Value) -> Response {
    let r = call(&json!({ "to": "list", "id": "all", "method": method, "path": "/", "body": body.to_string() }));
    match (r["status"].as_u64(), r["body"].as_str()) {
        (Some(status), Some(body)) => Response::bytes(status as u16, "application/json", body),
        _ => Response::text(503, "try again\n"),
    }
}

/// The object: one row for each file, its last upload.
fn list(req: Request) -> Response {
    let run = |q: &str, p: &[Value]| sql::run(q, p).unwrap_or_else(|e| panic!("{q}: {e}"));
    run("CREATE TABLE IF NOT EXISTS files (name TEXT PRIMARY KEY, size INTEGER, crc32 TEXT)", &[]);
    let file = |r: &Vec<Value>| json!({ "name": r[0], "size": r[1], "crc32": r[2] });
    if req.method == "PUT" {
        let f = req.json();
        let row = [f["name"].clone(), f["size"].clone(), f["crc32"].clone()];
        run("INSERT OR REPLACE INTO files VALUES (?, ?, ?)", &row);
        return Response::json(201, &f);
    }
    let files = run("SELECT name, size, crc32 FROM files ORDER BY rowid DESC LIMIT 100", &[]);
    Response::json(200, &files.iter().map(file).collect())
}

/// CRC-32, as `gzip` and `zip` have it.
struct Crc([u32; 256], u32);

impl Crc {
    fn new() -> Crc {
        Crc(std::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 == 1 { c >> 1 ^ 0xedb8_8320 } else { c >> 1 })), !0)
    }
    fn add(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.1 = self.1 >> 8 ^ self.0[((self.1 ^ b as u32) & 255) as usize];
        }
    }
    fn end(self) -> u32 {
        !self.1
    }
}

cell!(handle);
