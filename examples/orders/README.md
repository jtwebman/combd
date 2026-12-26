# orders: a server's backend, moved to combd

A small shop's backend in Rust, with axum, sqlx, and reqwest. Products with
photos, accounts, orders that are paid for at a payment provider, and a job
that expires what nobody paid for.

It was written for a server first, with no thought of combd. Then it was moved.
The same code still runs both ways, and [what changed](#what-changed) is below.

**The live feed isn't moved.** `/live` is a WebSocket. It works on a server. In
a cell it answers 400, because axum's WebSockets don't work there yet.

## On combd

You need a Postgres. Name a database on it in `combd.dev.toml`:

```toml
[vars]
PAYMENTS_URL = "https://payments.example.com/charge"

[secrets]
pg-url = "postgres://postgres:postgres@127.0.0.1:5432/orders"
```

Then:

```sh
rustup target add wasm32-wasip1
cd examples/orders
combd dev         # http://orders.localhost:8080
curl http://orders.localhost:8080/signup --json '{"email": "ann@example.com", "password": "correct horse"}'
```

There's no real payment provider, so `/orders/{id}/pay` answers 502 until you
name yours, in `PAYMENTS_URL` and in the `fetch` list.

## On a server

```sh
createdb orders
export DATABASE_URL=postgres://localhost/orders
cargo run      # on 127.0.0.1:3001
```

## The tests

sqlx gives each test a database of its own. The ones for the API also run on
the app in a cell, with nothing changed in what they ask or expect. Only the
live feed's is another one there.

```sh
cargo test                                             # on a server
combd build && COMBD=$(which combd) cargo test --test api     # in a cell
```

## What changed

No handler changed, no query, and no middleware. `auth.rs`, `error.rs`,
`live.rs`, `orders.rs`, and `products.rs` are as they were, all 409 lines.

| Where | Lines | What, and why |
|---|---|---|
| `src/main.rs`, `src/lib.rs` | 17 moved | The settings, the log, and the database were set up in `main`. A cell doesn't run `main`, so that's a function in the library now, `start`, and both use it. |
| `src/lib.rs` | 7 new | `combd_axum::serve!` with the router and the job's route, and an import. This is what a cell runs. |
| `src/jobs.rs` | 16 new | The job ran in a loop for as long as the program did. A cell has no such thing, so combd's `cron` asks for it each minute, at `/`. It was every 30 seconds. |
| `Cargo.toml` | 2 new | `[lib] crate-type`, to build a module. |
| `Cargo.toml` | 1 new | `combd-axum`. |
| `Cargo.toml` | 1 line is 4 | sqlx has other features in a cell, `runtime-async-std` and no TLS. Your own machine keeps the ones it had. |
| `Cargo.toml` | 6 new | `[patch.crates-io]`, for what tokio, sqlx, and reqwest have under them. |
| `Cargo.toml` | 2 new | `wasm32-wasip1`, the target `combd build` uses. |
| `Cargo.toml` | 4 new | `[profile.release]`, for a smaller module. It works without. |
| `combd.toml` | new | The routes, the database, the hosts it may call, and the schedule. |
| `tests/` | 1 new file, 28 new lines | Only to run the tests on a cell too. |

## What to look out for

Before it builds:

- **`Cargo.lock` keeps the old crates.** Run `cargo update tokio --precise
  1.999.0`, `cargo update reqwest --precise 0.12.999`, and `cargo update home
  --precise 0.5.12` once. Until then the build stops. For tokio the error is `Only
  features sync,macros,io-util,rt,time are supported on wasm`. `combd build` says
  what to run.
- **sqlx's `runtime-tokio` doesn't build for a cell.** The error is about
  `tokio::fs` in `tokio-stream`, and never names sqlx. `combd build` does. The
  table above has the fix.
- **`panic = "abort"` in the release profile** is in combd's other examples. Leave
  it out if you also run the app on a server, where one panic would end it.

Before it runs:

- **Every host it calls has to be in `fetch`.** One that isn't fails as if the
  host were down. reqwest's error says only `error sending request`, and its
  `source()` says why, so log that too.
- **The database's URL is in two places.** `DATABASE_URL` is `postgres://main`,
  the pool's name. The real one is a secret, for the pool. An option after the
  `?` that only sqlx knows, like `statement-cache-capacity`, has to go.
- **`domains`.** A request with another `Host` gets a 404 from combd, and the app
  never sees it.
- **`stream_mb`.** It has to be over the app's own limit for a body, or combd
  answers first, in its own words. Without it, no body over 1 MB comes in.

Once it runs:

- **Work that takes CPU holds up its instance.** `spawn_blocking` runs the work at
  once, as a cell has one thread. Here that's the password's hash. It takes
  about a second interpreted, where a server takes tens of milliseconds, and
  the instance's other requests wait. On a fleet, set `engine = "compiled"`.
  `combd dev` interprets either. If you get many logins, hash in a
  [CPU worker](https://docs.combd.dev/processes.html#cpu-workers).
- **There are many instances**, on every node. `max_connections` is each one's
  own, and the pool's `max` is the limit for all of them. A
  `broadcast` channel reaches only its own instance, which is what the live
  feed would trip over even with WebSockets.
- **The job isn't one per program.** combd runs it once in the whole fleet. On
  servers, each one ran its own, and `SKIP LOCKED` kept them apart. Both
  are fine here.
- **Your route `/`**, if you have one, gets the `CRON` requests too. Look at the
  method first, as nobody outside can send that one.
- **The clock counts in milliseconds.** A time from `Utc::now()` has no
  microseconds in a cell. One from Postgres still does.
