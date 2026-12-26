use crate::live::Event;
use crate::orders::Status;
use crate::App;
use axum::http::{Method, StatusCode};
use rust_decimal::Decimal;
use std::time::Duration;
use uuid::Uuid;

/// Until the program ends: orders nobody paid for give back their stock.
pub async fn expire_orders(app: App, every: Duration) {
    let mut beat = tokio::time::interval(every);
    loop {
        beat.tick().await;
        match expire_once(&app).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(n, "orders expired"),
            Err(e) => tracing::error!(error = %e, "expiring orders"),
        }
    }
}

/// The same, in a cell, which has no forever: combd asks each minute, with a
/// method that nobody outside can send.
pub async fn on_schedule(app: App, method: Method) -> StatusCode {
    if method.as_str() != "CRON" {
        return StatusCode::NOT_FOUND;
    }
    match expire_once(&app).await {
        Ok(_) => StatusCode::NO_CONTENT,
        Err(e) => {
            tracing::error!(error = %e, "expiring orders");
            StatusCode::INTERNAL_SERVER_ERROR // it asks again
        }
    }
}

pub async fn expire_once(app: &App) -> sqlx::Result<usize> {
    let mut tx = app.db.begin().await?;
    let gone: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "UPDATE orders SET status = 'expired' WHERE id IN (
             SELECT id FROM orders WHERE status = 'open' AND created_at < now() - $1::interval
             ORDER BY created_at LIMIT 100 FOR UPDATE SKIP LOCKED)
         RETURNING id, total",
    )
    .bind(app.config.expire_after)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = gone.iter().map(|g| g.0).collect();
    sqlx::query(
        "UPDATE products p SET stock = stock + i.quantity
         FROM (SELECT product_id, sum(quantity)::int AS quantity FROM order_items WHERE order_id = ANY ($1) GROUP BY 1) i
         WHERE p.id = i.product_id",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    for (order, total) in &gone {
        app.live.send(Event { order: *order, status: Status::Expired, total: *total }).ok();
    }
    Ok(gone.len())
}
