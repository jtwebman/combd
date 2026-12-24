//! chat: one durable object per room, holding everyone's WebSocket and the
//! room's last messages. See combd.toml, and static/index.html, the page.
//!
//! A page connects to /room/<room>/ws?name=<name> and sends what's typed,
//! as text. It gets JSON:
//!   {"type":"past","messages":[...]}         once, on the way in
//!   {"type":"said","id","at","name","text"}  a message, its own too
//!   {"type":"here","n":2}                    how many are in the room

use combd_sdk::{cell, json, now_ms, sql, to_json, ws, Request, Response, Value};

const MAX_PEOPLE: usize = 200;
const MAX_NAME: usize = 40;
const MAX_TEXT: usize = 1000;
/// Messages a room keeps.
const KEEP: i64 = 100;

fn handle(req: Request) -> Response {
    match ws::event(&req) {
        Some(ws::Event::Open { socket, .. }) => return enter(socket, &decode(req.query("name").unwrap_or(""))),
        Some(ws::Event::Text { socket, text }) => say(socket, text.trim()),
        Some(ws::Event::Binary { socket, .. }) => leave(socket, Some(4003)),
        Some(ws::Event::Close { socket, .. }) => leave(socket, None),
        None => return Response::text(404, "a WebSocket goes here\n"),
    }
    ws::done()
}

fn enter(socket: ws::Socket, name: &str) -> Response {
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return ws::refuse(400, "a name, up to 40 letters: ?name=\n");
    }
    // (The new one is in the list already.)
    if ws::list().len() > MAX_PEOPLE {
        return ws::refuse(503, "the room is full\n");
    }
    // Names are kept, not held in memory: a quiet room leaves memory while
    // its sockets stay open.
    run("CREATE TABLE IF NOT EXISTS people (socket INTEGER PRIMARY KEY, name TEXT)", &[]);
    run("CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, at INTEGER, name TEXT, text TEXT)", &[]);
    run("INSERT INTO people VALUES (?, ?)", &[json!(socket.0), json!(name)]);
    let past: Vec<Value> = run("SELECT id, at, name, text FROM messages ORDER BY id", &[]).iter().map(|m| message(m)).collect();
    // It arrives once it's accepted.
    let _ = socket.send(&to_json(&json!({ "type": "past", "messages": past })));
    here(None);
    ws::accept()
}

fn say(socket: ws::Socket, text: &str) {
    if text.is_empty() {
        return;
    }
    if text.chars().count() > MAX_TEXT {
        return leave(socket, Some(4000));
    }
    let said = run(
        "INSERT INTO messages (at, name, text) SELECT ?, name, ? FROM people WHERE socket = ? RETURNING id, at, name, text",
        &[json!(now_ms()), json!(text), json!(socket.0)],
    );
    run("DELETE FROM messages WHERE id <= (SELECT max(id) FROM messages) - ?", &[json!(KEEP)]);
    for m in &said {
        // To everyone once it's saved, the sender too.
        let _ = ws::broadcast(&to_json(&message(m)), None);
    }
}

/// `socket` is gone, or goes now, closed with `code`.
fn leave(socket: ws::Socket, code: Option<u16>) {
    if let Some(code) = code {
        socket.close(code);
    }
    run("DELETE FROM people WHERE socket = ?", &[json!(socket.0)]);
    here(Some(socket));
}

/// Tell everyone but `gone` how many are here.
fn here(gone: Option<ws::Socket>) {
    let n = ws::list().into_iter().filter(|s| Some(*s) != gone).count();
    let _ = ws::broadcast(&to_json(&json!({ "type": "here", "n": n })), gone);
}

fn message(m: &[Value]) -> Value {
    json!({ "type": "said", "id": m[0], "at": m[1], "name": m[2], "text": m[3] })
}

/// A statement that can't fail but by a bug: then the request crashes, and
/// nothing it did stays.
fn run(q: &str, params: &[Value]) -> Vec<Vec<Value>> {
    sql::run(q, params).unwrap()
}

/// A query parameter as `encodeURIComponent` wrote it, decoded.
fn decode(s: &str) -> String {
    let mut out = vec![];
    let mut rest = s.as_bytes();
    while let Some((&b, after)) = rest.split_first() {
        let hex = (b == b'%').then(|| after.get(..2)).flatten().and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        out.push(hex.unwrap_or(b));
        rest = if hex.is_some() { &after[2..] } else { after };
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

cell!(handle);
