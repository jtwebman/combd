# Redis pools

Cells reach Redis as they reach [Postgres](postgres.md): through a pool the
host runs. The node keeps the connections and the password. A cell waiting
for an answer is paused and costs no CPU.

## The manifest

```toml
[secrets]
REDIS_URL = { secret = "redis-url", type = "url" }

[http.api]
module = "shop"
routes = ["/api/*"]

[pool.cache]
module = "combd:redis"
url = "$REDIS_URL"
max = 20
callers = ["api"]
```

The URL is `redis://user:password@host:6379/0`, or `rediss://` for TLS,
with the certificate checked against the public roots. The user, password,
port, and database number are optional.

If the server's certificate is from a CA of your own, give the pool a `ca`,
as for [Postgres](postgres.md#a-private-ca). Connections are then always TLS.
A server whose certificate doesn't pass gets no password. The cell sees a
timeout, and the node's log says what's wrong with it.

| Setting | Default | What it does |
|---|---|---|
| `timeout_ms` | 5000 (1 to 3600000) | How long one request (a command, or a batch) may take. Past it, the connection is dropped. |

The rest (`max` for the whole fleet, `wait_ms`, `lease_ms`, `callers`, ...)
work as in a [Postgres pool](postgres.md#the-manifest), and so does
[where it may connect](postgres.md#where-a-pool-may-connect).

## In Rust

If your code uses the `redis` crate, it [runs in a cell](redis-crate.md) as it
is. combd's own way needs no other crate:

```rust
use combd_sdk::redis::{atomic, cmd, pipe};

cmd("SET").arg(key).arg(value).arg("EX").arg(60).send("cache")?;
let hit = cmd("GET").arg(key).send("cache")?.text();   // None: no such key

// Several in one round trip:
let both = pipe().cmd(cmd("GET").arg("a")).cmd(cmd("GET").arg("b")).send("cache")?;

// With nothing in between (MULTI and EXEC):
atomic().cmd(cmd("INCR").arg("n")).cmd(cmd("EXPIRE").arg("n").arg(60)).send("cache")?;
```

An argument is text, a number, or bytes. In an
[async handler](rust-sdk.md#async-handlers-task), end with
`.wait("cache").await?` instead, and other requests run meanwhile. Lua works
through `EVAL` and `EVALSHA`.

### A connection of your own

`WATCH`, `SELECT`, and commands that wait (`BLPOP`, `XREAD BLOCK`) need a
connection nobody else is using. In an async handler:

```rust
let mut s = redis::Session::open("cache").await?;
s.run(cmd("WATCH").arg("stock")).await?;
let left = s.run(cmd("GET").arg("stock")).await?.int().unwrap_or(0);
let sold = s.run_all(atomic().cmd(cmd("SET").arg("stock").arg(left - 1))).await?;
// None: somebody changed it first, and nothing ran.
```

It goes back to the pool when it's dropped, with its `WATCH`, `MULTI`, and
`SELECT` undone. A command that waits must be done within `timeout_ms`.

## What isn't allowed

- `SUBSCRIBE` and its kind, and `MONITOR`. They take a connection over.
  `PUBLISH` works. To subscribe, use a [source](sources.md).
- Commands for whoever runs the server: `CONFIG`, `FLUSHALL`, `SHUTDOWN`,
  `ACL`, and so on. `MIGRATE` too, which makes Redis connect elsewhere.
- Any command combd doesn't know. A module's commands (`JSON.SET`) pass.

Redis Cluster isn't supported yet.

## When it fails

An error's `sent` says whether the commands may have run anyway: the answer
timed out, or the connection broke. combd never sends them twice by itself.
Before you do, make sure that's safe. `SET` usually is and `INCR` isn't.

A request is at most 10 MB and 10,000 commands, and an answer 16 MB.
