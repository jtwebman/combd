//! `POST /GAME/PLAYER/SCORE` keeps a player's best, and says where that puts
//! them. `GET /GAME`: the ten best. The code is redis's own, as it would be
//! anywhere.

use combd_sdk::{cell_async, json, Request, Response};
use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, Client, RedisResult, Script};
use tokio::sync::OnceCell;

/// One for the whole instance: every request takes a clone.
async fn db() -> RedisResult<MultiplexedConnection> {
    static DB: OnceCell<MultiplexedConnection> = OnceCell::const_new();
    DB.get_or_try_init(|| async { Client::open("redis://cache")?.get_multiplexed_async_connection().await }).await.cloned()
}

/// At most 5 in 10 seconds.
async fn slow_down(db: &mut MultiplexedConnection, who: &str) -> RedisResult<bool> {
    let count = Script::new("local n = redis.call('INCR', KEYS[1]) if n == 1 then redis.call('EXPIRE', KEYS[1], 10) end return n");
    Ok(count.key(format!("scores:rate:{who}")).invoke_async::<i64>(db).await? > 5)
}

async fn answer(method: &str, path: &str) -> RedisResult<Response> {
    let mut db = db().await?;
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    Ok(match (method, &parts[..]) {
        ("GET", [game]) if !game.is_empty() => {
            let best: Vec<(String, f64)> = db.zrevrange_withscores(format!("scores:{game}"), 0, 9).await?;
            Response::json(200, &json!(best))
        }
        ("POST", [game, who, score]) => {
            let Some(score) = score.parse::<f64>().ok().filter(|s| s.is_finite()) else { return Ok(Response::text(400, "a score is a number\n")) };
            if slow_down(&mut db, who).await? {
                return Ok(Response::text(429, "too many at once\n"));
            }
            // All three as one: nobody's score comes in between.
            let key = format!("scores:{game}");
            let (rank, best): (i64, f64) =
                redis::pipe().atomic().cmd("ZADD").arg(&key).arg("GT").arg(score).arg(who).ignore().zrevrank(&key, who).zscore(&key, who).query_async(&mut db).await?;
            Response::json(200, &json!({ "place": rank + 1, "best": best }))
        }
        _ => Response::text(404, "GET /game, or POST /game/player/score\n"),
    })
}

async fn handle(req: Request<'_>) -> Response {
    answer(req.method, req.path).await.unwrap_or_else(|e| {
        eprintln!("redis: {e}");
        Response::text(if e.is_timeout() { 504 } else { 502 }, "the scores aren't there right now\n")
    })
}

cell_async!(handle);
