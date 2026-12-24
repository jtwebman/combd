//! The processes.

use crate::{iso, sign, sns};
use combd_sdk::{cell_async, env, fetch::Fetch, json, now_ms, sql, task, Request, Response, Value};
use std::cell::RefCell;

/// How long one run reads the queue: until the next is due.
const RUN_MS: i64 = 58_000;
/// How long SQS waits for a message before it says there's none.
const WAIT_MS: i64 = 20_000;
/// How long the handler has for a message, and SQS keeps it from others:
/// longer, so nobody gets it while we're at work.
const HANDLE_MS: u64 = 45_000;
const HIDE_S: u64 = 60;

async fn worker(req: Request<'_>) -> Response {
    match (req.method, req.route()) {
        // Only combd can send this.
        ("CRON", _) => read_queue().await,
        ("POST", "/sns") => from_sns(&req.json()).await,
        ("POST", "/message") => handle(&req.json()).await,
        ("GET", "/api/messages") => inbox("GET", &Value::Null).await,
        _ => Response::text(404, "not found\n"),
    }
}

/// The app's own code. A 2xx says it's done; anything else, and it comes
/// again. It can come twice either way.
async fn handle(m: &Value) -> Response {
    if m["body"] == "fail" {
        return Response::text(500, "no\n");
    }
    inbox("POST", m).await
}

async fn done(from: &str, id: &Value, body: &Value) -> bool {
    let m = json!({ "from": from, "id": id, "body": body }).to_string();
    let r = task::call(&json!({ "to": "handler", "method": "POST", "path": "/message", "body": m, "timeout_ms": HANDLE_MS })).await;
    r["status"].as_u64().is_some_and(|s| (200..300).contains(&s))
}

/// Read the queue for a minute: take up to ten messages, hand each to the
/// handler, and delete those that are done. SQS brings back the others.
async fn read_queue() -> Response {
    let until = now_ms() + RUN_MS;
    loop {
        let left = until - now_ms();
        if left < 1000 {
            return Response::text(200, "");
        }
        let got = match sqs("ReceiveMessage", json!({ "MaxNumberOfMessages": 10, "WaitTimeSeconds": left.min(WAIT_MS) / 1000, "VisibilityTimeout": HIDE_S })).await {
            Ok(got) => got,
            Err(e) => {
                eprintln!("SQS: {e}");
                task::sleep(5000).await;
                continue;
            }
        };
        let all = got["Messages"].as_array().map_or(&[][..], |m| m);
        let ok = task::join_all(all.iter().map(|m| done("sqs", &m["MessageId"], &m["Body"]))).await;
        let gone: Vec<Value> = all.iter().zip(ok).enumerate().filter(|(_, (_, ok))| *ok).map(|(i, (m, _))| json!({ "Id": i.to_string(), "ReceiptHandle": m["ReceiptHandle"] })).collect();
        if !gone.is_empty() {
            // One that isn't deleted comes again.
            if let Err(e) = sqs("DeleteMessageBatch", json!({ "Entries": gone })).await {
                eprintln!("SQS: {e}");
            }
        }
    }
}

async fn sqs(action: &str, mut ask: Value) -> Result<Value, String> {
    let url = env("SQS_URL").unwrap_or_default();
    let origin = url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
    let host = origin.split("//").nth(1).ok_or("SQS_URL isn't one")?;
    let of = |name: &str| env(name).ok_or(format!("{name} isn't set"));
    let keys = sign::Keys { id: of("AWS_KEY_ID")?, secret: of("AWS_SECRET_KEY")?, region: of("AWS_REGION")? };
    ask["QueueUrl"] = url.as_str().into();
    let body = ask.to_string();
    let mut f = Fetch::post(&format!("{origin}/")).redirects(0).timeout_ms(WAIT_MS as u64 + 10_000);
    for (name, value) in sign::headers(&keys, host, action, &body, now_ms()) {
        f = f.header(name, &value);
    }
    let r = f.body(body).wait().await.map_err(|e| e.to_string())?;
    if r.status == 200 { Ok(r.json()) } else { Err(format!("{action}: {} {}", r.status, r.text())) }
}

/// What came to our address. SNS sends it again, for about an hour, unless
/// it's answered with a 2xx.
async fn from_sns(m: &Value) -> Response {
    let (topics, region) = (env("SNS_TOPICS").unwrap_or_default(), env("AWS_REGION").unwrap_or_default());
    let no = |why: &str| {
        eprintln!("SNS: refused: {why}");
        Response::text(403, "no\n")
    };
    if let Err(why) = sns::check(m, &topics, &region, now_ms()) {
        return no(why);
    }
    let Some(cert) = cert(m["SigningCertURL"].as_str().unwrap_or("")).await else { return Response::text(503, "no certificate\n") };
    if let Err(why) = sns::signed(m, &cert, now_ms()) {
        return no(why);
    }
    let ok = if m["Type"] == "SubscriptionConfirmation" {
        let url = m["SubscribeURL"].as_str().unwrap_or("");
        sns::amazons(url, &region) && get(url).await.is_some()
    } else {
        done("sns", &m["MessageId"], &m["Message"]).await
    };
    Response::text(if ok { 200 } else { 503 }, "")
}

thread_local! {
    /// The last certificate, and its address: Amazon changes it about once a year.
    static CERT: RefCell<(String, String)> = RefCell::default();
}

async fn cert(url: &str) -> Option<String> {
    if let Some(c) = CERT.with_borrow(|c| (c.0 == url).then(|| c.1.clone())) {
        return Some(c);
    }
    let pem = get(url).await?;
    CERT.set((url.into(), pem.clone()));
    Some(pem)
}

async fn get(url: &str) -> Option<String> {
    Fetch::get(url).redirects(0).timeout_ms(10_000).wait().await.ok().filter(|r| r.status == 200).map(|r| r.text())
}

async fn inbox(method: &str, m: &Value) -> Response {
    let r = task::call(&json!({ "to": "inbox", "id": "all", "method": method, "path": "/", "body": m.to_string() })).await;
    Response::json(r["status"].as_u64().unwrap_or(503) as u16, &r["body"].as_str().and_then(|b| b.parse().ok()).unwrap_or(Value::Null))
}

/// `inbox`, an object: the last hundred messages, each once.
fn object(req: Request) -> Response {
    sql::run("CREATE TABLE IF NOT EXISTS inbox (n INTEGER PRIMARY KEY, sender TEXT, id TEXT, body TEXT, at TEXT, UNIQUE (sender, id))", &[]).unwrap();
    if req.method == "POST" {
        let m = req.json();
        sql::run("INSERT INTO inbox (sender, id, body, at) VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING", &[m["from"].clone(), m["id"].clone(), m["body"].clone(), iso(now_ms()).into()]).unwrap();
        sql::run("DELETE FROM inbox WHERE n <= (SELECT max(n) FROM inbox) - 100", &[]).unwrap();
        return Response::json(200, &json!({}));
    }
    let all = sql::run("SELECT sender, id, body, at FROM inbox ORDER BY n", &[]).unwrap();
    Response::json(200, &all.iter().map(|r| json!({ "from": r[0], "id": r[1], "body": r[2], "at": r[3] })).collect())
}

cell_async!(worker, object);
