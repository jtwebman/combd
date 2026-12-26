use crate::types::Mood;
use crate::{Done, Out};
use futures_util::{StreamExt, TryStreamExt};
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use sqlx::{Acquire, Column, Connection, Executor, PgConnection, PgPool, QueryBuilder, Row, Statement};
use std::time::Duration;

async fn count(db: &PgPool, what: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM users WHERE name = $1").bind(what).fetch_one(db).await
}

async fn add(db: impl sqlx::PgExecutor<'_>, name: &str) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("INSERT INTO users (name, email) VALUES ($1, $1 || '@x')").bind(name).execute(db).await?.rows_affected())
}

pub async fn errors(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    out.got("add", add(db, "ann").await);
    out.got("unique", add(db, "ann").await);
    let go = |q: &'static str| async move { sqlx::query(q).execute(db).await.map(|r| r.rows_affected()) };
    out.got("not null", go("INSERT INTO users (email) VALUES ('b@x')").await);
    out.got("check", go("INSERT INTO users (name, email) VALUES ('', 'c@x')").await);
    out.got("foreign key", go("INSERT INTO posts (author) VALUES (999999)").await);
    out.got("no table", go("SELECT * FROM nowhere").await);
    out.got("no column", go("SELECT nam FROM users").await);
    out.got("syntax", go("SELEC 1").await);
    out.got("division", go("SELECT 1 / 0").await);
    out.got("raised", go("DO $$ BEGIN RAISE EXCEPTION 'no %', 1 USING ERRCODE = 'P0042', HINT = 'try', DETAIL = 'more', TABLE = 'users'; END $$").await);
    out.got("two statements", go("SELECT 1; SELECT 2").await);
    out.got("empty", go("").await);
    out.got("a zero byte", go("SELECT 1 -- \0 more of it").await);
    out.got("a zero byte in a script", db.execute("SELECT 1 -- \0 more of it").await.map(|_| ()));
    out.got("rows changed", go("UPDATE users SET age = 3 WHERE name = 'ann'").await);
    out.got("rows read", go("SELECT i FROM generate_series(1, 7) i").await);
    out.got("fine after them", count(db, "ann").await);
    Ok(())
}

pub async fn transactions(db: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let mut tx = db.begin().await?;
    add(&mut *tx, "tx1").await?;
    out.got("others don't see it", count(db, "tx1").await);
    tx.commit().await?;
    out.got("committed", count(db, "tx1").await);

    let mut tx = db.begin().await?;
    add(&mut *tx, "tx2").await?;
    tx.rollback().await?;
    out.got("rolled back", count(db, "tx2").await);

    // Dropped, on a pool of one: the next statement comes after its end.
    let one = PgPoolOptions::new().max_connections(1).connect(url).await?;
    for (i, name) in ["tx3", "tx4", "tx5"].iter().enumerate() {
        let mut tx = one.begin().await?;
        add(&mut *tx, name).await?;
        if i == 1 {
            out.got("a statement fails", add(&mut *tx, name).await);
        }
        drop(tx);
        out.got("dropped", count(&one, name).await);
        out.got("dropped, for others", count(db, name).await);
    }

    let mut tx = db.begin().await?;
    out.got("fails", add(&mut *tx, "tx1").await);
    out.got("after it", sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *tx).await);
    out.got("commit of a failed one", tx.commit().await);

    let mut tx = db.begin().await?;
    add(&mut *tx, "sp1").await?;
    let mut in1 = tx.begin().await?;
    add(&mut *in1, "sp2").await?;
    out.got("fails inside", add(&mut *in1, "sp1").await);
    in1.rollback().await?;
    let mut in2 = tx.begin().await?;
    add(&mut *in2, "sp3").await?;
    drop(in2);
    let mut in3 = tx.begin().await?;
    add(&mut *in3, "sp4").await?;
    let mut in4 = in3.begin().await?;
    add(&mut *in4, "sp5").await?;
    in4.commit().await?;
    in3.commit().await?;
    tx.commit().await?;
    for name in ["sp1", "sp2", "sp3", "sp4", "sp5"] {
        out.got(name, count(db, name).await);
    }

    let level = "SELECT current_setting('transaction_isolation') || ' ' || current_setting('transaction_read_only')";
    let mut tx = db.begin_with("BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY").await?;
    out.got("begin_with", sqlx::query_scalar::<_, String>(level).fetch_one(&mut *tx).await);
    out.got("writes", add(&mut *tx, "ro").await);
    tx.rollback().await?;
    out.got("begin_with something else", db.begin_with("SELECT 1").await.map(|_| ()));
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(&mut *tx).await?;
    out.got("set in it", sqlx::query_scalar::<_, String>(level).fetch_one(&mut *tx).await);
    tx.commit().await?;
    out.got("not after it", sqlx::query_scalar::<_, String>(level).fetch_one(db).await);

    // The constraint is checked at the end.
    let mut tx = db.begin().await?;
    sqlx::query("INSERT INTO later (author) VALUES (999999)").execute(&mut *tx).await?;
    out.got("commit fails", tx.commit().await);

    let mut c = one.acquire().await?;
    c.execute("BEGIN").await?;
    add(&mut *c, "by hand").await?;
    c.execute("INSERT INTO users (name, email) VALUES ('by hand 2', 'h2'); SAVEPOINT mine").await?;
    out.got("fails after a savepoint", add(&mut *c, "by hand").await);
    c.execute("ROLLBACK TO mine; COMMIT").await?;
    drop(c);
    out.got("by hand", (count(db, "by hand").await?, count(db, "by hand 2").await?).pipe(Ok));

    let r = db.acquire().await?.transaction(|tx| Box::pin(async move { add(&mut **tx, "closure").await?; Err::<(), _>(sqlx::Error::RowNotFound) })).await;
    out.got("a closure that fails", r);
    out.got("closure", count(db, "closure").await);
    one.close().await;
    Ok(())
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

