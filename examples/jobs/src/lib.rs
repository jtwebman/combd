//! jobs: work that outlives its request. See combd.toml and README.md.
//!
//! PUT /api/jobs/<id>   {"text", "ms", "fail"}: hand one in
//! GET /api/jobs/<id>   how it's going

use combd_sdk::{cell_async, json, queue, send_durable, sql, task, Request, Response, Value};

const DAY_MS: u64 = 24 * 3600 * 1000;

/// `web` and `runner`. Only combd can send a `QUEUE` request.
async fn worker(req: Request<'_>) -> Response {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    match (req.method, path.as_slice()) {
        ("QUEUE", _) => run_all(&req.json()).await,
        ("PUT", ["api", "jobs", id]) if named(id) => {
            let j = req.json();
            if !j["text"].is_string() {
                return Response::text(400, "want {\"text\": \"...\"}\n");
            }
            let j = json!({ "id": id, "text": j["text"], "ms": j["ms"].as_u64().unwrap_or(0).min(20_000), "fail": j["fail"].as_u64().unwrap_or(0) });
            pass_on(tell(id, "PUT", "/", &j).await)
        }
        ("GET", ["api", "jobs", id]) if named(id) => pass_on(tell(id, "GET", "/", &Value::Null).await),
        _ => Response::text(404, "not found\n"),
    }
}

/// A batch from a queue, all of it at once. What isn't done is tried again,
/// each time after a longer wait.
async fn run_all(batch: &Value) -> Response {
    let lost = batch["queue"] == "lost";
    let messages = batch["messages"].as_array().map_or(&[][..], |m| m);
    let done = task::join_all(messages.iter().map(|m| run(m, lost))).await;
    let retry: Vec<Value> = messages.iter().zip(done).filter(|(_, done)| !done).map(|(m, _)| json!({ "id": m["id"], "delay_ms": 200 * m["attempts"].as_u64().unwrap_or(1) })).collect();
    Response::json(200, &json!({ "retry": retry }))
}

/// One job. True once its object has the result.
async fn run(m: &Value, lost: bool) -> bool {
    let (job, attempt) = (&m["body"], m["attempts"].as_u64().unwrap_or(1));
    let id = job["id"].as_str().unwrap_or("");
    if lost {
        return tell(id, "POST", "/end", &json!({ "state": "failed" })).await["status"] == 200;
    }
    // It may be over already: a try whose answer got lost.
    let started = tell(id, "POST", "/start", &json!({ "attempt": attempt })).await;
    if started["status"] != 200 {
        return started["status"] == 409;
    }
    // The work.
    task::sleep(job["ms"].as_u64().unwrap_or(0)).await;
    if attempt <= job["fail"].as_u64().unwrap_or(0) {
        return false;
    }
    let words = job["text"].as_str().unwrap_or("").split_whitespace().count();
    tell(id, "POST", "/end", &json!({ "state": "done", "result": { "words": words } })).await["status"] == 200
}

async fn tell(id: &str, method: &str, path: &str, body: &Value) -> Value {
    task::call(&json!({ "to": "job", "id": id, "method": method, "path": path, "body": body.to_string() })).await
}

/// A job's answer, to the client.
fn pass_on(r: Value) -> Response {
    let status = r["status"].as_u64().filter(|s| (200..600).contains(s)).unwrap_or(503) as u16;
    Response::json(status, &r["body"].as_str().and_then(|b| b.parse().ok()).unwrap_or(json!({ "error": "try again" })))
}

/// A job's id is its object's: keep them short and plain.
fn named(id: &str) -> bool {
    (1..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `job`, one object per job. Each request is one transaction, and what it
/// sends with `send_durable` is part of it.
fn job(req: Request) -> Response {
    sql::run("CREATE TABLE IF NOT EXISTS job (one INTEGER PRIMARY KEY CHECK (one = 1), id TEXT, state TEXT, attempts INTEGER, result TEXT)", &[]).unwrap();
    let state = sql::run("SELECT state FROM job", &[]).unwrap().first().and_then(|r| r[0].as_str().map(String::from));
    match (req.method, req.route(), state.as_deref()) {
        ("GET", _, None) => return Response::json(404, &json!({ "error": "no such job" })),
        ("PUT", _, None) => {
            let job = req.json();
            sql::run("INSERT INTO job VALUES (1, ?, 'waiting', 0, 'null')", &[job["id"].clone()]).unwrap();
            send_durable(&queue::put("work", &[job])).expect("too many messages are waiting");
        }
        // Handed in twice: it's the same job.
        ("GET" | "PUT", _, Some(_)) => {}
        ("POST", "/forget", _) => {
            sql::run("DELETE FROM job", &[]).unwrap();
            return Response::text(200, "");
        }
        // Over, or forgotten.
        (_, _, None | Some("done" | "failed")) => return Response::text(if req.route() == "/end" { 200 } else { 409 }, ""),
        ("POST", "/start", _) => {
            sql::run("UPDATE job SET state = 'running', attempts = ?", &[req.json()["attempt"].clone()]).unwrap();
        }
        ("POST", "/end", _) => {
            let end = req.json();
            sql::run("UPDATE job SET state = ?, result = ?", &[end["state"].clone(), end["result"].to_string().into()]).unwrap();
            send_durable(&json!({ "self": true, "method": "POST", "path": "/forget", "delay_ms": DAY_MS }));
        }
        _ => return Response::text(404, ""),
    }
    let r = &sql::run("SELECT id, state, attempts, result FROM job", &[]).unwrap()[0];
    Response::json(200, &json!({ "id": r[0], "state": r[1], "attempts": r[2], "result": r[3].as_str().and_then(|s| s.parse::<Value>().ok()) }))
}

cell_async!(worker, job);
