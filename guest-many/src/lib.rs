//! What combd's tests run of objects that take other requests while one
//! waits (combd/src/tests/many.rs): `object`, an async one, with a route for
//! each thing it can do halfway; and `worker`, for it to wait on.

use combd_sdk::{alarm, cell_async, json, now_ms, send_durable, sql, task, tick_every, ws, Request, Response, Value};
use std::cell::Cell;

thread_local! {
    /// Requests in this object now, and the most there were.
    static HERE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    /// Requests this cell has had.
    static HITS: Cell<u64> = const { Cell::new(0) };
}

async fn worker(req: Request<'_>) -> Response {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    match path[0] {
        "wait" => {
            task::sleep(path[1].parse().unwrap()).await;
            Response::json(200, &json!(now_ms()))
        }
        _ => Response::text(404, "not found"),
    }
}

/// Wait for a worker that takes `ms`: when it answered.
async fn wait(ms: u64) -> Value {
    let r = task::call(&json!({ "to": "worker", "method": "GET", "path": format!("/wait/{ms}") })).await;
    number(&r["body"])
}

fn number(v: &Value) -> Value {
    v.as_str().and_then(|s| s.parse::<i64>().ok()).map_or(v.clone(), |n| json!(n))
}

async fn object(req: Request<'_>) -> Response {
    HERE.with(|h| h.set((h.get().0 + 1, h.get().1.max(h.get().0 + 1))));
    HITS.set(HITS.get() + 1);
    let r = handle(req).await;
    HERE.with(|h| h.set((h.get().0 - 1, h.get().1)));
    r
}

async fn handle(req: Request<'_>) -> Response {
    if let Some(event) = ws::event(&req) {
        return socket(event).await;
    }
    let ms = req.query("ms").and_then(|n| n.parse().ok()).unwrap_or(0);
    let k = req.query("as").unwrap_or("x");
    match (req.method, req.route()) {
        ("GET", "/kv") => Response::json(200, &json!(sql::run("SELECT k, v FROM kv ORDER BY k", &[]).unwrap_or_default())),
        ("GET", "/seen") => Response::json(200, &json!({ "most": HERE.get().1, "hits": HITS.get() })),
        ("POST", "/count") => {
            count(k);
            Response::text(200, "")
        }
        // Reads, then asks when it is, elsewhere.
        ("GET", "/ask") => {
            count_of(k);
            Response::json(200, &wait(0).await)
        }
        // Writes before its wait, and after.
        ("POST", "/two") => {
            count(&format!("{k} before"));
            let at = wait(ms).await;
            count(&format!("{k} after"));
            Response::json(200, &at)
        }
        ("POST", "/panic") => {
            count(&format!("{k} before"));
            wait(ms).await;
            count(&format!("{k} after"));
            panic!("as it was told to");
        }
        // Answers, then goes on.
        ("POST", "/later") => {
            let k = k.to_string();
            task::spawn(async move {
                wait(ms).await;
                count(&k);
            });
            Response::text(200, "")
        }
        // A wait of the kind that isn't for here.
        ("POST", "/block") => Response::json(200, &combd_sdk::call(&json!({ "to": "worker", "method": "GET", "path": "/wait/0" }))),
        ("POST", "/post") => Response::json(200, &json!(req.json().as_array().unwrap().iter().map(send_durable).collect::<Vec<_>>())),
        // A message. `die`: crash halfway, the first time.
        ("POST", "/take") => {
            count(&format!("{k} first"));
            wait(ms).await;
            assert!(req.query("die").is_none() || count_of(&format!("{k} first")) > 1, "as it was told to");
            count(&format!("{k} last"));
            Response::text(200, "")
        }
        ("UNSENT", _) => {
            count("unsent first");
            wait(100).await;
            count("unsent last");
            Response::text(200, "")
        }
        // In 100 ms: its handler takes `ms`, and dies the first time if
        // `as=die`; `as=again`: it sets another, before it waits.
        ("POST", "/alarm") => {
            sql::run("CREATE TABLE IF NOT EXISTS how (ms INTEGER, k TEXT)", &[]).unwrap();
            sql::run("INSERT INTO how VALUES (?, ?)", &[json!(ms), json!(k)]).unwrap();
            alarm::set(now_ms() + 100);
            Response::text(200, "")
        }
        ("ALARM", _) => {
            count("alarm first");
            assert_eq!(alarm::get(), None);
            let how = sql::run("SELECT ms, k FROM how", &[]).unwrap().remove(0);
            if how[1] == "again" && count_of("alarm first") == 1 {
                alarm::set(now_ms());
            }
            wait(how[0].as_u64().unwrap()).await;
            assert!(how[1] != "die" || count_of("alarm first") > 1, "as it was told to");
            count("alarm last");
            Response::text(200, "")
        }
        ("POST", "/tick") => {
            tick_every(ms);
            Response::text(200, "")
        }
        ("TICK", _) => {
            count("tick first");
            wait(500).await;
            count("tick last");
            tick_every(0);
            ws::done()
        }
        ("POST", "/pg") => {
            count("asked");
            let r = async {
                let mut s = task::pg::open("main").await?;
                s.query("BEGIN", &[]).await?;
                s.query("SELECT 7", &[]).await
            };
            let r = r.await;
            count("told");
            Response::json(200, &r.map_or_else(|e| json!({ "error": e }), |r| json!(r)))
        }
        _ => Response::text(404, "not found"),
    }
}

async fn socket(event: ws::Event<'_>) -> Response {
    match event {
        ws::Event::Open { socket, path } => {
            // Before it's accepted: it hears once it is.
            socket.send("early").unwrap();
            wait(100).await;
            if path.starts_with("/no") {
                return ws::refuse(403, "not here");
            }
            socket.send("late").unwrap();
            return ws::accept();
        }
        ws::Event::Text { socket, text } => {
            let text = text.to_string();
            if let Ok(ms) = text.parse() {
                wait(ms).await;
            }
            socket.send(&text).unwrap();
        }
        ws::Event::Binary { .. } => {}
        ws::Event::Close { code, .. } => {
            wait(0).await;
            count(&format!("closed {code}"));
        }
    }
    ws::done()
}

fn count_of(k: &str) -> u64 {
    sql::run("SELECT v FROM kv WHERE k = ?", &[json!(k)]).ok().and_then(|r| r.first()?[0].as_u64()).unwrap_or(0)
}

/// Keep `k`, one more each time.
fn count(k: &str) {
    sql::run("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER)", &[]).unwrap();
    sql::run("INSERT INTO kv VALUES (?, 1) ON CONFLICT (k) DO UPDATE SET v = v + 1", &[json!(k)]).unwrap();
}

cell_async!(worker, async object);