pub async fn streams(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let small = "SELECT i FROM generate_series(1, 5) i";
    out.got("fetch", sqlx::query_scalar::<_, i32>(small).fetch(db).try_collect::<Vec<_>>().await);
    // 32 MB, on the pool, and in a transaction: twice over an answer's limit.
    let big = "SELECT i, repeat('x', 100000) FROM generate_series(1, $1) i";
    let sum = |(n, sum): (i64, i64), (i, x): (i32, String)| async move { Ok((n + i as i64, sum + x.len() as i64)) };
    for round in 0..2 {
        out.got(&format!("big {round}"), sqlx::query_as(big).bind(320).fetch(db).try_fold((0, 0), sum).await);
    }
    let mut tx = db.begin().await?;
    add(&mut *tx, "stream").await?;
    out.got("big in a transaction", sqlx::query_as(big).bind(320).fetch(&mut *tx).try_fold((0, 0), sum).await);
    out.got("the transaction goes on", sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users WHERE name = 'stream'").fetch_one(&mut *tx).await);
    tx.commit().await?;
    // The app takes longer over some rows than a statement may.
    let mut tx = db.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = 500").execute(&mut *tx).await?;
    let mut s = sqlx::query_as::<_, (i32, String)>(big).bind(320).fetch(&mut *tx);
    let mut n = 0;
    let end = loop {
        match s.try_next().await {
            Ok(Some(_)) => n += 1,
            end => break end.map(|_| n),
        }
        if [1, 100].contains(&n) {
            sqlx::__rt::sleep(Duration::from_millis(1000)).await;
        }
    };
    out.got("read slowly", end);
    drop(s);
    drop(tx);
    // An error after a few rows.
    let mut s = sqlx::query_scalar::<_, i32>("SELECT 10 / (4 - i) FROM generate_series(1, 9) i").fetch(db);
    while let Some(r) = s.next().await {
        let bad = r.is_err();
        out.got("then an error", r);
        if bad {
            break;
        }
    }
    drop(s);
    out.got("large, with an error late", sqlx::query_as("SELECT i / (300 - i), repeat('x', 100000) FROM generate_series(1, 300) i").fetch(db).try_fold((0, 0), sum).await);
    let mut tx = db.begin().await?;
    let (mut n, mut s) = (0, sqlx::query("SELECT i / (300 - i), repeat('x', 100000) FROM generate_series(1, 300) i").fetch(&mut *tx));
    while let Some(Ok(_)) = s.next().await {
        n += 1;
    }
    drop(s);
    // (A cell gets none of the page that the error is in, ten rows at most.
    // Where a page ends depends on which connection of the pool it's on.)
    out.say("rows before it, in a transaction", (n >= 290, n == 299));
    drop(tx);
    // Rows, and how many: one result for each statement of a script.
    let mut s = db.fetch_many("SELECT 1 AS a UNION SELECT 2; UPDATE users SET age = 1 WHERE name = 'stream'; SELECT 'x' AS b, NULL AS c");
    while let Some(r) = s.try_next().await? {
        out.say("fetch_many", r.map_either(|d| d.rows_affected(), |r| r.columns().iter().map(|c| c.name().to_string()).collect::<Vec<_>>()));
    }
    Ok(())
}

pub async fn dropped_part_way(_: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let one = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let mut s = sqlx::query_scalar::<_, i32>("SELECT i FROM generate_series(1, 100000) i").fetch(&one);
    out.got("first", s.next().await.unwrap());
    drop(s);
    out.got("next statement", sqlx::query_scalar::<_, i32>("SELECT 42").fetch_one(&one).await);
    let mut tx = one.begin().await?;
    let mut s = sqlx::query("SELECT i, repeat('x', 100000) FROM generate_series(1, 60) i").fetch(&mut *tx);
    out.got("first, in a transaction", s.next().await.unwrap().map(|r| r.get::<i32, _>(0)));
    drop(s);
    out.got("next in it", sqlx::query_scalar::<_, i32>("SELECT 43").fetch_one(&mut *tx).await);
    tx.commit().await?;
    // Given up on while the database works on it: it's still done.
    let name = "given up";
    let slow = sqlx::query("INSERT INTO users (name, email) SELECT $1, 'g@x' FROM pg_sleep(0.2)").bind(name).execute(&one);
    let mut slow = Box::pin(slow);
    out.say("not yet", futures_util::poll!(&mut slow).is_pending());
    drop(slow);
    let r = sqlx::__rt::timeout(Duration::from_millis(50), sqlx::query("SELECT pg_sleep(0.3)").execute(&one)).await;
    out.say("a time limit", r.is_err());
    out.got("the connection goes on", sqlx::query_scalar::<_, i32>("SELECT 44").fetch_one(&one).await);
    one.close().await;
    Ok(())
}

pub async fn scripts(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let r = db.execute("INSERT INTO users (name, email) VALUES ('s1', 's1'), ('s2', 's2'); UPDATE users SET age = 9 WHERE name = 's1'").await;
    out.got("changed", r.map(|r| r.rows_affected()));
    out.got("one fails, none is done", sqlx::raw_sql("INSERT INTO users (name, email) VALUES ('s3', 's3'); SELECT 1 / 0").execute(db).await.map(|_| ()));
    out.got("s3", count(db, "s3").await);
    let r = sqlx::raw_sql("SELECT 7::int8 AS a, 'x' AS b, 1.50::numeric AS c, true AS d, NULL::int4 AS e, 'sad'::mood AS f").fetch_one(db).await?;
    out.got("typed", r.try_get::<i64, _>("a").and_then(|a| Ok((a, r.try_get::<String, _>("b")?, r.try_get::<rust_decimal::Decimal, _>("c")?, r.try_get::<bool, _>("d")?, r.try_get::<Option<i32>, _>("e")?))));
    out.got("typed, of two", sqlx::raw_sql("SELECT 1; SELECT 2 AS a").fetch_all(db).await.and_then(|r| r[1].try_get::<i32, _>(0)));
    out.got("empty", sqlx::raw_sql("").execute(db).await.map(|r| r.rows_affected()));
    out.got("comment", sqlx::raw_sql("-- nothing").execute(db).await.map(|r| r.rows_affected()));
    out.got("show", sqlx::query_scalar::<_, String>("SHOW standard_conforming_strings").fetch_one(db).await);
    out.got("explain", sqlx::query_scalar::<_, String>("EXPLAIN (COSTS OFF) SELECT 1").fetch_all(db).await);
    out.got("a procedure that commits", sqlx::query("CALL commits()").execute(db).await.map(|r| r.rows_affected()));
    out.got("p1", count(db, "p1").await);
    Ok(())
}

pub async fn prepared(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    let st = c.prepare("SELECT $1::int4 + 1 AS n, $2 AS m").await?;
    out.say("parameters", format!("{:?}", st.parameters()));
    out.say("columns", st.columns().iter().map(|c| c.name()).collect::<Vec<_>>());
    out.got("run", st.query_as::<(i32, String)>().bind(1).bind("x").fetch_one(&mut *c).await);
    let st = Statement::to_owned(&st);
    drop(c);
    out.got("run elsewhere", st.query_as::<(i32, String)>().bind(2).bind("y").fetch_one(db).await);
    let mut c = db.acquire().await?;
    out.say("cached", c.cached_statements_size());
    c.clear_cached_statements().await?;
    out.say("cleared", c.cached_statements_size());
    out.got("not kept", sqlx::query_scalar::<_, i32>("SELECT 5").persistent(false).fetch_one(&mut *c).await);
    for i in 0..130 {
        sqlx::query(&format!("SELECT {i}")).execute(&mut *c).await?;
    }
    out.say("at most", c.cached_statements_size());
    out.say("version", c.server_version_num().map(|v| v / 10000));
    out.got("ping", c.ping().await);
    Ok(())
}

pub async fn described(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    let d = c.describe("SELECT id, name, age, 1 AS one FROM users WHERE id = $1").await?;
    out.say("described", (d.columns().iter().map(|c| c.name()).collect::<Vec<_>>(), (0..4).map(|i| d.nullable(i)).collect::<Vec<_>>()));
    Ok(())
}

const PATH: &str = "SELECT current_setting('search_path')";

pub async fn settings(db: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    c.execute("SET search_path = other").await?;
    out.got("set", sqlx::query_scalar::<_, String>(PATH).fetch_one(&mut *c).await);
    out.got("and used", sqlx::query_scalar::<_, String>("SELECT v FROM here").fetch_one(&mut *c).await);
    c.close().await?;
    // A pool whose connections are each set up first.
    let set = PgPoolOptions::new().max_connections(2).after_connect(|c, _| Box::pin(async move { c.execute("SET search_path = other; SET work_mem = '2MB'").await.map(|_| ()) })).connect(url).await?;
    for i in 0..3 {
        out.got(&format!("after_connect {i}"), sqlx::query_as::<_, (String, String)>("SELECT v, current_setting('work_mem') FROM here").fetch_one(&set).await);
    }
    let mut tx = set.begin().await?;
    out.got("in a transaction", sqlx::query_scalar::<_, String>("SELECT v FROM here").fetch_one(&mut *tx).await);
    sqlx::query("SET LOCAL search_path = public").execute(&mut *tx).await?;
    out.got("for the transaction", sqlx::query_scalar::<_, String>("SELECT v FROM here").fetch_one(&mut *tx).await);
    tx.commit().await?;
    out.got("after it", sqlx::query_scalar::<_, String>("SELECT v FROM here").fetch_one(&set).await);
    set.close().await;
    // One connection: a setting stays on it, unless it was rolled back.
    let one = PgPoolOptions::new().max_connections(1).connect_with(url.parse::<PgConnectOptions>()?.options([("search_path", "other"), ("work_mem", "3MB")])).await?;
    out.got("options", sqlx::query_as::<_, (String, String)>("SELECT v, current_setting('work_mem') FROM here").fetch_one(&one).await);
    let mut tx = one.begin().await?;
    sqlx::query("SET search_path = public").execute(&mut *tx).await?;
    drop(tx);
    out.got("rolled back", sqlx::query_scalar::<_, String>(PATH).fetch_one(&one).await);
    let mut tx = one.begin().await?;
    sqlx::query("SET search_path = public").execute(&mut *tx).await?;
    tx.commit().await?;
    out.got("committed", sqlx::query_scalar::<_, String>(PATH).fetch_one(&one).await);
    one.execute("RESET ALL").await?;
    out.got("reset", sqlx::query_scalar::<_, String>(PATH).persistent(false).fetch_one(&one).await);
    one.close().await;
    out.got("others", sqlx::query_scalar::<_, String>(PATH).fetch_one(db).await);
    Ok(())
}

/// A script does its work once, and what it set stays.
pub async fn settings_in_scripts(_: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let one = PgPoolOptions::new().max_connections(1).connect(url).await?;
    one.execute("SET search_path = other; SET lock_timeout = '3s';\n-- its work\nINSERT INTO public.users (name, email) VALUES ('once;', 'once'); CREATE TABLE public.once (id int)").await?;
    for i in 0..3 {
        out.got(&format!("later {i}"), sqlx::query_as::<_, (i64, String, String)>("SELECT (SELECT count(*) FROM public.users WHERE name = 'once;'), current_setting('search_path'), current_setting('lock_timeout')").fetch_one(&one).await);
    }
    out.got("undone, in a script", one.execute("BEGIN; SET search_path = public; ROLLBACK").await.map(|_| ()));
    out.got("and then", sqlx::query_scalar::<_, String>(PATH).fetch_one(&one).await);
    one.execute("DROP TABLE public.once; RESET ALL; SET work_mem = '2MB'").await?;
    out.got("reset, and one more", sqlx::query_as::<_, (String, String)>("SELECT current_setting('search_path'), current_setting('work_mem')").fetch_one(&one).await);
    // The same setting, again and again: the last is what counts.
    let big = "x".repeat(600_000);
    for i in 0..20 {
        one.execute(&format!("SET app.big = '{i} {big}'")[..]).await?;
    }
    one.execute("SET work_mem = '3MB'").await?;
    one.execute("SET SESSION TIME ZONE 'Asia/Tokyo'").await?;
    one.execute("SET timezone = 'Asia/Seoul'").await?;
    out.got("the last ones", sqlx::query_as::<_, (String, String, String)>("SELECT left(current_setting('app.big'), 4), current_setting('work_mem'), current_setting('TimeZone')").fetch_one(&one).await);
    // What `RESET ALL` leaves as it is.
    let mut c = one.acquire().await?;
    c.execute("SET ROLE pg_read_all_data").await?;
    c.execute("CREATE TEMP TABLE kept (id int)").await?;
    c.execute("RESET ALL").await?;
    out.got("a role and a temp table", sqlx::query_as::<_, (String, bool, String, String)>("SELECT current_user::text, to_regclass('kept') IS NOT NULL, current_setting('work_mem'), current_setting('TimeZone')").fetch_one(&mut *c).await);
    drop(c);
    let mut c = one.acquire().await?;
    out.got("the role, later", sqlx::query_scalar::<_, String>("SELECT current_user::text").fetch_one(&mut *c).await);
    c.execute("DISCARD ALL").await?;
    out.got("and all gone", sqlx::query_scalar::<_, bool>("SELECT current_user = session_user AND to_regclass('kept') IS NULL").fetch_one(&mut *c).await);
    drop(c);
    one.close().await;
    // One whose settings can't be told from its words.
    let mut c = PgConnection::connect(url).await?;
    c.execute("BEGIN; SET work_mem = '5MB'; SAVEPOINT a; SET work_mem = '6MB'; ROLLBACK TO a; COMMIT").await?;
    out.got("with a savepoint", sqlx::query_scalar::<_, String>("SELECT current_setting('work_mem')").fetch_one(&mut c).await);
    c.close().await?;
    Ok(())
}

/// The id a connection made last is never another's.
pub async fn last_ids(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let add = "INSERT INTO users (name) VALUES ('last') RETURNING id";
    let last = "SELECT lastval()";
    // (Each of the database's connections has made one.)
    futures_util::future::join_all((0..5).map(|_| sqlx::query("INSERT INTO users (name) SELECT 'last' FROM pg_sleep(0.1)").execute(db))).await;
    let (mut a, mut b) = (db.acquire().await?, db.acquire().await?);
    let mine = sqlx::query_scalar::<_, i64>(add).fetch_one(&mut *a).await?;
    let theirs = sqlx::query_scalar::<_, i64>(add).fetch_one(&mut *b).await?;
    let whose = |id: i64| if id == mine { "mine" } else if id == theirs { "another's" } else { "nobody's" };
    out.got("on a connection", sqlx::query_scalar::<_, i64>(last).fetch_one(&mut *a).await.map(whose));
    out.got("in a script", sqlx::raw_sql(last).fetch_one(&mut *a).await.and_then(|r| r.try_get(0)).map(whose));
    let mut tx = a.begin().await?;
    out.got("made before the transaction", sqlx::query_scalar::<_, i64>("SELECT currval('users_id_seq')").fetch_one(&mut *tx).await.map(whose));
    tx.rollback().await?;
    let mut tx = a.begin().await?;
    let id = sqlx::query_scalar::<_, i64>(add).fetch_one(&mut *tx).await?;
    out.got("in a transaction", sqlx::query_scalar::<_, i64>(last).fetch_one(&mut *tx).await.map(|last| last == id));
    tx.commit().await?;
    out.got("made in the same script", sqlx::raw_sql("INSERT INTO users (name) VALUES ('last'); SELECT lastval() = max(id) FROM users").fetch_all(&mut *a).await.map(|r| r.len()));
    out.got("only its name", sqlx::query_scalar::<_, String>("SELECT 'lastval()'").fetch_one(&mut *a).await);
    Ok(())
}

/// A ping is all a pool does before it gives a connection to the next.
pub async fn pinged(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    c.execute("CREATE TEMP TABLE pinged (id int)").await?;
    c.ping().await?;
    out.got("a temp table, after a ping", sqlx::query_scalar::<_, bool>("SELECT to_regclass('pinged') IS NOT NULL").fetch_one(&mut *c).await);
    c.close().await?;
    Ok(())
}

pub async fn time_zone(_: &PgPool, out: &mut Out, [_, far]: [&str; 2]) -> Done {
    let far = PgPoolOptions::new().max_connections(2).connect(far).await?;
    let q = "SELECT current_setting('TimeZone'), '2026-12-25 23:30:00+00'::timestamptz::text, ('2026-12-25 23:30:00-05'::timestamptz)::date::text, '1.5 days'::interval::text, 0.1::float8::text";
    out.got("text", sqlx::query_as::<_, (String, String, String, String, String)>(q).fetch_one(&far).await);
    let mut tx = far.begin().await?;
    out.got("in a transaction", sqlx::query_as::<_, (String, String, String, String, String)>(q).fetch_one(&mut *tx).await);
    drop(tx);
    let mut c = far.acquire().await?;
    c.execute("CREATE TEMP TABLE kept (id int)").await?;
    c.execute("RESET ALL").await?;
    out.got("after RESET ALL", sqlx::query_as::<_, (String, bool)>("SELECT current_setting('TimeZone'), to_regclass('kept') IS NOT NULL").fetch_one(&mut *c).await);
    c.close().await?;
    far.close().await;
    Ok(())
}

pub async fn locks_and_temp_tables(db: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    c.execute("CREATE TEMP TABLE mine (id int)").await?;
    sqlx::query("INSERT INTO mine VALUES (1), (2)").execute(&mut *c).await?;
    out.got("temp table", sqlx::query_scalar::<_, i64>("SELECT count(*) FROM mine").fetch_one(&mut *c).await);
    let lock = "SELECT pg_try_advisory_lock(77)";
    out.got("lock", sqlx::query_scalar::<_, bool>(lock).fetch_one(&mut *c).await);
    let mut other = db.acquire().await?;
    out.got("another's", sqlx::query_scalar::<_, bool>(lock).fetch_one(&mut *other).await);
    out.got("unlock", sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(77)").fetch_one(&mut *c).await);
    out.got("another's now", sqlx::query_scalar::<_, bool>(lock).fetch_one(&mut *other).await);
    out.got("unlock", sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(77)").fetch_one(&mut *other).await);
    let guard = sqlx::postgres::PgAdvisoryLock::new("a name");
    let held = guard.acquire(other).await?;
    out.say("a guard", held.release_now().await.is_ok());
    sqlx::query("INSERT INTO users (name, email) VALUES ('seq', 'seq')").execute(&mut *c).await?;
    out.got("currval", sqlx::query_scalar::<_, bool>("SELECT nextval('users_id_seq') = currval('users_id_seq')").fetch_one(&mut *c).await);
    let one = PgPoolOptions::new().max_connections(1).connect(url).await?;
    sqlx::query("SELECT pg_advisory_lock(78)").execute(&one).await?;
    // (A pool's connection is cleared soon after its statement, not before
    // the answer: this waits for that.)
    c.execute("SET lock_timeout = 3000").await?;
    out.got("one left on a pool's connection is free", sqlx::query("SELECT pg_advisory_lock(78)").execute(&mut *c).await.map(|_| ()));
    one.close().await;
    Ok(())
}

pub async fn many_at_once(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let all = (0..40).map(|i| async move { sqlx::query_scalar::<_, i32>("SELECT $1 FROM pg_sleep(0.01)").bind(i).fetch_one(db).await });
    let all: Result<Vec<i32>, _> = futures_util::future::join_all(all).await.into_iter().collect();
    out.got("each its own", all);
    out.say("connections", db.size() <= 5);
    Ok(())
}

pub async fn pool_options(_: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let db = PgPoolOptions::new().min_connections(2).max_connections(2).acquire_timeout(Duration::from_millis(500)).idle_timeout(Duration::from_secs(90)).connect(url).await?;
    let (a, b) = (db.acquire().await?, db.acquire().await?);
    out.got("a third", db.acquire().await.map(|_| ()));
    out.say("try", db.try_acquire().is_none());
    drop((a, b));
    out.got("free again", db.acquire().await.map(|_| ()));
    out.say("size", (db.size(), db.is_closed()));
    db.close().await;
    out.got("closed", sqlx::query("SELECT 1").execute(&db).await.map(|_| ()));
    let db = PgPoolOptions::new().max_connections(1).before_acquire(|c, _| Box::pin(async move { sqlx::query_scalar("SELECT current_setting('work_mem') <> '5MB'").fetch_one(c).await })).after_release(|c, _| Box::pin(async move { c.execute("SET work_mem = '5MB'").await.map(|_| true) })).connect_lazy(url)?;
    for i in 0..2 {
        out.got(&format!("hooks {i}"), sqlx::query_scalar::<_, String>("SELECT current_setting('work_mem')").fetch_one(&db).await);
    }
    db.close().await;
    Ok(())
}

pub async fn builders(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut q = QueryBuilder::new("INSERT INTO users (name, email, mood) ");
    q.push_values(0..3, |mut b, i| {
        b.push_bind(format!("b{i}")).push_bind(format!("b{i}@x")).push_bind(Mood::SoSo);
    });
    q.push(" RETURNING mood");
    out.got("push_values", q.build_query_scalar::<Mood>().fetch_all(db).await);
    let (names, ages): (Vec<String>, Vec<i32>) = (0..2000).map(|i| (format!("u{i}"), i)).unzip();
    out.got("unnest", sqlx::query("INSERT INTO users (name, email, age) SELECT n, n || '@u', a FROM UNNEST($1::text[], $2::int4[]) AS t (n, a)").bind(&names).bind(&ages).execute(db).await.map(|r| r.rows_affected()));
    let mut q = QueryBuilder::new("SELECT name FROM users WHERE age < ");
    q.push_bind(2).push(" AND email LIKE ").push_bind("%@u").push(" ORDER BY name");
    out.got("query", q.build_query_as::<(String,)>().fetch_all(db).await);
    Ok(())
}

pub async fn macros(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let r = sqlx::query!("SELECT oid::int8 AS id, typname::text AS name FROM pg_type WHERE typname = $1", "int4").fetch_one(db).await?;
    out.say("query!", (r.id, r.name));
    #[derive(Debug)]
    #[allow(dead_code)]
    struct Kind {
        id: i64,
        name: Option<String>,
    }
    out.got("query_as!", sqlx::query_as!(Kind, r#"SELECT oid::int8 AS "id!", typname::text AS name FROM pg_type WHERE oid::int8 = ANY($1) ORDER BY 1"#, &[20i64, 25][..]).fetch_all(db).await);
    let mut tx = db.begin().await?;
    out.got("query_scalar!", sqlx::query_scalar!("SELECT count(*) FROM pg_type WHERE typname = 'int8'").fetch_one(&mut *tx).await);
    out.got("query_file!", sqlx::query_file!("src/types.sql", 23i64).fetch_one(db).await.map(|r| r.name));
    Ok(())
}

pub async fn migrations(db: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    db.execute("DROP TABLE IF EXISTS _sqlx_migrations, books CASCADE; DROP FUNCTION IF EXISTS book_count(); DROP FUNCTION IF EXISTS twice(int)").await?;
    let m = sqlx::migrate!("./migrations");
    let first = sqlx::migrate::Migrator { migrations: m.migrations[..1].to_vec().into(), ..sqlx::migrate::Migrator::DEFAULT };
    let two = futures_util::join!(first.run(db), first.run(db));
    out.say("two at once", (two.0.is_ok(), two.1.is_ok()));
    out.say("the rest", m.run(db).await.map_err(|e| e.to_string()));
    out.say("again", m.run(db).await.map_err(|e| e.to_string()));
    out.got("made", sqlx::query_as::<_, (i64, i32, String)>("SELECT book_count(), twice(4), (SELECT string_agg(indexname, ' ' ORDER BY indexname) FROM pg_indexes WHERE tablename = 'books')").fetch_one(db).await);
    out.got("noted", sqlx::query_as::<_, (i64, String, bool)>("SELECT version, description, success FROM _sqlx_migrations ORDER BY 1").fetch_all(db).await);
    db.execute("UPDATE _sqlx_migrations SET checksum = '\\x00' WHERE version = 1").await?;
    // (One that fails leaves sqlx's lock on its connection: each has its own.)
    let one = || PgPoolOptions::new().max_connections(1).connect(url);
    let mine = one().await?;
    out.say("changed since", m.run(&mine).await.map_err(|e| e.to_string()));
    mine.close().await;
    // One that fails is undone.
    let bad = sqlx::migrate::Migration::new(3, "bad".into(), sqlx::migrate::MigrationType::Simple, "CREATE TABLE half (id int); SELECT 1 / 0; CREATE TABLE more (id int)".into(), false);
    let bad = sqlx::migrate::Migrator { migrations: vec![bad].into(), ignore_missing: true, ..sqlx::migrate::Migrator::DEFAULT };
    let mine = one().await?;
    out.say("a bad one", bad.run(&mine).await.map_err(|e| e.to_string()));
    mine.close().await;
    out.got("half", sqlx::query_scalar::<_, bool>("SELECT to_regclass('half') IS NULL").fetch_one(db).await);
    Ok(())
}

pub async fn changed_table(db: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let one = PgPoolOptions::new().max_connections(1).connect(url).await?;
    db.execute("DROP TABLE IF EXISTS changes; CREATE TABLE changes (v int4); INSERT INTO changes VALUES (1)").await?;
    let all = |db: PgPool| async move { sqlx::query("SELECT * FROM changes").fetch_one(&db).await.map(|r| (r.len(), r.try_get::<i64, _>(0).map_err(|e| e.to_string()), r.try_get::<i32, _>(0).map_err(|e| e.to_string()))) };
    out.got("before", all(one.clone()).await);
    db.execute("ALTER TABLE changes ALTER v TYPE int8, ADD w text").await?;
    out.got("after", all(one.clone()).await);
    out.got("after, elsewhere", all(db.clone()).await);
    one.close().await;
    Ok(())
}

pub async fn listen(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut l = PgListener::connect_with(db).await?;
    l.listen("news").await?;
    sqlx::query("SELECT pg_notify('news', 'hello')").execute(db).await?;
    out.got("heard", l.recv().await.map(|n| n.payload().to_string()));
    Ok(())
}

pub async fn copy(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let mut c = db.acquire().await?;
    let mut w = c.copy_in_raw("COPY posts (body) FROM STDIN").await?;
    w.send(&b"a\nb\n"[..]).await?;
    out.got("in", w.finish().await);
    Ok(())
}

/// The parts of an error, and of a column, that apps seldom look at.
pub async fn said_of_errors_and_columns(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let e = sqlx::query("SELECT nope FROM users").execute(db).await.unwrap_err();
    let e = e.as_database_error().unwrap().downcast_ref::<sqlx::postgres::PgDatabaseError>().clone_parts();
    out.say("position, routine", e);
    let e = sqlx::query("INSERT INTO users (email) VALUES ('q')").execute(db).await.unwrap_err();
    out.say("schema", e.as_database_error().unwrap().downcast_ref::<sqlx::postgres::PgDatabaseError>().schema());
    let r = sqlx::query("SELECT name FROM users LIMIT 1").fetch_one(db).await?;
    out.say("a column's table", r.columns()[0].relation_id().is_some());
    // The rows of a script's first statements, before the one that fails.
    let mut s = db.fetch_many("SELECT 1; SELECT 1 / 0");
    let mut n = 0;
    while let Some(Ok(_)) = s.next().await {
        n += 1;
    }
    out.say("results before a script's error", n);
    Ok(())
}

trait Parts {
    fn clone_parts(&self) -> (String, Option<String>);
}
impl Parts for sqlx::postgres::PgDatabaseError {
    fn clone_parts(&self) -> (String, Option<String>) {
        (format!("{:?}", self.position()), self.routine().map(String::from))
    }
}

pub async fn large_parameter(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    out.got("900 KB", sqlx::query_scalar::<_, i32>("SELECT length($1)").bind("x".repeat(900 << 10)).fetch_one(db).await);
    out.got("2 MB", sqlx::query_scalar::<_, i32>("SELECT length($1)").bind("x".repeat(2 << 20)).fetch_one(db).await);
    let bytes = vec![7u8; 10 << 20];
    out.got("10 MB", sqlx::query_scalar::<_, i32>("SELECT length($1)").bind(&bytes).fetch_one(db).await);
    let mut tx = db.begin().await?;
    out.got("in a transaction", sqlx::query_scalar::<_, i32>("SELECT length($1)").bind(&bytes).fetch_one(&mut *tx).await);
    drop(tx);
    let many: Vec<String> = (0..50_000).map(|i| format!("{i:0100}")).collect();
    out.got("UNNEST", sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT v) FROM unnest($1::text[]) v").bind(many).fetch_one(db).await);
    out.got("11 MB", sqlx::query_scalar::<_, i32>("SELECT length($1)").bind(vec![7u8; 11 << 20]).fetch_one(db).await);
    out.got("the pool goes on", sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(db).await);
    Ok(())
}

pub async fn one_large_value(db: &PgPool, out: &mut Out, _: [&str; 2]) -> Done {
    let q = "SELECT repeat('x', $1)";
    out.got("10 MB", sqlx::query_scalar::<_, String>(q).bind(10 << 20).fetch_one(db).await.map(|s| s.len()));
    out.got("20 MB", sqlx::query_scalar::<_, String>(q).bind(20 << 20).fetch_one(db).await.map(|s| s.len()));
    // It has written: it isn't run again.
    let q = "INSERT INTO posts (body) SELECT 'big' FROM generate_series(1, 200) RETURNING repeat('x', 100000)";
    out.got("rows from a write", sqlx::query_scalar::<_, String>(q).fetch_all(db).await.map(|r| r.len()));
    out.got("written once", sqlx::query_scalar::<_, i64>("SELECT count(*) FROM posts WHERE body = 'big'").fetch_one(db).await);
    let mut tx = db.begin().await?;
    out.got("in a transaction", sqlx::query_scalar::<_, String>(q).fetch_all(&mut *tx).await.map(|r| r.len()));
    Ok(())
}

pub async fn urls(_: &PgPool, out: &mut Out, [url, _]: [&str; 2]) -> Done {
    let to = url.parse::<PgConnectOptions>()?;
    let go = |to: PgConnectOptions| async move { sqlx::PgConnection::connect_with(&to).await.map(|_| ()) };
    out.got("another database", go(to.clone().database("nowhere")).await);
    out.got("its own", go(to.clone().database("postgres")).await);
    out.got("a setting that isn't one", go(to.clone().options([("no_such", "1")])).await);
    let mut c = sqlx::PgConnection::connect_with(&to).await?;
    out.got("a connection alone", sqlx::query_scalar::<_, i32>("SELECT 6").fetch_one(&mut c).await);
    let mut tx = Connection::begin(&mut c).await?;
    out.got("its transaction", sqlx::query_scalar::<_, i32>("SELECT 7").fetch_one(&mut *tx).await);
    tx.commit().await?;
    c.close().await
}
