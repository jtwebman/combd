//! Rooms, booked a day at a time. It's sqlx as in any other app: migrations,
//! an enum, a transaction, an error told by the constraint it broke, and a
//! result read as it comes. Only the pool's URL is combd's.

use chrono::NaiveDate;
use combd_sdk::{cell_async, json, Request, Response};
use futures_util::TryStreamExt;
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Debug, serde::Deserialize, serde::Serialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "room", rename_all = "lowercase")]
enum Room {
    Garden,
    Library,
    Attic,
}

#[derive(serde::Deserialize, serde::Serialize, sqlx::FromRow)]
struct Booking {
    room: Room,
    day: NaiveDate,
    guest: String,
}

/// This instance's pool, with the tables there. (Many instances may start at
/// once: sqlx takes a lock, and only the first has work to do.)
async fn db() -> Result<&'static PgPool, sqlx::Error> {
    static DB: OnceLock<PgPool> = OnceLock::new();
    if DB.get().is_none() {
        let pool = PgPoolOptions::new().max_connections(20).connect("postgres://main").await?;
        sqlx::migrate!().run(&pool).await?;
        let _ = DB.set(pool);
    }
    Ok(DB.get().expect("set above"))
}

/// The guest, new or known, and the booking: both or neither.
async fn book(db: &PgPool, b: &Booking) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let guest: i64 = sqlx::query_scalar("INSERT INTO guests (name) VALUES ($1) ON CONFLICT (name) DO UPDATE SET name = excluded.name RETURNING id").bind(&b.guest).fetch_one(&mut *tx).await?;
    sqlx::query("INSERT INTO bookings (room, day, guest) VALUES ($1, $2, $3)").bind(&b.room).bind(b.day).bind(guest).execute(&mut *tx).await?;
    tx.commit().await
}

async fn route(req: &Request<'_>) -> Result<Response, sqlx::Error> {
    let db = db().await?;
    match (req.method, req.path) {
        ("POST", "/api/bookings") => {
            let Ok(b) = serde_json::from_slice::<Booking>(req.bytes) else {
                return Ok(Response::json(400, &json!({ "error": "want a room, a day, and a guest" })));
            };
            match book(db, &b).await {
                Ok(()) => Ok(Response::json(201, &json!(b))),
                Err(sqlx::Error::Database(e)) if e.constraint() == Some("one_a_day") => Ok(Response::json(409, &json!({ "error": "that room is taken that day" }))),
                Err(e) => Err(e),
            }
        }
        ("GET", "/api/bookings") => {
            let all: Vec<Booking> = sqlx::query_as("SELECT room, day, g.name AS guest FROM bookings b JOIN guests g ON g.id = b.guest ORDER BY day, room LIMIT 100").fetch_all(db).await?;
            Ok(Response::json(200, &json!(all)))
        }
        // Every booking there ever was, a few at a time.
        ("GET", "/api/guests") => {
            let mut days = BTreeMap::<String, u32>::new();
            let mut rows = sqlx::query_as::<_, (String,)>("SELECT g.name FROM bookings b JOIN guests g ON g.id = b.guest").fetch(db);
            while let Some((guest,)) = rows.try_next().await? {
                *days.entry(guest).or_default() += 1;
            }
            Ok(Response::json(200, &json!(days)))
        }
        _ => Ok(Response::json(404, &json!({ "error": "not found" }))),
    }
}

async fn handle(req: Request<'_>) -> Response {
    route(&req).await.unwrap_or_else(|e| {
        println!("{} {}: {e}", req.method, req.path);
        Response::json(500, &json!({ "error": "something went wrong" }))
    })
}

cell_async!(handle);
