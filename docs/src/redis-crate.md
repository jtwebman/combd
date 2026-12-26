# redis

Code written for the [`redis`](https://github.com/redis-rs/redis-rs) crate
1.x, the async API, runs in a cell on a [Redis pool](redis.md). Commands,
pipelines, transactions, scripts, and types are the real crate's own, so
values and Redis's errors are the same. Your code stays as it is, but for the
URL.

## Set it up

Add two lines to `Cargo.toml` under `[patch.crates-io]`. The `redis` dependency
stays as it is, with its features. `tokio` is there for the `OnceCell` below:

```toml
[dependencies]
combd-sdk = { git = "https://github.com/jtwebman/combd" }
redis = { version = "1.8", features = ["tokio-comp"] }
tokio = { version = "1", features = ["sync"] }

[patch.crates-io]
redis = { git = "https://github.com/jtwebman/combd" }
tokio = { git = "https://github.com/jtwebman/combd" }

[package.metadata.combd]
target = "wasm32-wasip1"
```

If your app has a `Cargo.lock` already, run these once:

```sh
cargo update redis --precise 1.999.0
cargo update tokio --precise 1.999.0
```

The URL is `redis://` and the name of a pool in `combd.toml`:

```rust
use redis::{aio::MultiplexedConnection, AsyncCommands, Client, RedisResult};
use tokio::sync::OnceCell;

static DB: OnceCell<MultiplexedConnection> = OnceCell::const_new();

async fn visits(page: &str) -> RedisResult<i64> {
    let db = DB.get_or_try_init(|| async { Client::open("redis://cache")?.get_multiplexed_async_connection().await }).await?;
    db.clone().incr(format!("visits:{page}"), 1).await
}
```

The server's address, user, password, database number, and TLS are the
[pool's](redis.md#the-manifest). A user, password, or port in the app's URL
isn't used.

It works in async handlers, `cell_async!`, and not in `cell!`. Every node needs
combd 0.2.1.

## Connections

A `MultiplexedConnection` holds no connection. Each command, and each pipeline,
goes to the pool by itself, on whichever connection is free. So one can be
shared by every request on the instance, and a new one costs nothing.
`ConnectionManager` is the same thing by another name, as the pool connects
again by itself. A pool of yours on top of it (`deadpool-redis`, `bb8-redis`)
compiles, but adds nothing.

Two things need a connection to themselves, and get one:

- `WATCH` and `MULTI`, until `EXEC`, `DISCARD`, or `UNWATCH`. That's how
  `transaction_async` works here. It belongs to the request, so two requests on
  one shared connection don't see each other's. On a real shared connection
  they do. If the request ends first, it's undone. Within one request, run one
  transaction at a time, as with the real crate.
- A command that waits, like `BLPOP` or `XREAD BLOCK`, while it waits. Others
  on the same connection aren't held up.

Each takes one of the pool's `max` for that time.

An atomic pipeline (`pipe().atomic()`) needs none. Use one instead of `MULTI` by
hand.

## Timeouts

An answer may take 500 ms, as with the real crate. Set it with
`AsyncConnectionConfig::set_response_timeout`, or on the connection. The time
in line for a free connection counts, so with a busy pool, give it more. The
pool's own [`timeout_ms`](redis.md#the-manifest) and `wait_ms` hold too. The
time to connect is the pool's, and `set_connection_timeout` changes nothing.

After a timeout the command may have run anyway.

## What a cell can't have

These give an error that says what to use:

| | |
|---|---|
| `get_async_pubsub`, `subscribe`, a push sender | Use a [source](sources.md). `PUBLISH` works. |
| `SELECT`, or a database number in the app's URL | Give each database a pool of its own, with the number in the pool's URL. |
| `get_connection`, which isn't async | Use `get_multiplexed_async_connection`. |
| `rediss://` in the app's URL | The pool's URL says it, and its [`ca`](redis.md#the-manifest). |
| `protocol=resp3` | A pool speaks RESP2. |
| [Commands a pool doesn't allow](redis.md#what-isnt-allowed): `CONFIG`, `CLIENT`, `INFO`, `FLUSHALL`, `MONITOR`, and so on | Run them from outside. |

The features `cluster`, `cluster-async`, and `sentinel` don't build for a cell. A
pool is one server. The features for TLS and other runtimes are taken and
change nothing.

## What acts in another way

| | redis | In a cell |
|---|---|---|
| A server that can't be reached | `get_multiplexed_async_connection` fails | The first command fails, often as a timeout. The node's log says why. |
| A command the pool doesn't allow, in a pipeline | Redis's error for that one | An error for the whole pipeline, and none of it runs |
| A request over 10 MB or 10,000 commands | It's sent | An error, and none of it runs |
| Answers over 16 MB | They come | An error. The commands may have run. |

A command that isn't allowed inside a `MULTI` makes its `EXEC` fail, as an error
from Redis would. Everything else in our tests gives the same result, on the
same server, as the real crate.
[`sdk/redis`](https://github.com/jtwebman/combd/tree/main/sdk/redis) has the
tests.

## Other versions

It's for redis 1.x. An app or a crate that needs another version gets the real
one, and it can't connect from a cell.

[`examples/scores`](https://github.com/jtwebman/combd/tree/main/examples/scores)
keeps a game's best scores.
