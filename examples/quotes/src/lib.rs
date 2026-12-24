//! quotes: a worker that waits on several things at once. See combd.toml.
//!
//! GET /api/quotes/<thing>   three suppliers' prices, the cheapest first
//! GET /api/asked/<thing>    how often that's been asked

use combd_sdk::{cell_async, json, sql, task, Request, Response, Value};

/// Each supplier, and how long it takes to answer (ms).
const SUPPLIERS: [(&str, u64); 3] = [("acorn", 150), ("birch", 300), ("cedar", 450)];

/// `web` and `supplier`, by path: only `/api/*` is reached from outside.
async fn worker(req: Request<'_>) -> Response {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    match (req.method, path.as_slice()) {
        ("GET", ["api", "quotes", thing]) if named(thing) => quotes(thing).await,
        ("GET", ["api", "asked", thing]) if named(thing) => {
            let r = task::call(&json!({ "to": "asked", "id": thing, "method": "GET" })).await;
            Response::json(200, &body(&r))
        }
        ("GET", ["quote", supplier, thing]) => quote(supplier, thing).await,
        _ => Response::text(404, "not found\n"),
    }
}

/// Ask every supplier at once: it takes as long as the slowest, and other
/// requests run on this instance meanwhile.
async fn quotes(thing: &str) -> Response {
    let asks = SUPPLIERS.map(|(name, _)| task::call(&json!({ "to": "supplier", "method": "GET", "path": format!("/quote/{name}/{thing}"), "timeout_ms": 2000 })));
    // One that failed or timed out isn't in the list.
    let mut quotes: Vec<Value> = task::join_all(asks).await.iter().filter(|r| r["status"] == 200).map(body).collect();
    quotes.sort_by_key(|q| q["price"].as_i64());
    // Counted after the answer: nobody waits for it.
    let note = task::call(&json!({ "to": "asked", "id": thing, "path": "/add" }));
    task::spawn(async move {
        note.await;
    });
    Response::json(200, &json!({ "thing": thing, "quotes": quotes }))
}

/// A supplier: slow, and with a price of its own.
async fn quote(supplier: &str, thing: &str) -> Response {
    let Some((_, ms)) = SUPPLIERS.iter().find(|(name, _)| *name == supplier) else { return Response::text(404, "no such supplier\n") };
    task::sleep(*ms).await;
    let price = supplier.bytes().chain(thing.bytes()).fold(7u64, |h, b| (h * 31 + b as u64) % 9000) + 1000;
    Response::json(200, &json!({ "supplier": supplier, "price": price }))
}

/// What a `call` answered, read as JSON.
fn body(answer: &Value) -> Value {
    answer["body"].as_str().and_then(|b| b.parse().ok()).unwrap_or(Value::Null)
}

/// A thing's name is an object's id too: keep them short and plain.
fn named(thing: &str) -> bool {
    (1..=40).contains(&thing.len()) && thing.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `asked`, one object per thing: an ordinary handler, one request at a time.
fn asked(req: Request) -> Response {
    if req.method == "POST" {
        sql::run("CREATE TABLE IF NOT EXISTS asked (n INTEGER NOT NULL)", &[]).unwrap();
        sql::run("INSERT INTO asked (rowid, n) VALUES (1, 1) ON CONFLICT (rowid) DO UPDATE SET n = n + 1", &[]).unwrap();
    }
    let n = sql::run("SELECT n FROM asked", &[]).ok().and_then(|rows| rows.first()?.first().cloned()).unwrap_or(json!(0));
    Response::json(200, &json!({ "asked": n }))
}

cell_async!(worker, asked);
