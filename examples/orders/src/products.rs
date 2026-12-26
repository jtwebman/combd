use crate::error::{Error, Result};
use crate::App;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "product_status", rename_all = "snake_case")]
pub enum Status {
    Draft,
    OnSale,
    Retired,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Product {
    id: i64,
    name: String,
    price: Decimal,
    weight_kg: Option<f64>,
    tags: Vec<String>,
    status: Status,
    stock: i32,
    details: sqlx::types::Json<serde_json::Value>,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
pub struct NewProduct {
    name: String,
    price: Decimal,
    weight_kg: Option<f64>,
    #[serde(default)]
    tags: Vec<String>,
    status: Status,
    stock: i32,
    #[serde(default)]
    details: serde_json::Value,
}

pub async fn create(State(app): State<App>, Json(p): Json<NewProduct>) -> Result<(StatusCode, Json<Product>)> {
    let made = sqlx::query_as(
        "INSERT INTO products (name, price, weight_kg, tags, status, stock, details)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
    )
    .bind(p.name)
    .bind(p.price)
    .bind(p.weight_kg)
    .bind(p.tags)
    .bind(p.status)
    .bind(p.stock)
    .bind(sqlx::types::Json(p.details))
    .fetch_one(&app.db)
    .await?;
    Ok((StatusCode::CREATED, Json(made)))
}

#[derive(Deserialize)]
pub struct Filter {
    tag: Option<String>,
    status: Option<Status>,
    max_price: Option<Decimal>,
}

pub async fn list(State(app): State<App>, Query(f): Query<Filter>) -> Result<Json<Vec<Product>>> {
    let found = sqlx::query_as(
        "SELECT * FROM products
         WHERE ($1::text IS NULL OR $1 = ANY (tags))
           AND ($2::product_status IS NULL OR status = $2)
           AND ($3::numeric IS NULL OR price <= $3)
         ORDER BY id LIMIT 100",
    )
    .bind(f.tag)
    .bind(f.status)
    .bind(f.max_price)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(found))
}

/// The ones asked for by id, in one query.
pub async fn by_ids(State(app): State<App>, Json(ids): Json<Vec<i64>>) -> Result<Json<Vec<Product>>> {
    Ok(Json(sqlx::query_as("SELECT * FROM products WHERE id = ANY ($1) ORDER BY id").bind(ids).fetch_all(&app.db).await?))
}

pub async fn put_photo(State(app): State<App>, Path(id): Path<i64>, headers: HeaderMap, bytes: Bytes) -> Result<StatusCode> {
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).filter(|k| k.starts_with("image/"));
    let kind = kind.ok_or_else(|| Error::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "want an image"))?;
    sqlx::query(
        "INSERT INTO photos (product_id, content_type, bytes) VALUES ($1, $2, $3)
         ON CONFLICT (product_id) DO UPDATE SET content_type = excluded.content_type, bytes = excluded.bytes",
    )
    .bind(id)
    .bind(kind)
    .bind(&bytes[..])
    .execute(&app.db)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn get_photo(State(app): State<App>, Path(id): Path<i64>) -> Result<impl IntoResponse> {
    let photo: Option<(String, Vec<u8>)> = sqlx::query_as("SELECT content_type, bytes FROM photos WHERE product_id = $1").bind(id).fetch_optional(&app.db).await?;
    let (kind, bytes) = photo.ok_or_else(|| Error::not_found("photo"))?;
    Ok(([(header::CONTENT_TYPE, kind)], bytes))
}
