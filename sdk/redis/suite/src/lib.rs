//! What an app does with redis, case by case, and what came of it, in words.
//! `main.rs` runs it natively, on the real one's own connections. `cell` runs
//! it in combd, on a pool. check.sh compares the two.

mod cases;

use redis::{RedisError, RedisResult};
use std::fmt::Debug;

/// Every key it uses begins with this, and is gone when it's done.
pub const KEYS: &str = "combd-suite:";

pub fn k(name: &str) -> String {
    format!("{KEYS}{name}")
}

/// A case's lines.
#[derive(Default)]
pub struct Out(String, &'static str);

impl Out {
    pub fn say(&mut self, what: &str, v: impl Debug) {
        self.0 += &format!("{} {what}: {v:?}\n", self.1);
    }

    /// A result: a value, or what kind of error, and all it says. (An I/O
    /// error's words are the system's, or combd's.)
    pub fn got<T: Debug>(&mut self, what: &str, r: RedisResult<T>) {
        match r {
            Ok(v) => self.say(what, v),
            Err(e) => {
                let words = if e.is_io_error() { String::new() } else { e.to_string() };
                self.say(what, format!("{:?} {:?} timeout {} dropped {} refused {}: {words}", e.kind(), e.code(), e.is_timeout(), e.is_connection_dropped(), e.is_connection_refusal()));
            }
        }
    }
}

pub type Done = Result<(), RedisError>;

macro_rules! cases {
    ($($f:ident)*) => {
        pub fn names() -> Vec<&'static str> {
            vec![$(stringify!($f)),*]
        }
        pub async fn run(name: &str, url: &str) -> String {
            let mut out = Out::default();
            let done = async {
                let client = redis::Client::open(url)?;
                // (A busy machine is no difference. The times have a case of their own.)
                let long = Some(std::time::Duration::from_secs(20));
                let patient = redis::AsyncConnectionConfig::new().set_connection_timeout(long).set_response_timeout(long);
                let mut con = client.get_multiplexed_async_connection_with_config(&patient).await?;
                cases::clean(&mut con).await?;
                match name {
                    $(stringify!($f) => { out.1 = stringify!($f); cases::$f(&client, con.clone(), &mut out).await?; })*
                    _ => out.say(name, "no such case"),
                }
                cases::clean(&mut con).await
            }.await;
            if let Err(e) = done {
                out.got("failed", Err::<(), _>(e));
            }
            out.0
        }
    };
}
cases! {
    strings values numbers lists_and_sets hashes sorted streams scans keys_and_time commands
    errors pipelines pipeline_errors transactions transaction_errors watched watched_by_hand multi_by_hand
    scripts json_values blocking timeouts managers at_once spawned dropped large no_answer
    other_databases subscribing urls configs
}

#[cfg(target_family = "wasm")]
mod cell {
    use super::k;
    use combd_sdk::{Request, Response};
    use redis::aio::MultiplexedConnection;
    use redis::{AsyncCommands, RedisResult};
    use tokio::sync::OnceCell;

    async fn handle(req: Request<'_>) -> Response {
        let name = req.path.trim_start_matches('/').to_string();
        let answer = match name.strip_prefix("shared/") {
            Some(what) => shared(what).await.unwrap_or_else(|e| format!("{e}\n")),
            None => super::run(&name, "redis://cache").await,
        };
        Response::text(200, &answer)
    }

    /// One connection for every request on the instance, as an app has.
    async fn shared(what: &str) -> RedisResult<String> {
        static DB: OnceCell<MultiplexedConnection> = OnceCell::const_new();
        let mut db = DB.get_or_try_init(|| async { redis::Client::open("redis://cache")?.get_multiplexed_async_connection().await }).await?.clone();
        db.set_response_timeout(std::time::Duration::from_secs(10));
        let (n, m) = (k("shared"), k("shared-incr"));
        Ok(match what {
            "clean" => db.del::<_, i64>(&[n, m]).await?,
            "count" => db.get::<_, i64>(n).await?,
            "incr" => db.incr::<_, _, i64>(m, 1).await.map(|_| 0)?,
            "count-incr" => db.get::<_, i64>(m).await?,
            // Read, wait, and write: right only if nobody else did meanwhile.
            "add" => {
                redis::aio::transaction_async(db, &[&n], |mut db, mut pipe| {
                    let n = n.clone();
                    async move {
                        let v: Option<i64> = db.get(&n).await?;
                        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
                        pipe.set(&n, v.unwrap_or(0) + 1).ignore().query_async::<Option<()>>(&mut db).await
                    }
                })
                .await?;
                0
            }
            // Watching, and gone.
            "leave" => {
                redis::cmd("WATCH").arg(&n).exec_async(&mut db).await?;
                0
            }
            // How many it holds: its own, and none of a request that's over.
            "leases" => {
                redis::cmd("WATCH").arg(&n).exec_async(&mut db).await?;
                format!("{db:?}").split("leases: ").nth(1).and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(-1)
            }
            // The watching connection is lost. A second try has another.
            "lost" => {
                let mut db = redis::Client::open("redis://short")?.get_multiplexed_async_connection().await?;
                db.set_response_timeout(std::time::Duration::from_secs(10));
                redis::cmd("WATCH").arg(&n).exec_async(&mut db).await?;
                let lost = db.blpop::<_, redis::Value>(k("none"), 2.0).await.is_err();
                let gone = redis::cmd("WATCH").arg(&n).exec_async(&mut db).await.is_err();
                redis::cmd("WATCH").arg(&n).exec_async(&mut db).await?;
                let done: Option<(i64,)> = redis::pipe().atomic().exists(&n).query_async(&mut db).await?;
                (lost && gone && done.is_some()) as i64
            }
            "crash" => {
                redis::cmd("WATCH").arg(&n).exec_async(&mut db).await?;
                panic!("while watching");
            }
            _ => -1,
        }
        .to_string()
            + "\n")
    }

    async fn object(_: Request<'_>) -> Response {
        Response::text(200, &super::run("transactions", "redis://cache").await)
    }

    combd_sdk::cell_async!(handle, async object);
}
