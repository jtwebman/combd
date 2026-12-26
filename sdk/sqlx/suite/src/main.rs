//! On real sqlx and a real connection: each case's result, or the cases named.
//! `--names` says what they're called, `--setup` makes what they work on, and
//! `--open` counts the transactions someone left open.
#[cfg(not(target_family = "wasm"))]
fn main() {
    use sqlx::{Connection, Executor, PgConnection};
    let only: Vec<String> = std::env::args().skip(1).collect();
    if only == ["--names"] {
        return sqlx_suite::names().iter().for_each(|n| println!("{n}"));
    }
    let url = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let urls = [url("COMBD_PG_TEST"), url("COMBD_PG_FAR")];
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let one = |sql: &'static str| rt.block_on(async { PgConnection::connect(&urls[0]).await?.execute(sql).await });
    if only == ["--setup"] {
        // (It's there from the last run.)
        let _ = one("CREATE DATABASE sqlx_far");
        one("ALTER DATABASE sqlx_far SET timezone = 'America/New_York'").unwrap();
        one(include_str!("../setup.sql")).unwrap();
        return;
    }
    if only == ["--open"] {
        let q = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND state LIKE 'idle in%' AND (query LIKE '%shared%' OR query LIKE '%pg_sleep(3)%')";
        let n: i64 = rt.block_on(async { sqlx::query_scalar(q).fetch_one(&mut PgConnection::connect(&urls[0]).await.unwrap()).await }).unwrap();
        return println!("{n}");
    }
    for name in sqlx_suite::names().into_iter().filter(|n| only.is_empty() || only.iter().any(|o| o == n)) {
        print!("{}", rt.block_on(sqlx_suite::run(name, &urls[0], &urls[1])));
    }
}

#[cfg(target_family = "wasm")]
fn main() {}
