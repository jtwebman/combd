use crate::{k, Done, Out, KEYS};
use futures_util::{future::join_all, StreamExt};
use redis::aio::{ConnectionManager, ConnectionManagerConfig, MultiplexedConnection as Con};
use redis::streams::{StreamId, StreamRangeReply, StreamReadOptions, StreamReadReply};
use redis::{cmd, pipe, AsyncCommands, AsyncConnectionConfig, AsyncTypedCommands, Client, FromRedisValue, JsonAsyncCommands, RedisResult, Script, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

pub async fn clean(con: &mut Con) -> Done {
    let all: Vec<String> = cmd("KEYS").arg(format!("{KEYS}*")).query_async(con).await?;
    if !all.is_empty() {
        cmd("DEL").arg(all).exec_async(con).await?;
    }
    Ok(())
}

/// The raw answer, for what the types would hide.
async fn raw(con: &mut Con, words: &[&str]) -> RedisResult<Value> {
    let mut c = cmd(words[0]);
    for w in &words[1..] {
        c.arg(*w);
    }
    c.query_async(con).await
}

fn send<T: Send>(t: T) -> T {
    t
}

pub async fn strings(_: &Client, mut con: Con, out: &mut Out) -> Done {
    out.got("set", AsyncCommands::set::<_, _, String>(&mut con, k("a"), "hé").await);
    out.got("get", send(AsyncCommands::get::<_, String>(&mut con, k("a"))).await);
    out.got("get bytes", AsyncCommands::get::<_, Vec<u8>>(&mut con, k("a")).await);
    out.got("none", AsyncCommands::get::<_, Option<String>>(&mut con, k("no")).await);
    out.got("none, as a string", AsyncCommands::get::<_, String>(&mut con, k("no")).await);
    out.got("set ()", AsyncCommands::set::<_, _, ()>(&mut con, k("a"), "x").await);
    out.got("set bool", AsyncCommands::set::<_, _, bool>(&mut con, k("a"), "x").await);
    out.got("typed set", AsyncTypedCommands::set(&mut con, k("a"), "y").await);
    out.got("typed get", AsyncTypedCommands::get(&mut con, k("a")).await);
    let bytes: Vec<u8> = (0..=255).collect();
    out.got("bytes", AsyncCommands::set::<_, _, ()>(&mut con, k("b"), &bytes).await);
    out.got("bytes back", AsyncCommands::get::<_, Vec<u8>>(&mut con, k("b")).await.map(|b| b == bytes));
    out.got("not text", AsyncCommands::get::<_, String>(&mut con, k("b")).await);
    out.got("append", AsyncCommands::append::<_, _, i64>(&mut con, k("a"), "\r\n$3").await);
    out.got("get", AsyncCommands::get::<_, String>(&mut con, k("a")).await);
    out.got("empty", AsyncCommands::set::<_, _, ()>(&mut con, k("e"), "").await);
    out.got("empty back", AsyncCommands::get::<_, Option<String>>(&mut con, k("e")).await);
    out.got("mget", AsyncCommands::mget::<_, Vec<Option<String>>>(&mut con, &[k("a"), k("no"), k("e")]).await);
    Ok(())
}

pub async fn values(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let (a, l) = (k("a"), k("l"));
    for words in [&["SET", &a, "OK"][..], &["GET", &a], &["PING"], &["ECHO", "OK"], &["TYPE", &a], &["GET", "combd-suite:none"], &["STRLEN", &a], &["RPUSH", &l, "1", "b"], &["LRANGE", &l, "0", "-1"], &["LRANGE", &l, "5", "6"], &["BLPOP", &l, "1"], &["EVAL", "return {1, 'a', {ok='fine'}, false, {2, {3}}, redis.status_reply('st')}", "0"], &["EVAL", "return redis.error_reply('MINE no')", "0"], &["TIME", "x"]] {
        let r = raw(&mut con, words).await;
        out.got(words[0], r);
    }
    Ok(())
}

pub async fn numbers(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let n = k("n");
    out.got("incr", AsyncCommands::incr::<_, _, i64>(&mut con, &n, 5).await);
    out.got("decr", AsyncCommands::decr::<_, _, i64>(&mut con, &n, 7).await);
    out.got("float", AsyncCommands::incr::<_, _, f64>(&mut con, &n, 0.5).await);
    out.got("as an int", AsyncCommands::get::<_, i64>(&mut con, &n).await);
    for v in [f64::INFINITY, 1e300, -0.0, 0.1] {
        AsyncCommands::set::<_, _, ()>(&mut con, &n, v).await?;
        out.got("f64", AsyncCommands::get::<_, f64>(&mut con, &n).await);
    }
    AsyncCommands::set::<_, _, ()>(&mut con, &n, i64::MAX).await?;
    out.got("too far", AsyncCommands::incr::<_, _, i64>(&mut con, &n, 1).await);
    out.got("bool", AsyncCommands::exists::<_, bool>(&mut con, &n).await);
    Ok(())
}

pub async fn lists_and_sets(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let (l, s) = (k("l"), k("s"));
    out.got("rpush", AsyncCommands::rpush::<_, _, i64>(&mut con, &l, &["a", "b", "c"]).await);
    out.got("lrange", AsyncCommands::lrange::<_, Vec<String>>(&mut con, &l, 0, -1).await);
    out.got("tuple", AsyncCommands::lrange::<_, (String, String, String)>(&mut con, &l, 0, -1).await);
    out.got("tuple of two", AsyncCommands::lrange::<_, (String, String)>(&mut con, &l, 0, -1).await);
    out.got("lpop", AsyncCommands::lpop::<_, Vec<String>>(&mut con, &l, std::num::NonZeroUsize::new(2)).await);
    out.got("sadd", AsyncCommands::sadd::<_, _, i64>(&mut con, &s, &[1, 2, 2]).await);
    out.got("smembers", AsyncCommands::smembers::<_, HashSet<i64>>(&mut con, &s).await.map(|s| s.len()));
    out.got("sismember", AsyncCommands::sismember::<_, _, bool>(&mut con, &s, 2).await);
    Ok(())
}

pub async fn hashes(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let h = k("h");
    out.got("hset", AsyncCommands::hset_multiple::<_, _, _, ()>(&mut con, &h, &[("a", "1"), ("b", "two")]).await);
    out.got("hgetall", AsyncCommands::hgetall::<_, BTreeMap<String, String>>(&mut con, &h).await);
    out.got("hash map", AsyncCommands::hgetall::<_, HashMap<String, String>>(&mut con, &h).await.map(|m| m.len()));
    out.got("pairs", AsyncCommands::hgetall::<_, Vec<(String, String)>>(&mut con, &h).await);
    out.got("hget", AsyncCommands::hget::<_, _, Option<i64>>(&mut con, &h, "a").await);
    out.got("not a number", AsyncCommands::hget::<_, _, i64>(&mut con, &h, "b").await);
    out.got("typed", AsyncTypedCommands::hgetall(&mut con, &h).await.map(|m| m.len()));
    Ok(())
}

pub async fn sorted(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let z = k("z");
    out.got("zadd", AsyncCommands::zadd_multiple::<_, _, _, i64>(&mut con, &z, &[(1.5, "a"), (3.0, "c"), (2.0, "b")]).await);
    out.got("zrange", AsyncCommands::zrange_withscores::<_, Vec<(String, f64)>>(&mut con, &z, 0, -1).await);
    out.got("zscore", AsyncCommands::zscore::<_, _, Option<f64>>(&mut con, &z, "no").await);
    out.got("zpopmin", AsyncCommands::zpopmin::<_, Vec<(String, f64)>>(&mut con, &z, 1).await);
    out.got("bzpopmin", AsyncCommands::bzpopmin::<_, Option<(String, String, f64)>>(&mut con, &z, 1.0).await);
    Ok(())
}

pub async fn streams(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let x = k("x");
    out.got("xadd", AsyncCommands::xadd::<_, _, _, _, String>(&mut con, &x, "1-1", &[("a", "1"), ("b", "2")]).await);
    AsyncCommands::xadd::<_, _, _, _, ()>(&mut con, &x, "2-0", &[("a", "3")]).await?;
    let show = |ids: Vec<StreamId>| ids.iter().map(|i| (i.id.clone(), i.get::<i64>("a"))).collect::<Vec<_>>();
    out.got("xrange", AsyncCommands::xrange_all::<_, StreamRangeReply>(&mut con, &x).await.map(|r| show(r.ids)));
    out.got("group", AsyncCommands::xgroup_create::<_, _, _, ()>(&mut con, &x, "g", "0").await);
    let o = StreamReadOptions::default().group("g", "me").count(1);
    let all = |r: Option<StreamReadReply>| r.map(|r| r.keys.into_iter().map(|key| (key.key, show(key.ids))).collect::<Vec<_>>());
    out.got("xreadgroup", AsyncCommands::xread_options::<_, _, Option<StreamReadReply>>(&mut con, &[&x], &[">"], &o).await.map(all));
    out.got("xack", AsyncCommands::xack::<_, _, _, i64>(&mut con, &x, "g", &["1-1"]).await);
    let o = StreamReadOptions::default().block(100);
    out.got("xread, waiting", AsyncCommands::xread_options::<_, _, Option<StreamReadReply>>(&mut con, &[&x], &["$"], &o).await.map(all));
    Ok(())
}

pub async fn scans(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let mut p = pipe();
    for i in 0..300 {
        p.set(k(&format!("scan:{i}")), i).ignore();
    }
    p.exec_async(&mut con).await?;
    let mut n = HashSet::new();
    let mut it = AsyncCommands::scan_match::<_, String>(&mut con, k("scan:*")).await?;
    while let Some(key) = it.next_item().await {
        n.insert(key?);
    }
    drop(it);
    out.say("scan", n.len());
    let all: Vec<_> = AsyncCommands::scan_match::<_, String>(&mut con, k("scan:1?")).await?.collect().await;
    out.say("as a stream", all.len());
    Ok(())
}

pub async fn keys_and_time(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let a = k("a");
    out.got("set_ex", AsyncCommands::set_ex::<_, _, ()>(&mut con, &a, 1, 100).await);
    out.got("ttl", AsyncCommands::ttl::<_, i64>(&mut con, &a).await.map(|t| (90..=100).contains(&t)));
    out.got("persist", AsyncCommands::persist::<_, bool>(&mut con, &a).await);
    out.got("ttl of one that stays", AsyncTypedCommands::ttl(&mut con, &a).await.map(|t| format!("{t:?}")));
    out.got("rename", AsyncCommands::rename::<_, _, ()>(&mut con, &a, k("b")).await);
    out.got("type", AsyncCommands::key_type::<_, redis::ValueType>(&mut con, k("b")).await.map(|t| format!("{t:?}")));
    out.got("del", AsyncCommands::del::<_, i64>(&mut con, &[&a, &k("b")]).await);
    let o = redis::SetOptions::default().conditional_set(redis::ExistenceCheck::NX).with_expiration(redis::SetExpiry::PX(50));
    out.got("nx", AsyncCommands::set_options::<_, _, Option<String>>(&mut con, &a, 1, o.clone()).await);
    out.got("nx again", AsyncCommands::set_options::<_, _, Option<String>>(&mut con, &a, 1, o).await);
    tokio::time::sleep(Duration::from_millis(80)).await;
    out.got("gone", AsyncCommands::exists::<_, bool>(&mut con, &a).await);
    Ok(())
}

pub async fn commands(_: &Client, mut con: Con, out: &mut Out) -> Done {
    out.got("query_async", cmd("SET").arg(k("a")).arg(3).arg("EX").arg(60).query_async::<()>(&mut con).await);
    out.got("exec_async", cmd("INCR").arg(k("a")).exec_async(&mut con).await);
    out.got("args", cmd("MGET").arg(&[k("a"), k("b")]).query_async::<(i64, Option<i64>)>(&mut con).await);
    out.got("small letters", cmd("get").arg(k("a")).query_async::<i64>(&mut con).await);
    out.got("empty", redis::Cmd::new().query_async::<()>(&mut con).await);
    out.got("not a command", cmd("NOPE").query_async::<()>(&mut con).await);
    out.got("no name", cmd("").query_async::<()>(&mut con).await);
    out.got("no answer wanted", cmd("SET").arg(k("n")).arg(1).set_no_response(true).query_async::<Value>(&mut con).await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    out.got("it was done", AsyncCommands::get::<_, i64>(&mut con, k("n")).await);
    for words in [&["CONFIG", "GET", "maxclients"][..], &["CLIENT", "GETNAME"], &["DBSIZE", "x"], &["INFO", "nothing"], &["DEBUG", "HELP"]] {
        out.got(&words.join(" "), raw(&mut con, words).await);
    }
    Ok(())
}

pub async fn errors(_: &Client, mut con: Con, out: &mut Out) -> Done {
    AsyncCommands::set::<_, _, ()>(&mut con, k("a"), "x").await?;
    let e = AsyncCommands::lpush::<_, _, ()>(&mut con, k("a"), 1).await.unwrap_err();
    out.say("parts", (e.kind(), e.code(), e.detail(), e.category(), e.is_unrecoverable_error()));
    out.got("wrong type", Err::<(), _>(e));
    out.got("not an integer", AsyncCommands::incr::<_, _, i64>(&mut con, k("a"), 1).await);
    out.got("arity", cmd("GET").query_async::<()>(&mut con).await);
    out.got("syntax", cmd("SET").arg(k("a")).arg(1).arg("WHAT").query_async::<()>(&mut con).await);
    out.got("fine after them", AsyncCommands::get::<_, String>(&mut con, k("a")).await);
    Ok(())
}

pub async fn pipelines(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let (a, b) = (k("a"), k("b"));
    out.got("mixed", pipe().set(&a, 1).ignore().incr(&a, 2).get(&a).query_async::<(i64, String)>(&mut con).await);
    out.got("exec", pipe().set(&a, 1).set(&b, 2).exec_async(&mut con).await);
    out.got("a list", pipe().get(&a).get(&b).get(k("no")).query_async::<Vec<Option<i64>>>(&mut con).await);
    out.got("one", pipe().get(&a).query_async::<(i64,)>(&mut con).await);
    out.got("all ignored", pipe().set(&a, 1).ignore().query_async::<()>(&mut con).await);
    out.got("values", pipe().set(&a, "OK").get(&a).cmd("LRANGE").arg(k("l")).arg(0).arg(1).query_async::<Vec<Value>>(&mut con).await);
    out.got("empty", pipe().query_async::<()>(&mut con).await);
    out.got("empty, atomic", pipe().atomic().query_async::<()>(&mut con).await);
    let mut p = pipe();
    for i in 0..5000 {
        p.cmd("ECHO").arg(i);
    }
    out.got("many", p.query_async::<Vec<i64>>(&mut con).await.map(|v| (v.len(), v.iter().sum::<i64>())));
    Ok(())
}

pub async fn pipeline_errors(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let a = k("a");
    out.got("one fails", pipe().set(&a, "x").lpush(&a, 1).get(&a).query_async::<(String, i64, String)>(&mut con).await);
    out.got("ignored fails", pipe().set(&a, "x").lpush(&a, 1).ignore().get(&a).query_async::<(String, String)>(&mut con).await);
    out.got("the rest ran", AsyncCommands::get::<_, String>(&mut con, &a).await);
    let mut p = pipe();
    p.set(&a, "y").ignore_errors().lpush(&a, 1).get(&a);
    out.got("asked to go on", p.query_async::<Vec<RedisResult<String>>>(&mut con).await.map(|v| v.into_iter().map(|r| r.map_err(|e| e.to_string())).collect::<Vec<_>>()));
    Ok(())
}

pub async fn transactions(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let (a, b) = (k("a"), k("b"));
    out.got("both", pipe().atomic().set(&a, 1).ignore().incr(&a, 1).get(&a).query_async::<(i64, String)>(&mut con).await);
    out.got("exec", pipe().atomic().set(&a, 1).set(&b, "OK").exec_async(&mut con).await);
    out.got("values", pipe().atomic().set(&a, 1).get(&b).lpop(k("no"), None).query_async::<Vec<Value>>(&mut con).await);
    out.got("optional", pipe().atomic().get(&a).query_async::<Option<(i64,)>>(&mut con).await);
    Ok(())
}

pub async fn transaction_errors(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let a = k("a");
    let r = pipe().atomic().set(&a, 1).cmd("GET").set(&a, 2).cmd("NOPE").arg(1).query_async::<Vec<Value>>(&mut con).await;
    out.say("each", r.as_ref().err().and_then(|e| e.clone().into_server_errors()).map(|e| e.iter().map(|(i, e)| (*i, e.to_string())).collect::<Vec<_>>()));
    out.got("refused as it's queued", r);
    out.got("so nothing ran", AsyncCommands::exists::<_, bool>(&mut con, &a).await);
    out.got("one fails as it runs", pipe().atomic().set(&a, "x").lpush(&a, 1).get(&a).query_async::<(String, i64, String)>(&mut con).await);
    out.got("the rest ran", AsyncCommands::get::<_, String>(&mut con, &a).await);
    Ok(())
}

pub async fn watched(client: &Client, con: Con, out: &mut Out) -> Done {
    let (a, mut other) = (k("a"), client.get_multiplexed_async_connection().await?);
    AsyncCommands::set::<_, _, ()>(&mut other, &a, 10).await?;
    let mut tries = 0;
    let r: RedisResult<(i64,)> = redis::aio::transaction_async(con.clone(), &[&a], |mut con, mut pipe| {
        tries += 1;
        let (a, mut other, first) = (a.clone(), other.clone(), tries == 1);
        async move {
            let v: i64 = AsyncCommands::get(&mut con, &a).await?;
            if first {
                AsyncCommands::incr::<_, _, ()>(&mut other, &a, 100).await?;
            }
            pipe.set(&a, v + 1).ignore().get(&a).query_async(&mut con).await
        }
    })
    .await;
    out.got("in the end", r);
    out.say("tries", tries);
    let r: RedisResult<()> = redis::aio::transaction_async(con.clone(), &[&a], |mut con, _| {
        let a = a.clone();
        async move { AsyncCommands::lpush::<_, _, Option<()>>(&mut con, &a, 1).await }
    })
    .await;
    out.got("an error in it", r);
    out.got("nothing watched", redis::aio::transaction_async(con.clone(), &[] as &[&str], |_, _| async { Ok(Some(())) }).await);
    out.got("fine after it", pipe().atomic().get(&a).query_async::<(i64,)>(&mut con.clone()).await);
    Ok(())
}

pub async fn watched_by_hand(client: &Client, mut con: Con, out: &mut Out) -> Done {
    let (a, mut other) = (k("a"), client.get_multiplexed_async_connection().await?);
    for changed in [false, true] {
        out.got("watch", raw(&mut con, &["WATCH", &a]).await);
        if changed {
            AsyncCommands::set::<_, _, ()>(&mut other, &a, "theirs").await?;
        }
        out.got("exec", pipe().atomic().set(&a, "mine").query_async::<Option<(String,)>>(&mut con).await);
        out.got("it is", AsyncCommands::get::<_, String>(&mut other, &a).await);
    }
    out.got("watch", raw(&mut con, &["WATCH", &a]).await);
    out.got("unwatch", raw(&mut con, &["UNWATCH"]).await);
    AsyncCommands::set::<_, _, ()>(&mut other, &a, "theirs").await?;
    out.got("exec", pipe().atomic().set(&a, "mine").query_async::<Option<(String,)>>(&mut con).await);
    out.got("unwatch, with nothing watched", raw(&mut con, &["UNWATCH"]).await);
    // Two at once are both watched.
    let (mut one, mut two, b) = (con.clone(), con.clone(), k("b"));
    let (first, second) = (["WATCH", &a], ["WATCH", &b]);
    let (r, s) = futures_util::join!(raw(&mut one, &first), raw(&mut two, &second));
    out.got("one", r);
    out.got("and another", s);
    for key in [&a, &b] {
        AsyncCommands::set::<_, _, ()>(&mut other, key, "theirs").await?;
        out.got("exec", pipe().atomic().set(&a, "mine").query_async::<Option<(String,)>>(&mut con).await);
        out.got("watch", raw(&mut con, &["WATCH", &a, &b]).await);
    }
    out.got("unwatch", raw(&mut con, &["UNWATCH"]).await);
    // One that waits as another task's EXEC ends the watching is watched.
    out.got("watch", raw(&mut con, &["WATCH", &a]).await);
    let (mut one, mut two, second) = (con.clone(), con.clone(), ["WATCH", &b]);
    let mut p = pipe();
    p.atomic().set(&a, "mine");
    let (r, s) = futures_util::join!(p.query_async::<Option<(String,)>>(&mut one), raw(&mut two, &second));
    out.got("exec", r);
    out.got("and a watch", s);
    AsyncCommands::set::<_, _, ()>(&mut other, &b, "theirs").await?;
    out.got("exec", pipe().atomic().set(&b, "mine").query_async::<Option<(String,)>>(&mut con).await);
    // In one go, and on a clone.
    out.got("in a pipeline", pipe().cmd("WATCH").arg(&a).get(&a).query_async::<(String, String)>(&mut con).await);
    AsyncCommands::set::<_, _, ()>(&mut other, &a, "theirs").await?;
    out.got("exec on a clone", pipe().atomic().set(&a, "mine").query_async::<Option<(String,)>>(&mut con.clone()).await);
    Ok(())
}

pub async fn multi_by_hand(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let a = k("a");
    for words in [&["MULTI"][..], &["SET", &a, "1"], &["UNWATCH"], &["INCR", &a], &["EXEC"], &["MULTI"], &["SET", &a, "9"], &["DISCARD"], &["GET", &a], &["EXEC"], &["DISCARD"], &["MULTI"], &["NOPE"], &["EXEC"], &["GET", &a], &["MULTI"], &["SET", &a, "9"], &["NOPE"], &["DISCARD"], &["GET", &a], &["MULTI"], &["SET", &a, "9"], &["NOPE"], &["SET", &a, "8"], &["EXEC"], &["GET", &a]] {
        out.got(words[0], raw(&mut con, words).await);
    }
    out.got("in one go", pipe().cmd("MULTI").cmd("INCR").arg(&a).cmd("EXEC").query_async::<Vec<Value>>(&mut con).await);
    Ok(())
}

pub async fn scripts(_: &Client, mut con: Con, out: &mut Out) -> Done {
    // (New each time, so it has to be loaded.)
    let once = format!("{:?}", std::time::SystemTime::now());
    let s = Script::new(&format!("-- {once}\nredis.call('SET', KEYS[1], ARGV[1]); return {{redis.call('GET', KEYS[1]), #ARGV}}"));
    let a = k("a");
    out.got("loaded", s.key(&a).arg("x").arg(2).invoke_async::<(String, i64)>(&mut con).await);
    out.got("again", s.key(&a).arg("y").invoke_async::<(String, i64)>(&mut con).await);
    out.got("evalsha", cmd("EVALSHA").arg("0".repeat(40)).arg(0).query_async::<()>(&mut con).await);
    let mut p = pipe();
    p.load_script(&s).ignore().invoke_script(s.key(&a).arg("z"));
    out.got("in a pipeline", p.query_async::<((String, i64),)>(&mut con).await);
    out.got("one that fails", Script::new("return redis.call('LPUSH', KEYS[1], 1)").key(&a).invoke_async::<()>(&mut con).await.map_err(|e| (redis::ErrorKind::Client, "it says", e.code().unwrap_or("").to_string()).into()));
    Ok(())
}

pub async fn json_values(_: &Client, mut con: Con, out: &mut Out) -> Done {
    #[derive(serde::Serialize, serde::Deserialize, Debug)]
    struct User {
        name: String,
    }
    let u = serde_json::to_string(&User { name: "ann".into() }).unwrap();
    AsyncCommands::set::<_, _, ()>(&mut con, k("u"), u).await?;
    let back: String = AsyncCommands::get(&mut con, k("u")).await?;
    out.say("a struct", serde_json::from_str::<User>(&back).unwrap());
    // (Its module isn't on this server.)
    out.got("json_set", con.json_set::<_, _, _, ()>(k("j"), "$", &User { name: "bob".into() }).await);
    Ok(())
}

pub async fn blocking(client: &Client, mut con: Con, out: &mut Out) -> Done {
    let l = k("l");
    let mut short = client.get_multiplexed_async_connection().await?;
    con.set_response_timeout(Duration::from_secs(5));
    out.got("nothing in time", AsyncCommands::blpop::<_, Option<(String, String)>>(&mut con, &l, 0.1).await);
    AsyncCommands::rpush::<_, _, ()>(&mut con, &l, "here").await?;
    out.got("there already", AsyncCommands::blpop::<_, Option<(String, String)>>(&mut con, &l, 0.1).await);
    // One waits, and the others on the same connection don't wait for it.
    let (mut a, mut b, t) = (con.clone(), con.clone(), Instant::now());
    let (r, quick) = futures_util::join!(AsyncCommands::blpop::<_, Option<(String, String)>>(&mut a, &l, 0.4), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _: Option<String> = AsyncCommands::get(&mut b, k("no")).await?;
        RedisResult::Ok(t.elapsed() < Duration::from_millis(250))
    });
    out.got("it waited", r);
    out.got("another didn't", quick);
    // From someone else, as it waits.
    let mut other = client.get_multiplexed_async_connection().await?;
    let (r, _) = futures_util::join!(AsyncCommands::blpop::<_, Option<(String, String)>>(&mut con, &l, 0.4), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        AsyncCommands::rpush::<_, _, i64>(&mut other, &l, "sent").await
    });
    out.got("it came", r);
    out.got("longer than an answer may take", AsyncCommands::blpop::<_, Option<(String, String)>>(&mut short, &l, 2.0).await);
    Ok(())
}

