use crate::{Done, Out};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use rust_decimal::Decimal;
use sqlx::postgres::types::{Oid, PgInterval, PgMoney, PgRange};
use sqlx::types::Json;
use sqlx::{FromRow, PgPool, Row, Type};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Type)]
#[sqlx(type_name = "mood", rename_all = "snake_case")]
pub enum Mood {
    Sad,
    SoSo,
}

#[derive(Clone, Copy, Debug, Type)]
#[repr(i32)]
enum Level {
    Low = 1,
    High = 10,
}

#[derive(Clone, Debug, Type)]
#[sqlx(transparent)]
struct Email(String);

#[derive(Clone, Debug, Type)]
#[sqlx(type_name = "place")]
struct Place {
    name: String,
    at: Option<i32>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Extra {
    tags: Vec<String>,
}

/// A value out and back, and what the server took it for.
macro_rules! there_and_back {
    ($db:ident, $out:ident, $($t:ty: $v:expr),* $(,)?) => { $({
        let v: $t = $v;
        // (Its own words for each: sqlx keeps a statement by them alone.)
        let q = concat!("SELECT $1, pg_typeof($1)::text, $1::text -- ", stringify!($t));
        let r = sqlx::query_as::<_, ($t, String, String)>(q).bind(v).fetch_one($db).await;
        $out.got(stringify!($t), r);
    })* };
}

pub async fn scalars(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
    there_and_back!(db, out,
        bool: true, i8: -7, i16: i16::MIN, i32: i32::MAX, i64: i64::MIN, f32: 1.1, f64: 0.1, f64: f64::NAN, f64: f64::NEG_INFINITY,
        String: "h\u{e9}llo; \"q\" \\ '".into(), Vec<u8>: vec![0, 1, 255], Uuid: Uuid::from_u128(7), Oid: Oid(26),
        Decimal: "12.50".parse().unwrap(), Decimal: "-79228162514264337593543950335".parse().unwrap(), Decimal: "0.0000000000000000000000000001".parse().unwrap(),
        NaiveDate: "2026-12-25".parse().unwrap(), NaiveTime: "19:23:00.123456".parse().unwrap(), NaiveDateTime: "2026-12-25T19:23:00.123456".parse().unwrap(),
        DateTime<Utc>: at("2026-12-25T19:23:00.123456Z"), DateTime<Utc>: at("1901-01-01T00:00:00Z"), DateTime<FixedOffset>: "2026-12-25T19:23:00+02:00".parse().unwrap(),
        Json<Extra>: Json(Extra { tags: vec!["a".into(), "\"".into()] }), serde_json::Value: serde_json::json!({ "b": [1, 2.5, null], "a": 9007199254740993i64 }),
        PgInterval: PgInterval { months: 14, days: -3, microseconds: 1 }, PgMoney: PgMoney(1250), PgRange<i32>: (3..9).into(), PgRange<DateTime<Utc>>: (at("2026-01-01T00:00:00Z")..).into(),
    );
    let mut c = db.acquire().await?;
    for _ in 0..2 {
        out.got("the same words, as bool", sqlx::query_scalar::<_, bool>("SELECT $1").bind(true).fetch_one(&mut *c).await);
        out.got("the same words, as int", sqlx::query_scalar::<_, i32>("SELECT $1").bind(1).fetch_one(&mut *c).await);
    }
    out.got("str", sqlx::query_scalar::<_, String>("SELECT $1 || $2").bind("a").bind("b".to_string()).fetch_one(db).await);
    out.got("bytes", sqlx::query_scalar::<_, Vec<u8>>("SELECT $1 || '\\x00ff'::bytea").bind(&[1u8, 2][..]).fetch_one(db).await);
    out.got("char(4)", sqlx::query_scalar::<_, String>("SELECT 'ab'::char(4)").fetch_one(db).await);
    out.got("numeric NaN", sqlx::query_scalar::<_, Decimal>("SELECT 'NaN'::numeric").fetch_one(db).await);
    out.got("void", sqlx::query_scalar::<_, ()>("SELECT pg_notify('nobody', '')").fetch_one(db).await);
    Ok(())
}

pub async fn nulls(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    there_and_back!(db, out, Option<i64>: Some(3));
    out.got("none", sqlx::query_as::<_, (Option<i64>, Option<String>, Option<Mood>, Option<Vec<i32>>)>("SELECT $1, $2, NULL::text::mood, $3").bind(None::<i64>).bind(None::<&str>).bind(None::<Vec<i32>>).fetch_one(db).await);
    out.got("null as i64", sqlx::query_scalar::<_, i64>("SELECT NULL::int8").fetch_one(db).await);
    out.got("no rows", sqlx::query_scalar::<_, i64>("SELECT 1::int8 WHERE false").fetch_one(db).await);
    out.got("no row, optional", sqlx::query_scalar::<_, i64>("SELECT 1::int8 WHERE false").fetch_optional(db).await);
    out.got("no columns", sqlx::query("SELECT").fetch_all(db).await.map(|r| (r.len(), r.first().map(|r| r.len()))));
    Ok(())
}

pub async fn arrays(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    there_and_back!(db, out,
        Vec<i32>: vec![1, 2], Vec<i64>: vec![], Vec<Option<i64>>: vec![Some(1), None], Vec<String>: vec!["a,b".into(), "NULL".into(), "".into()], Vec<bool>: vec![true, false],
        Vec<Uuid>: vec![Uuid::from_u128(1)], Vec<Decimal>: vec!["1.10".parse().unwrap()], Vec<f64>: vec![1.5], Vec<Vec<u8>>: vec![vec![0], vec![]],
        Vec<DateTime<Utc>>: vec!["2026-12-25T00:00:00Z".parse().unwrap()], Vec<Mood>: vec![Mood::SoSo, Mood::Sad], Vec<Json<Extra>>: vec![Json(Extra { tags: vec![] })],
    );
    out.got("any", sqlx::query_scalar::<_, i32>("SELECT i FROM generate_series(1, 9) i WHERE i = ANY($1) ORDER BY i").bind(&[2, 4, 11][..]).fetch_all(db).await);
    out.got("two deep", sqlx::query_scalar::<_, Vec<i32>>("SELECT ARRAY[[1,2],[3,4]]").fetch_one(db).await);
    Ok(())
}

pub async fn own(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    there_and_back!(db, out, Mood: Mood::SoSo, Option<Mood>: None, Email: Email("a@x".into()), Level: Level::High);
    there_and_back!(db, out, Place: Place { name: "x, (y)".into(), at: None });
    out.got("low", sqlx::query_scalar::<_, Level>("SELECT $1").bind(Level::Low).fetch_one(db).await);
    out.got("not a level", sqlx::query_scalar::<_, Level>("SELECT 3").fetch_one(db).await);
    out.got("compared", sqlx::query_scalar::<_, bool>("SELECT 'sad'::mood = $1").bind(Mood::Sad).fetch_one(db).await);
    out.got("not a mood", sqlx::query_scalar::<_, Mood>("SELECT 'odd'::mood").fetch_one(db).await);
    out.got("a domain", sqlx::query_scalar::<_, i64>("SELECT 5::cents").fetch_one(db).await);
    out.got("over a domain's rule", sqlx::query("SELECT $1::cents").bind(-1i64).fetch_one(db).await.map(|_| ()));
    let mut tx = db.begin().await?;
    out.got("in a transaction", sqlx::query_scalar::<_, Vec<Mood>>("SELECT ARRAY[$1]").bind(Mood::Sad).fetch_one(&mut *tx).await);
    Ok(())
}

#[derive(Debug, FromRow)]
#[allow(dead_code)]
struct Item {
    id: i64,
    #[sqlx(rename = "called")]
    name: String,
    #[sqlx(json)]
    extra: Extra,
    #[sqlx(default)]
    missing: Option<i32>,
    #[sqlx(try_from = "i64")]
    size: u64,
    #[sqlx(skip)]
    skipped: u8,
    #[sqlx(flatten)]
    price: Price,
}

#[derive(Debug, FromRow)]
#[allow(dead_code)]
struct Price {
    price: Decimal,
}

pub async fn rows(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let q = "SELECT 7::int8 AS id, 'kettle' AS called, '{\"tags\": [\"a\"]}'::jsonb AS extra, 5::int8 AS size, 9.99::numeric AS price";
    out.got("derived", sqlx::query_as::<_, Item>(q).fetch_one(db).await);
    out.got("a column that isn't there", sqlx::query_as::<_, Item>("SELECT 1::int8 AS id").fetch_one(db).await);
    out.got("too small", sqlx::query_as::<_, Item>(&q.replace("5::", "'-5'::")).fetch_one(db).await);
    let r = sqlx::query(q).fetch_one(db).await?;
    use sqlx::{Column, TypeInfo};
    out.say("columns", r.columns().iter().map(|c| (c.ordinal(), c.name(), c.type_info().name())).collect::<Vec<_>>());
    out.got("by name", r.try_get::<String, _>("called"));
    out.got("by place", r.try_get::<i64, _>(3));
    out.got("past the end", r.try_get::<i64, _>(9));
    out.got("map", sqlx::query("SELECT i FROM generate_series(1, 3) i").map(|r: sqlx::postgres::PgRow| r.get::<i32, _>(0) * 2).fetch_all(db).await);
    out.got("two of a name", sqlx::query("SELECT 1 AS a, 2 AS a").fetch_one(db).await.map(|r| r.get::<i32, _>("a")));
    Ok(())
}

pub async fn wrong_types(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    out.got("text as i32", sqlx::query_scalar::<_, i32>("SELECT 'x'").fetch_one(db).await);
    out.got("int4 as i64", sqlx::query_scalar::<_, i64>("SELECT 1").fetch_one(db).await);
    out.got("numeric as f64", sqlx::query_scalar::<_, f64>("SELECT 1.5").fetch_one(db).await);
    out.got("enum as text", sqlx::query_scalar::<_, String>("SELECT 'sad'::mood").fetch_one(db).await);
    out.got("text for an int", sqlx::query_scalar::<_, i32>("SELECT 1 + $1").bind("1").fetch_one(db).await);
    out.got("too few", sqlx::query("SELECT $1::int4, $2::int4").bind(1).fetch_one(db).await.map(|_| ()));
    out.got("too many", sqlx::query("SELECT 1").bind(1).fetch_one(db).await.map(|_| ()));
    out.got("a type that isn't there", sqlx::query("SELECT $1").bind(Nowhere::Here).fetch_one(db).await.map(|_| ()));
    Ok(())
}

#[derive(Type)]
#[sqlx(type_name = "nowhere", rename_all = "lowercase")]
enum Nowhere {
    Here,
}
