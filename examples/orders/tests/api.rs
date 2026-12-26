//! The whole API, over HTTP, each test with a database of its own:
//! DATABASE_URL=postgres://... cargo test
//! (And in a cell: see `cell`.)

mod cell;

use axum::{routing::post, Json, Router};
use futures_util::{SinkExt, StreamExt};
use orders::{jobs, router, App, Config};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    at
}

struct Shop {
    at: String,
    http: Client,
    app: App,
    token: String,
    /// It's in one.
    cell: Option<cell::Cell>,
}

/// A shop with one user, and a payment provider that takes up to 100.
async fn shop(db: PgPool) -> Shop {
    let provider = Router::new().route(
        "/charge",
        post(|Json(ask): Json<Value>| async move { Json(json!({ "ok": ask["amount"].as_str().unwrap().parse::<f64>().unwrap() <= 100.0 })) }),
    );
    let payments_url = format!("{}/charge", listen(provider).await);
    let cell = match cell::combd() {
        Some(combd) => Some(cell::start(&combd, &db, &payments_url).await),
        None => None,
    };
    let app = App::new(db, Config { payments_url, site: "https://shop.example".into(), expire_after: Duration::from_secs(900) });
    let at = match &cell {
        Some(c) => c.at.clone(),
        None => listen(router(app.clone())).await,
    };
    let mut shop = Shop { at, http: Client::new(), app, token: String::new(), cell };
    let (status, session) = shop.post("/signup", json!({ "email": "ann@example.com", "password": "correct horse" })).await;
    assert_eq!(status, StatusCode::CREATED);
    shop.token = session["token"].as_str().unwrap().into();
    shop
}

impl Shop {
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let r = self.http.post(format!("{}{path}", self.at)).bearer_auth(&self.token).json(&body).send().await.unwrap();
        (r.status(), r.json().await.unwrap_or_default())
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let r = self.http.get(format!("{}{path}", self.at)).bearer_auth(&self.token).send().await.unwrap();
        (r.status(), r.json().await.unwrap_or_default())
    }

    async fn product(&self, name: &str, price: &str, stock: i32) -> i64 {
        let p = json!({ "name": name, "price": price, "weight_kg": 0.1, "tags": ["new", name], "status": "on_sale", "stock": stock, "details": { "color": "red" } });
        let (status, made) = self.post("/products", p).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["id"].as_i64().unwrap()
    }

    async fn stock(&self, id: i64) -> i64 {
        self.post("/products/by-ids", json!([id])).await.1[0]["stock"].as_i64().unwrap()
    }
}

