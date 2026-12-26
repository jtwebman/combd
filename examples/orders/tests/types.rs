//! Values that are easy to lose on the way to Postgres and back.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sqlx::types::Json;
use sqlx::PgPool;

#[sqlx::test]
async fn values_come_back_as_they_went(db: PgPool) {
    let at: DateTime<Utc> = "2026-12-25T01:02:03.456789Z".parse().unwrap();
    let day = NaiveDate::from_ymd_opt(1999, 12, 31).unwrap();
    let price: Decimal = "12345678901234567890.123456".parse().unwrap();
    let bytes: Vec<u8> = (0..=255).collect();
    let row: (i64, Decimal, DateTime<Utc>, NaiveDate, Vec<u8>, Option<String>) = sqlx::query_as("SELECT $1, $2, $3, $4, $5, $6")
        .bind(i64::MAX - 1)
        .bind(price)
        .bind(at)
        .bind(day)
        .bind(&bytes)
        .bind(None::<String>)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(row, (i64::MAX - 1, price, at, day, bytes, None));
    let list: Vec<Option<i32>> = vec![Some(1), None, Some(-3)];
    let (back, json): (Vec<Option<i32>>, Json<serde_json::Value>) =
        sqlx::query_as("SELECT $1, $2").bind(&list).bind(Json(serde_json::json!({ "n": 9007199254740993i64 }))).fetch_one(&db).await.unwrap();
    assert_eq!((back, json.0["n"].as_i64()), (list, Some(9007199254740993)));
}

#[sqlx::test]
async fn floats_that_are_not_numbers(db: PgPool) {
    let (nan, up, down, small): (f64, f64, f32, f64) = sqlx::query_as("SELECT $1, $2, $3, $4").bind(f64::NAN).bind(f64::INFINITY).bind(f32::NEG_INFINITY).bind(f64::MIN_POSITIVE).fetch_one(&db).await.unwrap();
    assert!(nan.is_nan() && up == f64::INFINITY && down == f32::NEG_INFINITY && small == f64::MIN_POSITIVE);
}

#[sqlx::test]
async fn an_error_says_what_and_where(db: PgPool) {
    let e = sqlx::query("INSERT INTO products (name, price) VALUES ('x', -1)").execute(&db).await.unwrap_err();
    let e = e.as_database_error().unwrap().downcast_ref::<sqlx::postgres::PgDatabaseError>();
    assert_eq!((e.code(), e.constraint(), e.table()), ("23514", Some("products_price_positive"), Some("products")));
    // A transaction that's dropped leaves nothing.
    let mut tx = db.begin().await.unwrap();
    sqlx::query("INSERT INTO products (name, price) VALUES ('x', 1)").execute(&mut *tx).await.unwrap();
    drop(tx);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM products").fetch_one(&db).await.unwrap();
    assert_eq!(n, 0);
}
