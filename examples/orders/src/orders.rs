use crate::auth::User;
use crate::error::{Error, Result};
use crate::live::Event;
use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "order_status", rename_all = "snake_case")]
pub enum Status {
    Open,
    Paid,
    Expired,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Order {
    id: Uuid,
    status: Status,
    total: Decimal,
    created_at: DateTime<Utc>,
    paid_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
pub struct Item {
    product_id: i64,
    quantity: i32,
}

/// All of it or none: a product that's sold out undoes the ones before it.
pub async fn create(State(app): State<App>, Extension(User(user)): Extension<User>, Json(mut items): Json<Vec<Item>>) -> Result<(StatusCode, Json<Order>)> {
    if items.is_empty() {
        return Err(Error::new(StatusCode::UNPROCESSABLE_ENTITY, "an order has something in it"));
    }
    // In one order everywhere, so two orders can't wait on each other.
    items.sort_by_key(|i| i.product_id);
    let id = Uuid::new_v4();
    let mut tx = app.db.begin().await?;
    sqlx::query("INSERT INTO orders (id, user_id, total) VALUES ($1, $2, 0)").bind(id).bind(user).execute(&mut *tx).await?;
    let mut total = Decimal::ZERO;
    for item in &items {
        let price: Decimal = sqlx::query_scalar("UPDATE products SET stock = stock - $2 WHERE id = $1 AND status = 'on_sale' RETURNING price")
            .bind(item.product_id)
            .bind(item.quantity)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| Error::not_found("product on sale"))?;
        sqlx::query("INSERT INTO order_items (order_id, product_id, quantity, price) VALUES ($1, $2, $3, $4)")
            .bind(id)
            .bind(item.product_id)
            .bind(item.quantity)
            .bind(price)
            .execute(&mut *tx)
            .await?;
        total += price * Decimal::from(item.quantity);
    }
    let order: Order = sqlx::query_as("UPDATE orders SET total = $2 WHERE id = $1 RETURNING *").bind(id).bind(total).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    app.live.send(Event { order: id, status: order.status, total }).ok();
    tracing::info!(order = %id, %total, items = items.len(), "ordered");
    Ok((StatusCode::CREATED, Json(order)))
}

pub async fn get(State(app): State<App>, Extension(User(user)): Extension<User>, Path(id): Path<Uuid>) -> Result<Json<Order>> {
    let order = sqlx::query_as("SELECT * FROM orders WHERE id = $1 AND user_id = $2").bind(id).bind(user).fetch_optional(&app.db).await?;
    order.map(Json).ok_or_else(|| Error::not_found("order"))
}

#[derive(Deserialize)]
struct Charged {
    ok: bool,
}

/// Charge for it, at the payment provider.
pub async fn pay(State(app): State<App>, Extension(User(user)): Extension<User>, Path(id): Path<Uuid>) -> Result<Json<Order>> {
    let total: Decimal = sqlx::query_scalar("SELECT total FROM orders WHERE id = $1 AND user_id = $2 AND status = 'open'")
        .bind(id)
        .bind(user)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(|| Error::not_found("open order"))?;
    let failed = |e: reqwest::Error| {
        tracing::warn!(order = %id, error = %e, "the payment provider failed");
        Error::new(StatusCode::BAD_GATEWAY, "the payment provider failed")
    };
    let answer = app.http.post(&app.config.payments_url).header("idempotency-key", id.to_string()).json(&json!({ "order": id, "amount": total })).send().await;
    let charged: Charged = answer.and_then(|r| r.error_for_status()).map_err(failed)?.json().await.map_err(failed)?;
    if !charged.ok {
        return Err(Error::new(StatusCode::PAYMENT_REQUIRED, "the card was declined"));
    }
    let order: Order = sqlx::query_as("UPDATE orders SET status = 'paid', paid_at = now() WHERE id = $1 RETURNING *").bind(id).fetch_one(&app.db).await?;
    app.live.send(Event { order: id, status: order.status, total }).ok();
    Ok(Json(order))
}

/// Every order of this user's, as CSV, sent as the rows come.
pub async fn export(State(app): State<App>, Extension(User(user)): Extension<User>) -> impl IntoResponse {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, sqlx::Error>>(16);
    tokio::spawn(async move {
        let mut rows = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE user_id = $1 ORDER BY created_at, id").bind(user).fetch(&app.db);
        while let Some(row) = rows.next().await {
            let line = row.map(|o| Bytes::from(format!("{},{:?},{},{}\n", o.id, o.status, o.total, o.created_at.to_rfc3339())));
            if tx.send(line).await.is_err() {
                break; // they've gone
            }
        }
    });
    let lines = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|line| (line, rx)) });
    let head = futures_util::stream::once(async { Ok(Bytes::from("id,status,total,created_at\n")) });
    ([(header::CONTENT_TYPE, "text/csv")], Body::from_stream(head.chain(lines)))
}
