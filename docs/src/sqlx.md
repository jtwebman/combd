# sqlx

[sqlx](https://github.com/launchbadge/sqlx) 0.8 runs in a cell on a
[Postgres pool](postgres.md). It's the real crate, not a copy. Your queries,
derives, transactions, and migrations stay as they are.

## Set it up

In `Cargo.toml`, use sqlx with `runtime-async-std` and no TLS feature, and add
three lines under `[patch.crates-io]`:

```toml
[dependencies]
combd-sdk = { git = "https://github.com/jtwebman/combd" }
sqlx = { version = "0.8", default-features = false, features = ["runtime-async-std", "postgres", "macros", "migrate"] }

[patch.crates-io]
async-io = { git = "https://github.com/jtwebman/combd" }
async-std = { git = "https://github.com/jtwebman/combd" }
home = { git = "https://github.com/jtwebman/combd" }

[package.metadata.combd]
target = "wasm32-wasip1"
```

Those three are the crates under sqlx that open sockets and run tasks. combd
has its own. Take them from the same place as `combd-sdk`, at the same version.

Outside a cell they aren't the real crates. They do just enough for sqlx's
macros on your machine. So on a server, use sqlx with
[`runtime-tokio`](#your-tests).

If your app has a `Cargo.lock` already, run `cargo update home --precise 0.5.12`
once. Without it, an old lock can keep the real `home`, which doesn't build for a
cell. If your app used `runtime-async-std` before, the lock can keep the real ones
of the other two as well. Then run these too, in this order:

```sh
cargo update async-std --precise 1.13.0
cargo update async-io --precise 1.13.0
```

The URL's host is the pool's name in `combd.toml`:

```rust
use combd_sdk::{cell_async, json, Request, Response};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::sync::OnceLock;

static DB: OnceLock<PgPool> = OnceLock::new();

async fn handle(_: Request<'_>) -> Response {
    let db = DB.get_or_init(|| PgPoolOptions::new().connect_lazy("postgres://main").unwrap());
    match sqlx::query_scalar::<_, i64>("SELECT count(*) FROM posts").fetch_one(db).await {
        Ok(n) => Response::json(200, &json!({ "posts": n })),
        Err(e) => Response::text(500, &e.to_string()),
    }
}

cell_async!(handle);
```

If your app reads `DATABASE_URL`, make it a var with that value, and no code
changes. The user, password, and port in the URL aren't used. The pool's own
URL has those.

It works in async handlers, `cell_async!`, and not in `cell!`.

Every node needs combd 0.2.1. On an older one the cell crashes when it first
connects, and the node's log says `exit 71`.

## Connections

sqlx's connections cost nothing in a cell. One takes a real connection only
while it needs it:

- A statement on `&pool` runs on whichever of the pool's connections is free.
- `begin` takes one until the transaction ends. When a transaction is dropped,
  it's rolled back.
- A `SET`, a temp table, or a session's advisory lock takes one until sqlx's
  connection goes back to its pool. Outside a transaction, a `ping()` counts as
  going back, so the lock or the temp table is gone after it.

So keep one `PgPool` for the instance, as above. The limit on the database's
connections is `max` in `combd.toml`, for the whole fleet. sqlx's
`max_connections` is how many statements and transactions one instance has at
once.

A connection's time zone is UTC, as sqlx always sets it. If your database has
another, each statement needs a connection of its own to set it on, and that's
slower. To avoid it, run `ALTER DATABASE shop SET timezone = 'UTC'`.

A setting made in `after_connect` or in the URL's `options` works, and is
slower in the same way.

## Large results

A result of over 16 MB comes in pages, so `fetch` can read one of any size. In
a transaction every result does. Outside of one, sqlx's first try gets nothing,
and the statement runs a second time, in a read-only transaction. After that
the instance knows, and asks for pages at once.

The time your app takes over the rows doesn't count towards the pool's
`statement_timeout_ms`, so a slow client can download a long export. The
whole transaction still has `lease_ms`, 60 s by default. Raise that if clients
may take longer.

A statement that writes, and returns over 16 MB, gives an error outside a
transaction. What it wrote is saved. In a transaction it works, but past 16 MB
your app's time does count.

## The macros

`query!`, `query_as!`, and `query_scalar!` check your SQL while the app
compiles, on your machine. They need `DATABASE_URL` there, with a real URL, or
the `.sqlx` folder from `cargo sqlx prepare`. A database that takes only TLS
needs the folder.

`migrate!` works, with many statements in a file. Each statement still has the
pool's `statement_timeout_ms`, 5 s by default, so raise it for a long one. A
request also has its own limit. Run a very long migration with sqlx's command
line tool.

## What doesn't work

| | |
|---|---|
| `LISTEN`, `PgListener` | An error. Use a [source](sources.md). |
| `COPY` | An error. Insert many rows with `UNNEST`, and read many with `fetch`. |
| `Connection::describe` | An error. The macros don't need it in a cell. |
| A statement and its values of over 10 MB | An error. Send less at a time. |
| One row of over 16 MB | An error. Past 17 MB, the connection closes too. |
| TLS features | The app doesn't build. The pool does [TLS](postgres.md#tls). |
| Other databases, `sqlx::any` | They aren't here. |
| sqlx 0.9 | Not yet. |

## What acts in another way

| | On its own connection | In a cell |
|---|---|---|
| A statement that fails after some rows, outside a transaction | The rows, then the error | The error |
| In a transaction, the same | The rows, then the error | Most of the rows, then the error |
| A `fetch` your app reads slowly | Its time counts towards `statement_timeout` | It doesn't |
| A script (`raw_sql`) that fails | The results before it, then the error | The error |
| A script of many statements that returns rows | Each column has its type | Each column is `TEXT` |
| A table changed since a connection first read it | An error, `cached plan must not change result type` | The new columns |
| An advisory lock or temp table left on a connection that went back to the pool | It stays | It's gone |
| An error's `position`, `schema`, `data_type`, `where`, and `routine`, and a column's table | There | Not there |
| `lastval()` and `currval()`, for an id made outside the transaction | The connection's last id | An error. Use `RETURNING`, or do both in one transaction. |
| `NOTICE` messages | Logged | Not logged |
| `application_name` | As you set it | The pool's |
| A database in the URL that isn't the pool's | You're connected to it | An error |
| No connection in time, or a lost one | `Error::PoolTimedOut` or `Error::Io` | The same two, and `Error::Io` when combd's pool is full |
| `SELECT` with no columns | Its rows | No rows |

A setting made inside a function, or with `set_config`, lasts only until the
connection goes back to its pool. Use `SET`.

Everything else in our tests gives the same result, on the same database, as
sqlx does on a connection of its own.
[`sdk/sqlx`](https://github.com/jtwebman/combd/tree/main/sdk/sqlx) has the
tests.

## Pool options

| | |
|---|---|
| `max_connections`, `acquire_timeout` | Work, for one instance. An `acquire_timeout` of 60 s or more never ends the wait. |
| `after_connect`, `before_acquire`, `after_release` | Work. |
| `test_before_acquire` | Asks nobody, and costs nothing. |
| `min_connections`, `idle_timeout`, `max_lifetime` | Harmless. An idle connection holds nothing. |

## Your tests

Run your app's own tests on your machine with sqlx's usual runtime. Give each
target its own feature:

```toml
[target.'cfg(target_family = "wasm")'.dependencies]
sqlx = { version = "0.8", default-features = false, features = ["runtime-async-std", "postgres", "macros", "migrate"] }

[target.'cfg(not(target_family = "wasm"))'.dependencies]
sqlx = { version = "0.8", default-features = false, features = ["runtime-tokio", "postgres", "macros", "migrate"] }
```

[`examples/bookings`](https://github.com/jtwebman/combd/tree/main/examples/bookings)
is a small app on all this.
