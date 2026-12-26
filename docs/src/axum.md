# axum

An [axum](https://github.com/tokio-rs/axum) 0.8 `Router` runs in a cell. Its
handlers, extractors, state, middleware, and layers stay as they are.

## Set it up

In `Cargo.toml`, add `combd-axum`, and one line under `[patch.crates-io]`:

```toml
[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
axum = "0.8"
combd-axum = { git = "https://github.com/jtwebman/combd" }
tokio = { version = "1", features = ["full"] }

[patch.crates-io]
tokio = { git = "https://github.com/jtwebman/combd" }

[package.metadata.combd]
target = "wasm32-wasip1"
```

If your app has a `Cargo.lock` already, run
`cargo update tokio --precise 1.999.0` once. That's combd's number, which is
over any real one. Without it, the build stops at the real tokio with `Only
features sync,macros,io-util,rt,time are supported on wasm`.

Then serve the router, in `src/lib.rs`:

```rust
use axum::{routing::get, Router};

pub async fn app() -> Router {
    Router::new().route("/", get(|| async { "hello" }))
}

combd_axum::serve!(app().await);
```

`serve!` takes any expression that makes a `Router`. It runs once for each
instance, when its first request comes, and the others wait for it. So connect
to your database there, and set up your logging.

In `combd.toml`, give the process streams, and many requests at once:

```toml
[http.web]
module = "shop"
routes = ["/*"]
stream_mb = 50
max_concurrent = 100
```

Every node needs combd 0.2.1.

`src/main.rs` can stay, with `axum::serve` and the same `app()`. `combd build`
leaves it out. Run it on your own machine, and test the router there as you
always have. `serve!` does nothing outside a cell.

## tokio

The `tokio` in `[patch.crates-io]` is combd's. On your own machine it's all of
the real one, version 1.55. In a cell it's this:

| | |
|---|---|
| `sync`, `select!`, `join!`, `pin!`, `task_local!`, the `io` traits | The real ones. |
| `spawn`, `JoinHandle`, `JoinSet`, `time` | combd's own, and they act the same. |
| `spawn_blocking`, `block_in_place` | They run the work at once. Every request of the instance waits for it, so keep it short, or give it to a [CPU worker](processes.md#cpu-workers). |
| `net` | The types are there. To open a socket is an error. |
| `signal` | It's there, and no signal ever comes. |
| `fs`, `process` | Not there. The app doesn't build. |
| `runtime::Runtime` | An error. You don't need one. |

Crates on top of tokio get it too, such as `tokio-util` and `tokio-stream`.

A task belongs to the request that spawned it. It can go on after the answer,
for up to 60 s after the request came, or longer with a longer `timeout_ms`. A
job that runs forever doesn't work, even one that `app()` starts. Neither does
a crate that needs one, such as tower's `Buffer`.

After the answer, a task lasts only while something it asked combd for is on
its way, like a timer, a query, or a call. If it only waits for another request,
on a channel or a semaphore, it's dropped at the next thing it asks for.

For a job that comes back, give the process a [`cron`](queues.md#cron). It
comes as a request to `/` with the method `CRON`, which nobody outside can
send:

```rust
use axum::http::{Method, StatusCode};
use axum::routing::any;

combd_axum::serve!(app().await.route("/", any(|method: Method| async move {
    if method.as_str() != "CRON" {
        return StatusCode::NOT_FOUND;
    }
    clean_up().await
})));
```

To run one more often than each minute, use a durable object with an
[alarm](rust-sdk.md#alarm).

## Bodies

With `stream_mb`, an upload is read as your handler asks for it, and an answer
goes out as it's made. That's server-sent events too. A request can go on for as
long as its client keeps up. An answer that sends nothing for 30 s is given up
on, or for `timeout_ms` if that's longer. So use `Sse::keep_alive`.

- An upload that's cut off gives an error from the body, as in axum. So does
  one that a task reads after the answer. Read it first.
- When an answer's body fails, the connection breaks off, so the client knows
  it isn't whole. The error goes to the log.
- When a client goes away, the body it was getting is dropped at its next
  piece.

Without `stream_mb`, the same router works with whole bodies:

- A request's body is at most 1 MB. A larger one gets a 413 before your router
  sees it, and one with no length (`transfer-encoding: chunked`) gets a 400.
- An answer goes out once all of it is made. It's at most 15 MB. A larger one is
  a 500, and so is one whose body fails.

axum's own limits still count. Its extractors take 2 MB unless you set
`DefaultBodyLimit`.

## What each instance keeps

A process has many instances, on every node, and they come and go. Your state
is one instance's alone. A connection pool or a cache is fine there. A counter
isn't, and a `tokio::sync::broadcast` channel reaches only the requests on the
same instance. Use [Postgres](postgres.md), [Redis](redis.md), a durable
object, or a [topic](topics.md) for what all of them share.

## What doesn't work

| | |
|---|---|
| `WebSocketUpgrade` | It builds, and the handshake gets a 400 or a 404. Use a [WebSocket session](processes.md#websocket-sessions) beside the router. |
| `CatchPanicLayer` | A panic ends the instance. All its requests get a 500, and the next one gets a new instance. |
| tower-http's `ServeDir` and `ServeFile` | The feature `fs` doesn't build. combd serves [static files](static-files.md). |
| Graceful shutdown | There's none to write. combd lets requests end when you deploy. |

## What acts in another way

| | Under `axum::serve` | In a cell |
|---|---|---|
| A panic in a handler | That connection breaks | A 500, for every request on the instance |
| A client that goes away before the answer | The handler is dropped | It runs to its end |
| A whole answer with an `etag` that the client already has | A 200 | A 304 |
| An answer with no `content-type` | It has none | `application/json`, or `application/octet-stream` for a stream |
| An answer that streams | It has a `content-length` when axum knows it | It never has one |
| The answer to a `HEAD` | Has a `content-length` | Doesn't |
| A header that isn't UTF-8 | Its own bytes | A `�` for each bad one |
| Trailers | Sent | Left out |
| `ConnectInfo<SocketAddr>` | Needs `into_make_service_with_connect_info` | Always there. The port is 0. |
| A body read by another request's task | Works | An error, if it streams |

Behind a proxy, `ConnectInfo` has the proxy's address, as it does under
`axum::serve`. A request also has the headers
[`combd-client-ip` and `combd-scheme`](processes.md#requests-and-answers),
which no client can set.

tower-http's CORS, limits, time limits, request ids, compression, and tracing
work, and so does multipart. `axum-extra` and the rest of `tower` and
`tower-http` build. A layer around the whole router goes in as
`Router::new().fallback_service(layer.layer(router))`.
[`sdk/axum`](https://github.com/jtwebman/combd/tree/main/sdk/axum) has the
tests that compare the two.

## Logging

`tracing-subscriber` prints to combd's log. A cell has `NO_COLOR=1` in its
environment, so it prints no color codes there. `EnvFilter` works too, with a
var of your app's.

## With reqwest and redis

Both work beside axum, with a patch line of their own: see
[reqwest](reqwest.md) and [the redis crate](redis-crate.md).

## With sqlx

Use both patches, and see [sqlx](sqlx.md) for its features and what's
different:

```toml
[patch.crates-io]
tokio = { git = "https://github.com/jtwebman/combd" }
async-io = { git = "https://github.com/jtwebman/combd" }
async-std = { git = "https://github.com/jtwebman/combd" }
home = { git = "https://github.com/jtwebman/combd" }
```

[`examples/parcels`](https://github.com/jtwebman/combd/tree/main/examples/parcels)
is a small app on both, that also runs on your own machine.
[`examples/orders`](https://github.com/jtwebman/combd/tree/main/examples/orders)
is a larger one that ran on a server first, with a list of every line that
changed to move it.
