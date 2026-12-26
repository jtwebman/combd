//! What an app does with sqlx, case by case, and what came of it, in words.
//! `main.rs` runs it natively, on sqlx's own connections. `cell` runs it in
//! combd, on a pool. check.sh compares the two.

mod cases;
mod types;

use sqlx::postgres::PgPoolOptions;

use std::fmt::Debug;

/// A case's lines.
#[derive(Default)]
pub struct Out(String, &'static str);

impl Out {
    pub fn say(&mut self, what: &str, v: impl Debug) {
        // (An address, or a time, would differ from run to run.)
        self.0 += &format!("{} {what}: {v:?}\n", self.1);
    }
    /// A result: a value, or what kind of error, and all it says.
    pub fn got<T: Debug>(&mut self, what: &str, r: Result<T, sqlx::Error>) {
        match r {
            Ok(v) => self.say(what, v),
            Err(sqlx::Error::Database(e)) => {
                let pg = e.downcast_ref::<sqlx::postgres::PgDatabaseError>();
                self.say(what, format!("{:?} {:?} {:?} table {:?} column {:?} constraint {:?} detail {:?} hint {:?}: {}", e.kind(), e.code(), pg.severity(), e.table(), pg.column(), e.constraint(), pg.detail(), pg.hint(), unnumbered(e.message())));
            }
            Err(e) => self.say(what, format!("{e}")),
        }
    }
}

/// Without the number of a prepared statement, which depends on which of a
/// pool's connections it's on.
fn unnumbered(message: &str) -> String {
    match message.split_once("sqlx_s_") {
        Some((a, b)) => format!("{a}sqlx_s_N{}", b.trim_start_matches(|c: char| c.is_ascii_digit())),
        None => message.into(),
    }
}

pub type Done = Result<(), sqlx::Error>;

macro_rules! cases {
    ($($m:ident :: $f:ident)*) => {
        pub fn names() -> Vec<&'static str> {
            vec![$(stringify!($f)),*]
        }
        pub async fn run(name: &str, url: &str, far: &str) -> String {
            let mut out = Out::default();
            let done = async {
                let db = PgPoolOptions::new().max_connections(5).connect(url).await?;
                match name {
                    $(stringify!($f) => { out.1 = stringify!($f); $m::$f(&db, &mut out, [url, far]).await?; })*
                    _ => out.say(name, "no such case"),
                }
                db.close().await;
                Done::Ok(())
            }.await;
            if let Err(e) = done {
                out.got("failed", Err::<(), _>(e));
            }
            out.0
        }
    };
}
cases! {
    types::scalars types::nulls types::arrays types::own types::rows types::wrong_types
    cases::errors cases::transactions cases::streams cases::dropped_part_way cases::scripts cases::prepared
    cases::settings cases::settings_in_scripts cases::last_ids cases::pinged cases::time_zone cases::locks_and_temp_tables cases::many_at_once cases::pool_options
    cases::builders cases::macros cases::migrations cases::changed_table cases::described cases::listen cases::copy
    cases::said_of_errors_and_columns cases::large_parameter cases::one_large_value cases::urls
}


#[cfg(target_family = "wasm")]
mod cell {
    use combd_sdk::{Request, Response};
    use sqlx::{postgres::PgPoolOptions, PgPool};
    use std::sync::OnceLock;

    async fn handle(req: Request<'_>) -> Response {
        let name = req.path.trim_start_matches('/').to_string();
        let answer = match name.strip_prefix("shared/") {
            Some(what) => shared(what).await.unwrap_or_else(|e| format!("{e}\n")),
            None => super::run(&name, "postgres://main", "postgres://far").await,
        };
        Response::text(200, &answer)
    }

    /// One pool for every request on the instance, as an app has.
    async fn shared(what: &str) -> Result<String, sqlx::Error> {
        static DB: OnceLock<PgPool> = OnceLock::new();
        let db = DB.get_or_init(|| PgPoolOptions::new().max_connections(3).connect_lazy("postgres://main").unwrap());
        if what == "count" {
            return Ok(format!("{}\n", sqlx::query_scalar::<_, i64>("SELECT count(*) FROM users WHERE name = 'shared'").fetch_one(db).await?));
        }
        let mut tx = db.begin().await?;
        sqlx::query("INSERT INTO users (name) SELECT 'shared' FROM pg_sleep(0.02)").execute(&mut *tx).await?;
        match what {
            "add" => tx.commit().await?,
            "crash" => panic!("in a transaction"),
            // Its client hangs up first (check.sh).
            "slow" => drop(sqlx::query("SELECT pg_sleep(3)").execute(&mut *tx).await?),
            // Dropped, when the answer's on its way.
            _ => {}
        }
        Ok("ok\n".into())
    }

    combd_sdk::cell_async!(handle);
}