pub async fn timeouts(client: &Client, mut con: Con, out: &mut Out) -> Done {
    let slow = |s: f64| {
        let mut c = cmd("BLPOP");
        c.arg(k("none")).arg(s);
        c
    };
    con.set_response_timeout(Duration::from_millis(100));
    let t = Instant::now();
    out.got("on a connection", slow(1.0).query_async::<Value>(&mut con).await);
    out.say("and no later", t.elapsed() < Duration::from_millis(600));
    let c = AsyncConnectionConfig::new().set_response_timeout(Some(Duration::from_secs(3))).set_connection_timeout(Some(Duration::from_secs(1)));
    let mut con = client.get_multiplexed_async_connection_with_config(&c).await?;
    out.got("longer", slow(0.8).query_async::<Value>(&mut con).await);
    out.got("one of the app's own", tokio::time::timeout(Duration::from_millis(100), slow(0.3).query_async::<Value>(&mut con)).await.map_err(|_| (redis::ErrorKind::Client, "too late").into()).and_then(|r| r));
    out.got("fine after it", AsyncCommands::get::<_, Option<String>>(&mut con, k("no")).await);
    Ok(())
}

pub async fn managers(client: &Client, _: Con, out: &mut Out) -> Done {
    let mut m = ConnectionManager::new(client.clone()).await?;
    out.got("set", AsyncCommands::set::<_, _, ()>(&mut m, k("a"), 1).await);
    let mut n = m.clone();
    out.got("on a clone", AsyncCommands::get::<_, i64>(&mut n, k("a")).await);
    out.got("a transaction", pipe().atomic().incr(k("a"), 1).query_async::<(i64,)>(&mut n).await);
    let c = ConnectionManagerConfig::new().set_number_of_retries(1).set_response_timeout(Some(Duration::from_millis(100)));
    let mut m = client.get_connection_manager_with_config(c.clone()).await?;
    out.got("its own time", cmd("BLPOP").arg(k("none")).arg(1).query_async::<Value>(&mut m).await);
    let mut m = client.get_connection_manager_lazy(c)?;
    out.got("lazy", AsyncCommands::get::<_, i64>(&mut m, k("a")).await);
    Ok(())
}

