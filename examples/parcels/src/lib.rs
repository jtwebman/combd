//! Parcels, and the places they've been. The router is plain axum, and the
//! queries plain sqlx. `main.rs` serves it on this machine, and the line
//! with `serve!` in a cell.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

combd_axum::serve!(app().await);

/// The app, connected and ready. In a cell, once for each instance.
pub async fn app() -> Router {
    tracing_subscriber::fmt().with_ansi(false).init();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let db = PgPoolOptions::new().connect(&url).await.expect("a database");
    sqlx::migrate!().run(&db).await.expect("the tables");
    tracing::info!("ready");
    router(db)
}

pub fn router(db: PgPool) -> Router {
    Router::new()
        .route("/parcels", post(add))
        .route("/parcels/{code}", get(show))
        .route("/parcels/{code}/stops", post(stop))
        .route("/stops.csv", get(export))
        .layer(RequestBodyLimitLayer::new(10_000))
        .layer(TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, Duration::from_secs(10)))
        .layer(TraceLayer::new_for_http())
        .with_state(db)
}

#[derive(Deserialize, Serialize)]
struct Parcel {
    code: String,
    goes_to: String,
    #[serde(default)]
    stops: Vec<String>,
}

async fn add(State(db): State<PgPool>, Json(p): Json<Parcel>) -> Result<StatusCode, Failed> {
    if p.code.is_empty() || p.code.len() > 40 {
        return Ok(StatusCode::UNPROCESSABLE_ENTITY);
    }
    // All of it, or nothing.
    let mut tx = db.begin().await?;
    sqlx::query("INSERT INTO parcels (code, goes_to) VALUES ($1, $2)").bind(&p.code).bind(&p.goes_to).execute(&mut *tx).await?;
    for place in &p.stops {
        sqlx::query("INSERT INTO stops (parcel, place) VALUES ($1, $2)").bind(&p.code).bind(place).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::CREATED)
}

async fn show(State(db): State<PgPool>, Path(code): Path<String>) -> Result<Json<Parcel>, Failed> {
    // Both at once.
    let (goes_to, stops) = tokio::try_join!(
        sqlx::query_scalar("SELECT goes_to FROM parcels WHERE code = $1").bind(&code).fetch_one(&db),
        sqlx::query_scalar("SELECT place FROM stops WHERE parcel = $1 ORDER BY id").bind(&code).fetch_all(&db),
    )?;
    Ok(Json(Parcel { code, goes_to, stops }))
}

async fn stop(State(db): State<PgPool>, Path(code): Path<String>, place: String) -> Result<StatusCode, Failed> {
    sqlx::query("INSERT INTO stops (parcel, place) VALUES ($1, $2)").bind(code).bind(place).execute(&db).await?;
    Ok(StatusCode::CREATED)
}

/// Every stop there's been, as it's read: however many there are, only a few
/// are in memory.
async fn export(State(db): State<PgPool>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        let mut rows = sqlx::query_as::<_, (String, String)>("SELECT parcel, place FROM stops ORDER BY id").fetch(&db);
        loop {
            let line = match rows.try_next().await {
                Ok(Some((parcel, place))) => Ok(format!("{},{}\n", quoted(&parcel), quoted(&place))),
                Ok(None) => return,
                Err(e) => Err(e), // the download breaks off, and never looks whole
            };
            let last = line.is_err();
            if tx.send(line).await.is_err() || last {
                return; // the client is gone
            }
        }
    });
    ([("content-type", "text/csv; charset=utf-8")], Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))).into_response()
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

struct Failed(sqlx::Error);

impl From<sqlx::Error> for Failed {
    fn from(e: sqlx::Error) -> Failed {
        Failed(e)
    }
}

impl IntoResponse for Failed {
    fn into_response(self) -> Response {
        let db = self.0.as_database_error();
        if matches!(self.0, sqlx::Error::RowNotFound) || db.is_some_and(|e| e.is_foreign_key_violation()) {
            return StatusCode::NOT_FOUND.into_response();
        }
        if db.is_some_and(|e| e.is_unique_violation()) {
            return (StatusCode::CONFLICT, "that code is taken").into_response();
        }
        tracing::error!("{}", self.0);
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    /// What's refused before a database is asked: there's none here.
    #[tokio::test]
    async fn bad_requests() {
        let app = router(PgPoolOptions::new().connect_lazy("postgres://127.0.0.1:1/none").unwrap());
        let post = |body: String| axum::http::Request::post("/parcels").header("content-type", "application/json").body(Body::from(body)).unwrap();
        for (body, want) in [("{".into(), 400), (r#"{"code": "", "goes_to": "x"}"#.into(), 422), (format!("\"{}\"", "x".repeat(10_000)), 413)] {
            assert_eq!(app.clone().oneshot(post(body)).await.unwrap().status(), want);
        }
    }
}