#[sqlx::test]
async fn accounts(db: PgPool) {
    let shop = shop(db).await;
    let ann = json!({ "email": "ann@example.com", "password": "correct horse" });
    assert_eq!(shop.post("/signup", ann.clone()).await, (StatusCode::CONFLICT, json!({ "error": "that email has an account" })));
    assert_eq!(shop.post("/login", ann).await.0, StatusCode::OK);
    assert_eq!(shop.post("/login", json!({ "email": "ann@example.com", "password": "wrong horse" })).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(shop.post("/login", json!({ "email": "bob@example.com", "password": "correct horse" })).await.0, StatusCode::UNAUTHORIZED);
    let nobody = shop.http.post(format!("{}/orders", shop.at)).json(&json!([])).send().await.unwrap();
    assert_eq!(nobody.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn products_keep_what_they_were_given(db: PgPool) {
    let shop = shop(db).await;
    let pen = shop.product("pen", "1234567890.10", 3).await;
    shop.product("cup", "4.50", 1).await;
    let (_, all) = shop.get("/products?tag=pen&status=on_sale").await;
    let p = &all[0];
    assert_eq!((all.as_array().unwrap().len(), &p["id"], &p["price"], &p["weight_kg"]), (1, &json!(pen), &json!("1234567890.10"), &json!(0.1)));
    assert_eq!((&p["tags"], &p["status"], &p["details"]), (&json!(["new", "pen"]), &json!("on_sale"), &json!({ "color": "red" })));
    assert_eq!(shop.get("/products?max_price=5").await.1.as_array().unwrap().len(), 1);
    assert_eq!(shop.get("/products?status=retired").await.1, json!([]));
    let free = json!({ "name": "free", "price": "0", "status": "draft", "stock": 1 });
    assert_eq!(shop.post("/products", free).await, (StatusCode::UNPROCESSABLE_ENTITY, json!({ "error": "a price is more than 0" })));
}

#[sqlx::test]
async fn photos_go_up_and_come_down(db: PgPool) {
    let shop = shop(db).await;
    let at = format!("{}/products/{}/photo", shop.at, shop.product("pen", "1.00", 1).await);
    let photo: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let put = |kind: &'static str, bytes: Vec<u8>| shop.http.put(&at).bearer_auth(&shop.token).header("content-type", kind).body(bytes).send();
    assert_eq!(put("text/plain", vec![1]).await.unwrap().status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(put("image/png", vec![0; 6 << 20]).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(shop.http.get(&at).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(put("image/png", photo.clone()).await.unwrap().status(), StatusCode::NO_CONTENT);
    let got = shop.http.get(&at).send().await.unwrap();
    assert_eq!(got.headers()["content-type"], "image/png");
    assert!(got.bytes().await.unwrap() == photo);
}

#[sqlx::test]
async fn orders_take_stock_or_nothing(db: PgPool) {
    let shop = shop(db).await;
    let (pen, cup) = (shop.product("pen", "1.10", 5).await, shop.product("cup", "4.50", 1).await);
    let item = |id: i64, n: i32| json!({ "product_id": id, "quantity": n });
    // The cups run out, so the pens go back.
    assert_eq!(shop.post("/orders", json!([item(pen, 3), item(cup, 2)])).await, (StatusCode::CONFLICT, json!({ "error": "not enough in stock" })));
    assert_eq!((shop.stock(pen).await, shop.stock(cup).await), (5, 1));
    let (status, order) = shop.post("/orders", json!([item(pen, 3), item(cup, 1)])).await;
    assert_eq!((status, &order["total"], &order["status"]), (StatusCode::CREATED, &json!("7.80"), &json!("open")));
    assert_eq!((shop.stock(pen).await, shop.stock(cup).await), (2, 0));

    let path = format!("/orders/{}", order["id"].as_str().unwrap());
    assert_eq!(shop.get(&path).await.1, order);
    let (status, paid) = shop.post(&format!("{path}/pay"), json!(null)).await;
    assert_eq!((status, &paid["status"]), (StatusCode::OK, &json!("paid")));
    assert_eq!(shop.post(&format!("{path}/pay"), json!(null)).await.0, StatusCode::NOT_FOUND, "paid already");

    let gold = shop.product("gold", "100.01", 1).await;
    let (_, order) = shop.post("/orders", json!([item(gold, 1)])).await;
    assert_eq!(shop.post(&format!("/orders/{}/pay", order["id"].as_str().unwrap()), json!(null)).await.0, StatusCode::PAYMENT_REQUIRED);

    let csv = shop.http.get(format!("{}/orders.csv", shop.at)).bearer_auth(&shop.token).send().await.unwrap().text().await.unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!((lines.len(), lines[0]), (3, "id,status,total,created_at"));
    assert!(lines[1].contains(",Paid,7.80,") && lines[2].contains(",Open,100.01,"), "{csv}");
}

/// Many at once for the last few: exactly as many get one.
#[sqlx::test]
async fn nothing_is_sold_twice(db: PgPool) {
    let shop = shop(db).await;
    let pen = shop.product("pen", "1.00", 5).await;
    let all = futures_util::future::join_all((0..20).map(|_| shop.post("/orders", json!([{ "product_id": pen, "quantity": 1 }])))).await;
    assert_eq!(all.iter().filter(|r| r.0 == StatusCode::CREATED).count(), 5);
    assert_eq!(all.iter().filter(|r| r.0 == StatusCode::CONFLICT).count(), 15);
    assert_eq!(shop.stock(pen).await, 0);
}

#[sqlx::test]
async fn unpaid_orders_expire_and_watchers_hear(db: PgPool) {
    let shop = shop(db).await;
    let pen = shop.product("pen", "2.00", 5).await;
    if shop.cell.is_some() {
        return expires_in_a_cell(shop, pen).await;
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{}/live", shop.at.replace("http", "ws"))).await.unwrap();
    ws.send(Message::text("ping")).await.unwrap();
    assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("pong"));
    let (_, order) = shop.post("/orders", json!([{ "product_id": pen, "quantity": 2 }])).await;
    let mut heard = async || serde_json::from_str::<Value>(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(heard().await, json!({ "order": order["id"], "status": "open", "total": "4.00" }));

    assert_eq!(jobs::expire_once(&shop.app).await.unwrap(), 0, "not yet");
    sqlx::query("UPDATE orders SET created_at = now() - interval '1 hour'").execute(&shop.app.db).await.unwrap();
    let job = tokio::spawn(jobs::expire_orders(shop.app.clone(), Duration::from_millis(50)));
    assert_eq!(heard().await, json!({ "order": order["id"], "status": "expired", "total": "4.00" }));
    job.abort();
    assert_eq!(shop.stock(pen).await, 5);
}

/// Nobody can watch there yet, and the job comes each minute.
async fn expires_in_a_cell(shop: Shop, pen: i64) {
    assert!(shop.http.get(format!("{}/live", shop.at)).send().await.unwrap().status().is_client_error());
    assert_eq!(shop.get("/").await.0, StatusCode::NOT_FOUND, "the job isn't for everyone");
    let (_, order) = shop.post("/orders", json!([{ "product_id": pen, "quantity": 2 }])).await;
    assert_eq!(shop.stock(pen).await, 3);
    sqlx::query("UPDATE orders SET created_at = now() - interval '1 hour'").execute(&shop.app.db).await.unwrap();
    let back = async { while shop.stock(pen).await != 5 { tokio::time::sleep(Duration::from_millis(500)).await } };
    tokio::time::timeout(Duration::from_secs(150), back).await.expect("it never expired");
    assert_eq!(shop.get(&format!("/orders/{}", order["id"].as_str().unwrap())).await.1["status"], "expired");
}

#[sqlx::test]
async fn browsers_and_logs_get_their_headers(db: PgPool) {
    let shop = shop(db).await;
    let ask = |origin: &'static str| {
        shop.http.request(reqwest::Method::OPTIONS, format!("{}/orders", shop.at)).header("origin", origin).header("access-control-request-method", "POST").send()
    };
    assert_eq!(ask("https://shop.example").await.unwrap().headers()["access-control-allow-origin"], "https://shop.example");
    let r = shop.http.get(format!("{}/health", shop.at)).header("x-request-id", "abc").send().await.unwrap();
    assert_eq!((r.headers()["x-request-id"].to_str().unwrap(), r.status()), ("abc", StatusCode::OK));
    let r = shop.http.get(format!("{}/health", shop.at)).send().await.unwrap();
    assert!(r.headers().contains_key("x-request-id"));
}