pub async fn at_once(_: &Client, con: Con, out: &mut Out) -> Done {
    let all = join_all((0..200).map(|i| {
        let mut con = con.clone();
        async move {
            let key = k(&format!("many:{i}"));
            AsyncCommands::set::<_, _, ()>(&mut con, &key, i).await?;
            AsyncCommands::get::<_, i64>(&mut con, &key).await
        }
    }))
    .await;
    out.say("each has its own", all.iter().enumerate().filter(|(i, r)| r.as_ref().ok() == Some(&(*i as i64))).count());
    Ok(())
}

pub async fn spawned(_: &Client, con: Con, out: &mut Out) -> Done {
    let all: Vec<_> = (0..10)
        .map(|_| {
            let mut con = con.clone();
            tokio::spawn(async move { AsyncCommands::incr::<_, _, i64>(&mut con, k("n"), 1).await })
        })
        .collect();
    let mut got = vec![];
    for t in all {
        got.push(t.await.unwrap()?);
    }
    got.sort();
    out.say("each", got);
    Ok(())
}

pub async fn dropped(_: &Client, mut con: Con, out: &mut Out) -> Done {
    let mut c = con.clone();
    let slow = std::pin::pin!(AsyncCommands::blpop::<_, Value>(&mut c, k("none"), 0.3));
    let soon = std::pin::pin!(tokio::time::sleep(Duration::from_millis(30)));
    out.say("lost a race", matches!(futures_util::future::select(slow, soon).await, futures_util::future::Either::Right(_)));
    for i in 0..5 {
        AsyncCommands::set::<_, _, ()>(&mut con, k("i"), i).await?;
        out.got("still in step", AsyncCommands::get::<_, i64>(&mut con, k("i")).await);
    }
    Ok(())
}

