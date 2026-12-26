# Move a Rust backend to combd

This is for a backend you already run on a server, with
[axum](https://github.com/tokio-rs/axum) and
[sqlx](https://github.com/launchbadge/sqlx) on Postgres. Most of it moves as it
is. Your handlers, queries, and middleware stay, and the same code still runs
on a server.

[`examples/orders`](https://github.com/jtwebman/combd/tree/main/examples/orders)
was moved this way. Its README lists every line that changed.

## Does it fit?

It fits if the app takes requests, keeps its data in Postgres or Redis, and
calls other services over HTTP. Check these first:

| | |
|---|---|
| The versions | axum 0.8, sqlx 0.8, reqwest 0.12, and redis 1.x. Move to those on your server first, and let that run for a while. |
| The database | Postgres. sqlx's MySQL and SQLite don't work in a cell. |
| Crates with C code | They need a pure Rust one in their place. |
| Sockets, threads, files, and WebSockets | Each has [something else](#what-cant-move) to use. |

If you're on sqlx 0.9, 0.8 is a step back. The queries stay, and
`AssertSqlSafe` goes, as 0.8 takes any `&str`.

These two commands find most of what needs a change:

```sh
grep -rnE 'WebSocketUpgrade|PgListener|PgCopy|Tcp(Listener|Stream)|UdpSocket|spawn_blocking|(fs|process|thread)::|loop \{' src
cargo tree -e normal --target wasm32-wasip1 --prefix none | grep -E -- '-sys |^(axum|sqlx|reqwest|redis|tonic|lettre|rayon|rdkafka) ' | sort -u
```

The first shows the lines that need a socket, a thread, or a file. The
listener in `main` is fine. The second shows your versions, and the crates whose
name ends in `-sys`. Most of those have C code. `js-sys` and
`core-foundation-sys` don't, and build.

## The steps

1. [Install combd](quickstart.md#1-install) and the target:
   `rustup target add wasm32-wasip1`.
2. Move what `main` sets up into the library, as below.
3. Change `Cargo.toml`, and write `combd.toml`.
4. Run `cargo update` for the crates you patched, as below. Then run
   `combd build`, and fix [what doesn't build](#when-the-build-fails).
5. Run `combd dev`, and try the app at `http://shop.localhost:8080`.
6. Run your tests on a server and in a cell.
7. [Try it beside the old one](#try-it-beside-the-old-one), then move over.

## What to change

### One function that makes the router

A cell doesn't run `main`. So the settings, the log, the database, and the
migrations go in a function in `src/lib.rs`, and both use it:

```rust
pub async fn app() -> Router {
    tracing_subscriber::fmt().init();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let db = PgPoolOptions::new().max_connections(10).connect(&url).await.expect("the database");
    sqlx::migrate!().run(&db).await.expect("the migrations");
    Router::new().route("/orders", get(orders)).with_state(db)
}

combd_axum::serve!(app().await);
```

`main.rs` keeps the listener and the shutdown, which a cell has no use for. If
your router is made in the same function that listens, split that in two:

```rust
#[tokio::main]
async fn main() {
    let at = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(at, shop::app().await).await.unwrap();
}
```

`app()` runs once for each instance of the app. See [axum](axum.md#set-it-up).

### `Cargo.toml`

This is all of what's new for an app with axum, sqlx, reqwest, and redis. Leave
out the lines for what you don't use:

```toml
[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
combd-axum = { git = "https://github.com/jtwebman/combd" }

# sqlx in a cell. combd's pool does the TLS.
[target.'cfg(target_family = "wasm")'.dependencies]
sqlx = { version = "0.8", default-features = false, features = ["runtime-async-std", "postgres", "macros", "migrate"] }

# sqlx on a server: the line you had.
[target.'cfg(not(target_family = "wasm"))'.dependencies]
sqlx = { version = "0.8", features = ["runtime-tokio", "tls-rustls", "postgres"] }

[patch.crates-io]
tokio = { git = "https://github.com/jtwebman/combd" }
async-io = { git = "https://github.com/jtwebman/combd" }       # these three are for sqlx
async-std = { git = "https://github.com/jtwebman/combd" }
home = { git = "https://github.com/jtwebman/combd" }
reqwest = { git = "https://github.com/jtwebman/combd" }
redis = { git = "https://github.com/jtwebman/combd" }

[package.metadata.combd]
target = "wasm32-wasip1"
```

Give both sqlx lines the features your app uses, like `uuid` and `chrono`.

On a server, the patches for tokio, reqwest, and redis change nothing. Each one
is the real crate there. The three for sqlx aren't. With `runtime-tokio`, sqlx
uses only `home` of them, to find `~/.pgpass`, and that works. Another crate
that needs `async-std` or `async-io` 1.x doesn't work with them.

Move the crates that only your tests use to `[dev-dependencies]`, like a
`hyper-util` with all its features. Everything under `[dependencies]` is built
for the cell.

`Cargo.lock` keeps the crates it has, so run these once, for the ones you use.
The numbers are those of combd's own crates:

```sh
cargo update tokio --precise 1.999.0
cargo update reqwest --precise 0.12.999
cargo update redis --precise 1.999.0
cargo update home --precise 0.5.12       # for sqlx
```

An app that used sqlx's `runtime-async-std` before needs
[two more](sqlx.md#set-it-up).

### `combd.toml`

It goes beside `Cargo.toml`:

```toml
[app]
name = "shop"
domains = ["shop.localhost", "shop.example.com"]

[vars]
DATABASE_URL = "postgres://main"      # the pool below, by its name
REDIS_URL = "redis://cache"

[secrets]
PG_URL = { secret = "pg-url", type = "url" }
CACHE_URL = { secret = "cache-url", type = "url" }
JWT_SECRET = "jwt-secret"

[http.web]
module = "shop"                       # the package's name
routes = ["/*"]
max_concurrent = 100
stream_mb = 10                        # over the app's own limit for a body
fetch = ["api.payments.example"]      # every host it calls

[pool.main]
module = "combd:postgres"
url = "$PG_URL"
max = 20                              # for all instances, on every node
callers = ["web"]

[pool.cache]
module = "combd:redis"
url = "$CACHE_URL"
callers = ["web"]
```

Each env var your app reads is a var or a secret here. If it puts the
database's URL together from parts, the host is the pool's name, and the
database has to be the one in the pool's own URL. The user, password, and port
can be anything.

The real URLs go in `combd.dev.toml` on your machine, which stays out of git:

```toml
[secrets]
pg-url = "postgres://me:pw@127.0.0.1:5432/shop"
cache-url = "redis://127.0.0.1:6379"
jwt-secret = "only for my machine"
```

See [Apps and the manifest](apps.md), [Postgres pools](postgres.md), and
[Redis pools](redis.md).

### Jobs in the background

A loop that runs as long as the program does has to become a schedule. Give the
process a `cron`, and take its request at `/`, as in
[axum](axum.md#tokio). combd runs it once for the whole fleet.

## What to look out for

**It has many instances.** They're on every node, and they come and go. What
one keeps in memory, like a counter, a rate limit, a login session, or a
`broadcast` channel, isn't there for the others. Keep it in Postgres or Redis.
A cache is fine. See [axum](axum.md#what-each-instance-keeps).

**A panic ends its instance.** All the requests on it get a 500, and the next
one gets a new instance. `std::process::exit` does the same.

**Work that takes CPU holds up its instance.** `spawn_blocking` runs the work at
once. Hashing a password is the usual one. It takes about a second on the
interpreter, which is what `combd dev` runs. A fleet can run the app
[compiled](builders.md). For more than a little of it, use a
[CPU worker](processes.md#cpu-workers).

**A host that isn't in `fetch`** fails as if it were down. The reason is in the
error's `source()`, so log that too.

**`combd build` makes a release build,** for `combd dev` too. So what your app
does under `cfg!(debug_assertions)`, like showing more of an error, is off, and
a test that looks for it fails in a cell as it would with
`cargo test --release`.

**Files on the server aren't in the cell.** An `.env` file isn't read, so its
values go in `combd.toml`. Put a file that the app needs into it with
`include_str!`, and pages and images in [`static/`](static-files.md).

**The body limit is in two places.** combd takes 1 MB without `stream_mb`, and
answers a 413 before your app sees the request.

**The time limit on a statement** is 5 seconds, the pool's
`statement_timeout_ms`. Raise it if you have slow ones.

Each crate's page has a table of what acts in another way:
[axum](axum.md#what-acts-in-another-way),
[sqlx](sqlx.md#what-acts-in-another-way),
[reqwest](reqwest.md#what-acts-in-another-way), and
[redis](redis-crate.md#what-acts-in-another-way).

## When the build fails

The end of what `combd build` prints says what to do for the first two of these.
It may run over several lines.

| The error | What to do |
|---|---|
| `Only features sync,macros,io-util,rt,time are supported on wasm` | It's the real tokio. Add the patch, then run `cargo update tokio --precise 1.999.0`. |
| `unresolved import tokio::fs`, in `tokio-stream` | It's sqlx's `runtime-tokio`. In a cell sqlx takes `runtime-async-std`. |
| Many errors in `socket2` or `mio` | A crate asks for sockets. Often it's `hyper-util` with the feature `full`. Take only what you use, or move it to `[dev-dependencies]`. |
| `error occurred in cc-rs`, or a `build.rs` that fails | The crate has C code. Its user often has a feature for pure Rust. `jsonwebtoken` has `rust_crypto` in place of `aws_lc_rs`. |

`cargo tree -e normal --target wasm32-wasip1 -i <crate>` says what uses a crate.

## Try it beside the old one

Both can use the same Postgres and Redis at once, so there's no data to move.

1. Count connections first. The pool's `max` and your old servers' own must
   both fit in what Postgres allows.
2. [Deploy](deploying.md) the app under a name of its own, like
   `next.shop.example.com`. Every name has to be in `domains`.
3. Run your tests against it, and try it by hand.
4. Send it a small part of the real requests, from the proxy or load balancer
   you have. Pass the `Host` on, or combd answers 404. A path that only reads
   is a good first one.
5. Watch its [log and stats](stats.md) next to the old one's. Send it more as
   you trust it.

A job runs in both places while both are up. Take it out of one, or make sure
two at once do no harm.

**To go back,** send the requests to the old servers again. Nothing else has to
change, as the data never moved. Two things keep that open:

- Add no migration while you try it. sqlx refuses to start an app on a database
  that has a migration the app doesn't know, so the old one wouldn't start
  again.
- Keep the old servers running until you're sure.

If it's only the last deploy that's wrong, and not combd, use
[`combd rollback`](deploying.md#from-the-command-line).

## What can't move

| | Use instead |
|---|---|
| WebSockets in axum | They don't work in a cell yet. Keep that route on your server. |
| `PgListener`, a Redis subscription | A [source](sources.md) |
| `COPY` | `INSERT` from `UNNEST`, and `fetch` to read |
| A loop or a task that never ends | [`cron`](queues.md#cron), a [queue](queues.md), or an object's [alarm](rust-sdk.md#alarm) |
| Files on disk | A bucket over HTTP, or [storage](storage.md) in a durable object |
| Threads, `rayon` | A [CPU worker](processes.md#cpu-workers) |
| gRPC, SMTP, Kafka, and other things with sockets of their own | The service's HTTP API, or a [sidecar](fetch.md#sidecars) that speaks it |
| MySQL, MongoDB, SQLite files | A [sidecar](fetch.md#sidecars) in front, or [storage](storage.md) for SQLite |
| Crates with C code, like OpenSSL or `aws-lc-rs` | A pure Rust one, or a [sidecar](fetch.md#sidecars) |
| Running other programs | A [sidecar](fetch.md#sidecars) |
| reqwest with a client certificate, a proxy, or HTTP/2 only | A [sidecar](fetch.md#sidecars) |
| Metrics counted in the process | combd's [stats](stats.md) |

What can't move doesn't stop the rest. Leave that part on your server, and have
your proxy send each path to the one that has it.
