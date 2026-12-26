//! sales: messages from Google Pub/Sub, each counted once. See combd.toml and
//! README.md.
//!
//! GET /api/customers/<name>   what they've spent, and in how many sales

use combd_sdk::{cell_async, json, sql, task, Request, Response, Value};

/// `web`. Only the source can send a `SOURCE` request.
async fn web(req: Request<'_>) -> Response {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    match (req.method, path.as_slice()) {
        ("SOURCE", _) => sold(&req.json()).await,
        ("GET", ["api", "customers", name]) if named(name) => {
            let r = tell(name, "GET", &Value::Null).await;
            Response::json(if r["status"] == 200 { 200 } else { 503 }, &r["body"].as_str().and_then(|b| b.parse().ok()).unwrap_or(Value::Null))
        }
        _ => Response::text(404, "not found\n"),
    }
}

/// `{"customer": "ann", "cents": 1200}`. A 2xx is for good: Google won't send
/// it again.
async fn sold(m: &Value) -> Response {
    let sale: Value = m["message"].as_str().and_then(|t| t.parse().ok()).unwrap_or_default();
    let (Some(name), Some(cents)) = (sale["customer"].as_str().filter(|n| named(n)), sale["cents"].as_i64()) else {
        // It would be as wrong the next time.
        println!("message {} isn't a sale: left out", m["id"]);
        return Response::text(200, "");
    };
    let r = tell(name, "POST", &json!({ "id": m["id"], "cents": cents })).await;
    Response::text(if r["status"] == 200 { 200 } else { 503 }, "")
}

async fn tell(name: &str, method: &str, body: &Value) -> Value {
    task::call(&json!({ "to": "customer", "id": name, "method": method, "path": "/", "body": body.to_string() })).await
}

fn named(name: &str) -> bool {
    (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `customer`, one object each. A message that comes twice has the same id,
/// so it's one row.
fn customer(req: Request) -> Response {
    sql::run("CREATE TABLE IF NOT EXISTS sales (id TEXT PRIMARY KEY, cents INTEGER)", &[]).unwrap();
    if req.method == "POST" {
        let sale = req.json();
        sql::run("INSERT OR IGNORE INTO sales VALUES (?, ?)", &[sale["id"].clone(), sale["cents"].clone()]).unwrap();
        return Response::text(200, "");
    }
    let r = &sql::run("SELECT COUNT(*), COALESCE(SUM(cents), 0) FROM sales", &[]).unwrap()[0];
    Response::json(200, &json!({ "sales": r[0], "cents": r[1] }))
}

cell_async!(web, customer);