pub async fn large(_: &Client, mut con: Con, out: &mut Out) -> Done {
    con.set_response_timeout(Duration::from_secs(20));
    let big: Vec<u8> = (0..5 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    out.got("5 MB", AsyncCommands::set::<_, _, ()>(&mut con, k("big"), &big).await);
    out.got("5 MB back", AsyncCommands::get::<_, Vec<u8>>(&mut con, k("big")).await.map(|b| b == big));
    out.got("12 MB", AsyncCommands::set::<_, _, ()>(&mut con, k("huge"), vec![7u8; 12 << 20]).await);
    AsyncCommands::del::<_, ()>(&mut con, k("huge")).await?;
    out.got("20 MB back", pipe().get(k("big")).get(k("big")).get(k("big")).get(k("big")).query_async::<Vec<Vec<u8>>>(&mut con).await.map(|v| v.len()));
    out.got("fine after it", AsyncCommands::exists::<_, bool>(&mut con, k("big")).await);
    Ok(())
}

pub async fn no_answer(_: &Client, _: Con, out: &mut Out) -> Done {
    let r = Client::open("redis://nobody.invalid/")?.get_multiplexed_async_connection().await;
    out.say("a server that isn't there", r.is_err());
    if let Ok(mut con) = r {
        out.got("a command on it", raw(&mut con, &["PING"]).await);
        out.got("one that waits", raw(&mut con, &["BLPOP", "a", "1"]).await);
        out.got("a watch", raw(&mut con, &["WATCH", "a"]).await);
    }
    Ok(())
}

pub async fn other_databases(_: &Client, mut con: Con, out: &mut Out) -> Done {
    out.got("select", raw(&mut con, &["SELECT", "9"]).await);
    out.got("and back", raw(&mut con, &["SELECT", "0"]).await);
    Ok(())
}

pub async fn subscribing(client: &Client, mut con: Con, out: &mut Out) -> Done {
    out.got("pubsub", client.get_async_pubsub().await.map(|_| ()));
    out.got("monitor", client.get_async_monitor().await.map(|_| ()));
    out.got("on a connection", con.subscribe("a").await);
    out.got("publish", AsyncCommands::publish::<_, _, i64>(&mut con, k("channel"), "x").await);
    out.got("not async", client.get_connection().map(|_| ()));
    Ok(())
}

pub async fn urls(_: &Client, _: Con, out: &mut Out) -> Done {
    for url in ["redis://cache", "redis://user:pass@cache:1/", "cache", "http://cache", "redis://cache/x"] {
        out.got(url, Client::open(url).map(|c| c.get_connection_info().addr().to_string()));
    }
    Ok(())
}

pub async fn configs(client: &Client, _: Con, out: &mut Out) -> Done {
    let c = AsyncConnectionConfig::new().set_pipeline_buffer_size(10).set_concurrency_limit(2);
    let con = client.get_multiplexed_async_connection_with_config(&c).await?;
    let all = join_all((0..10).map(|i| {
        let mut con = con.clone();
        async move { cmd("ECHO").arg(i).query_async::<i64>(&mut con).await }
    }))
    .await;
    out.say("tuned", all.into_iter().flatten().sum::<i64>());
    let r = client.get_multiplexed_async_connection_with_config(&AsyncConnectionConfig::new().set_push_sender(|_| Ok::<_, redis::aio::SendError>(()))).await;
    out.got("pushes", r.map(|_| ()));
    out.got("from a value", redis::from_redis_value::<i64>(Value::BulkString(b"7".to_vec())).map_err(Into::into));
    out.got("and back", i64::from_redis_value(Value::Int(8)).map_err(Into::into));
    Ok(())
}
