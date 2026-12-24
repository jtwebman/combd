//! What combd's tests run of the SDK (combd/src/tests/sdk.rs): `object`, a
//! durable object with WebSockets and a beat. For an app to read, see
//! examples/chat.

use combd_sdk::{cell, json, sql, tick_every, ws, Request, Response};

fn object(req: Request) -> Response {
    if let Some(event) = ws::event(&req) {
        return socket(event);
    }
    match (req.method, req.route()) {
        ("GET", "/kv") => Response::json(200, &json!(sql::run("SELECT k, v FROM kv ORDER BY k", &[]).unwrap_or_default())),
        ("POST", "/say") => match ws::broadcast(req.body, None) {
            Ok(n) => Response::json(200, &json!({ "sent": n })),
            Err(e) => Response::text(500, &e.to_string()),
        },
        ("TICK", _) => {
            let _ = ws::broadcast(&format!("tick {}", req.body), None);
            if req.body == "3" {
                tick_every(0);
            }
            ws::done()
        }
        _ => Response::text(404, "not found"),
    }
}

/// Keep `k`, one more each time.
fn count(k: &str) {
    sql::run("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER)", &[]).unwrap();
    sql::run("INSERT INTO kv VALUES (?, 1) ON CONFLICT (k) DO UPDATE SET v = v + 1", &[json!(k)]).unwrap();
}

fn socket(event: ws::Event) -> Response {
    match event {
        ws::Event::Open { path, .. } if path.starts_with("/no") => return ws::refuse(403, "not here"),
        ws::Event::Open { socket, path } => {
            let _ = socket.send(&format!("welcome {socket} at {path}, {} here", ws::list().len()));
            return ws::accept();
        }
        // Everyone but who said it, and how many that was, to them.
        ws::Event::Text { socket, text } => match text {
            "tick" => tick_every(20),
            "leave" => assert!(socket.close(4001)),
            "crash" => {
                let _ = ws::broadcast("never sent", None);
                count("crashes");
                panic!("in a socket's event");
            }
            "flood" => {
                let big = "x".repeat(1 << 20);
                let queued = (0..20).take_while(|_| socket.send(&big).is_ok()).count();
                assert_eq!((queued, socket.send(&big)), (16, Err(ws::SendError::TooBig)));
                panic!("so that none of it goes out");
            }
            _ => {
                let n = ws::broadcast(&format!("{socket}: {text}"), Some(socket)).unwrap();
                socket.send(&format!("sent to {n}")).unwrap();
            }
        },
        ws::Event::Binary { mut bytes, .. } => {
            bytes.reverse();
            ws::broadcast_binary(&bytes, None).unwrap();
        }
        ws::Event::Close { socket, code } => {
            assert!(!ws::list().contains(&socket) && socket.send("gone") == Err(ws::SendError::Gone));
            count(&format!("closed {code}"));
        }
    }
    ws::done()
}

cell!(object);
