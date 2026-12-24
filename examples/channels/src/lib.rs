//! channels: a chat channel spread over many objects, with a topic between
//! them. See combd.toml and README.md.
//!
//! Connect to /hall/<channel>.<0-99>/ws and send text. What anyone in the
//! channel says comes as {"id","at","text"}; {"missed": n}: n that won't.

use combd_sdk::{call, cell, json, object_id, to_json, topic, ws, Request, Response, Value};

const HALLS: u32 = 100;
const MAX_PEOPLE: usize = 1000;
const MAX_TEXT: usize = 1000;

fn handle(req: Request) -> Response {
    // Only combd can send this.
    if req.method == "TOPIC" {
        return heard(&req.json());
    }
    let id = object_id().unwrap_or_default();
    let Some(channel) = channel(&id) else { return ws::refuse(404, "no such hall: /hall/<channel>.<0-99>/ws\n") };
    match ws::event(&req) {
        // (The new one is in the list already.)
        Some(ws::Event::Open { .. }) if ws::list().len() > MAX_PEOPLE => return ws::refuse(503, "this hall is full: try another number\n"),
        Some(ws::Event::Open { .. }) => {
            if ws::list().len() == 1 && !ok(&topic::join("channel", channel, "hall", &id)) {
                return ws::refuse(503, "try again\n");
            }
            return ws::accept();
        }
        Some(ws::Event::Text { socket, text }) => {
            let text = text.trim();
            if text.chars().count() > MAX_TEXT {
                socket.close(4000);
            } else if !text.is_empty() && !ok(&topic::publish("channel", channel, &[json!(text)])) {
                let _ = socket.send(&to_json(&json!({ "error": "that wasn't sent: try again" })));
            }
        }
        Some(ws::Event::Binary { socket, .. }) => {
            socket.close(4003);
        }
        Some(ws::Event::Close { .. }) => {}
        None => return Response::text(404, "a WebSocket goes here\n"),
    }
    ws::done()
}

/// What was said in the channel, in any hall. Nobody here? Then no more of it:
/// that's how a hall leaves.
fn heard(t: &Value) -> Response {
    if ws::list().is_empty() {
        return Response::json(200, &json!({ "unsubscribe": true }));
    }
    if t["missed"] != 0 {
        let _ = ws::broadcast(&to_json(&json!({ "missed": t["missed"] })), None);
    }
    for m in t["messages"].as_array().into_iter().flatten() {
        let _ = ws::broadcast(&to_json(&json!({ "id": m["id"], "at": m["time"], "text": m["body"] })), None);
    }
    Response::text(200, "")
}

/// The channel of hall `id`. Only so many halls, however many clients ask for.
fn channel(id: &str) -> Option<&str> {
    let (name, n) = id.rsplit_once('.')?;
    let plain = (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let n: u32 = n.parse().ok().filter(|v: &u32| v.to_string() == n)?;
    (plain && n < HALLS).then_some(name)
}

fn ok(msg: &Value) -> bool {
    call(msg)["status"] == 200
}

cell!(handle);
