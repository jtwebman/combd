# The Rust SDK

`combd-sdk` is a small crate for writing a combd app in Rust: a request
in, a response out, plus SQLite, Postgres, WebSockets, alarms, the clock,
env vars, and calls between processes. An HTTP worker can be `async`.
It lives in the repo at `sdk/rust/`. `combd new` puts it in your
`Cargo.toml`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
combd-sdk = { git = "https://github.com/jtwebman/combd" }

[profile.release]
opt-level = "s"
lto = true
panic = "abort"
strip = true
```

Build for `wasm32-wasip1`, added with `rustup target add wasm32-wasip1`.
`combd build` runs `cargo build --release` for the target your `Cargo.toml`
names and copies the result to `modules/<package>.wasm`, where
`module = "<package>"` finds it.

```toml
[package.metadata.combd]
target = "wasm32-wasip1"
```

An app without those lines builds for `wasm32-unknown-unknown`, as every
app did before 0.2.1. To move one, add them.

### What Rust's standard library can do

On `wasm32-wasip1`:

- `SystemTime::now()` and `Instant::now()` work, to the millisecond. Crates
  that use them work too, like `chrono` and `uuid`.
- `println!` and `eprintln!` go to combd's [log](stats.md#what-apps-print).
- `std::env::var` reads the app's vars and secrets.
- Random numbers work, and so does `HashMap`.
- Files, sockets, and threads give an error. Use [storage](storage.md),
  [pools](postgres.md), [`fetch`](fetch.md), and `task::spawn`.
- `std::thread::sleep` panics. Use `task::sleep`.

On `wasm32-unknown-unknown` the clocks panic and printing does nothing. Use
the SDK's `now_ms` and `env` there.

## A handler

```rust
use combd_sdk::{cell, json, sql, Request, Response};

fn handle(req: Request) -> Response {
    match (req.kind, req.method, req.route()) {
        ("api", "GET", "/") => Response::html("<h1>hi</h1>"),
        ("do", "POST", "/incr") => {
            sql::run("CREATE TABLE IF NOT EXISTS n (v INTEGER)", &[]).unwrap();
            sql::run("INSERT INTO n VALUES (1)", &[]).unwrap();
            let rows = sql::run("SELECT count(*) FROM n", &[]).unwrap();
            Response::json(200, &json!({ "count": rows[0][0] }))
        }
        _ => Response::text(404, "not found"),
    }
}

cell!(handle);
```

`cell!(handle)` wraps your function in the exports the host calls,
`alloc`, `release`, and `handle`. Any name works. It also sends a panic's
message to stderr, which combd logs beside the crash. With
`panic = "abort"`, a cell would otherwise die without a word.

One module can serve many processes. Match on `req.kind`, or read
`COMBD_PROCESS` with `env`.

## `Request`

| Field or method | What it is |
|---|---|
| `kind` | `"api"` (an `http` process) or `"do"` (a durable object or a WebSocket session). |
| `method` | `"GET"`, `"POST"`, ..., or an event: `"ALARM"`, `"TICK"`, or a WebSocket's, which [`ws::event`](#websockets-ws) reads. |
| `path` | The path, with its query string, if any. |
| `body` | The body as text, or empty if it isn't text (UTF-8). |
| `bytes` | The body as it came, any bytes. |
| `route()` | The path without its query string. |
| `query(name)` | A query parameter, as written, not decoded. |
| `json()` | The body as JSON, or `Value::Null` if it isn't. |
| `header(name)` | A header, in any case; the first, if it came more than once. |
| `headers()` | All of them, in order, names in lower case. |
| `cookie(name)` | A cookie, as written. |
| `client_ip()` | The address it came from, which a client can't forge. |

See [Processes](processes.md#requests-and-answers) for what each kind of
process gets.

## `Response`

```rust
Response::text(404, "not found")          // text/plain; charset=utf-8
Response::json(200, &json!({ "ok": true }))
Response::html("<p>hi</p>")               // 200, text/html; charset=utf-8
Response::bytes(200, "image/png", png)    // any bytes
Response::json(201, &v).header("location", "/posts/7")
```

The host passes on every header but the few that are its own
([Answers](processes.md#answers)). Give an answer an `etag`, and a client
that has it already gets a 304; `accept-ranges: bytes`, and it can ask for a
part.

## Streams (`stream`)

For an `http` process with [`stream_mb`](processes.md#streams): the body as
it arrives, and an answer that goes out as it's written, a piece at a time
however big either is.

```rust
let mut answer = stream::start(Response::text(200, ""));
while let Ok(Some(bytes)) = stream::read() {
    if answer.write(&bytes).is_err() {
        break; // the client is gone
    }
}
answer.done()
```

`read` gives up to 64 KB, `None` at the end, and `Err(Gone)` if the upload
was cut off: what came isn't all of it. `read_all(max)` reads a body that
should be small.

In an [async handler](#async-handlers-task), use `task::stream`, with
`.await`. Other requests go on while this one's client is slow:

```rust
let mut answer = task::stream::start(Response::text(200, "")).await;
while let Ok(Some(bytes)) = task::stream::read().await {
    if answer.write(&bytes).await.is_err() {
        break; // the client is gone
    }
}
answer.done()
```

- You can read and write at once, with `task::join`. Read from one place at a
  time.
- A `read` that's dropped before it's done loses nothing. The next one gets
  its bytes.
- A `write` that's dropped before it's done may leave some bytes out. Then,
  and if the handler returns anything but `done()`, the connection breaks
  off, so the client knows the answer isn't whole.
- `answer.write(&[]).await` waits until all you wrote has gone.
- `task::stream::any().await` is false when the request has no streams (no
  `stream_mb`, or it came by `call`). Its body is in the request then, and its
  answer is what the handler returns.

[`examples/files`](https://github.com/jtwebman/combd/tree/main/examples/files)
checks uploads and makes a download of any size.
[`examples/live`](https://github.com/jtwebman/combd/tree/main/examples/live)
keeps an answer open for everyone who's watching a page.

## `sql`

The durable object's own SQLite. Each request is one transaction.

```rust
let rows = sql::run("SELECT title FROM posts WHERE id = ?", &[json!(7)]); // Result<Vec<Vec<Value>>, String>
```

`run` takes one statement, with `?` for each parameter, and returns the
rows (`Vec<Vec<Value>>`) or the error. Only durable objects have storage.
See [Storage and durability](storage.md).

A blob goes in as `sql::blob(&bytes)` and comes back as a value
`sql::bytes` reads.

## `db`

A [shared SQL database](sql.md), which any process in its `callers` can query:

```rust
let rows = db::query("main", "SELECT name FROM users WHERE id = ?", &[json!(7)])?;
let both = db::batch("main", &[("DELETE FROM a", &[]), ("DELETE FROM b", &[])])?; // or neither
```

In an async handler, use `task::db`, with `.await`.

## `pg`

A statement on a pooled Postgres connection, with `$1`, `$2`... for
parameters:

```rust
let rows = pg::query("main", "SELECT body FROM posts WHERE author = $1", &[json!("ann")]);
```

`"main"` is the pool's name in the manifest, and this process must be in
its `callers`. An error starts with its SQLSTATE. Each statement is its
own transaction, and its connection isn't reset after it. See
[Postgres pools](postgres.md).

`pg::exec` does the same in Postgres's own bytes. It's exact for every type,
and its error names the constraint, the table, and the column:

```rust
let r = pg::exec("main", "INSERT INTO users (email) VALUES ($1) RETURNING id", &["ann@x.org".into()]);
match r {
    Ok(rows) => rows.get::<i64>(0, 0),
    Err(e) if e.constraint.as_deref() == Some("users_email_key") => Err("that email is taken".into()),
    Err(e) => Err(e.to_string()),
}
```

[Its types](postgres.md#postgress-own-bytes) are in the Postgres page.

Both hold up the cell until the answer is in. In an async handler, use
[`task::pg`](#async-handlers-task).

## `redis`

Commands to a [Redis pool](redis.md):

```rust
let hits = redis::cmd("INCR").arg("hits").send("cache")?.int();
```

In an async handler, `.wait("cache").await?`.

## `fetch`

An HTTP request to a host in the process's `fetch` list:

```rust
let page = Fetch::get("https://example.com/").send()?;
```

In an async handler, `.wait().await?`. A
[sidecar](fetch.md#sidecars) goes by name:
`Fetch::get("/rank").sidecar("recommender")`.

For bodies of any size, `.open()` gives you the answer
[as it comes](fetch.md#bodies-as-they-come), and `pipe_body` and
`pipe_answer` pass a body on without holding it. See
[HTTP requests to the outside](fetch.md).

## `alarm`

```rust
alarm::set(combd_sdk::now_ms() + 60_000);   // in a minute
alarm::get();                               // Some(ms), or None
alarm::clear();
```

One alarm per object, in ms since the epoch. It commits with the request,
and fires as an `ALARM` request.

## `tick_every`

```rust
combd_sdk::tick_every(50);   // a `TICK` request every 50 ms
combd_sdk::tick_every(0);    // stop
```

A durable object's beat, from 10 ms to 60 s, for things like a game loop.
It's in memory only: a crash or a move to another node stops it. Use an
alarm for work that must happen.

## `call` and `send`

```rust
let answer = combd_sdk::call(&json!({ "to": "player", "id": "ann", "path": "/stats" }));
// {"status": 200, "body": "..."} or {"error": "..."}

combd_sdk::send(&json!({ "to": "player", "id": "ann", "path": "/won", "body": "{}" }));
```

`call` waits for the answer. `send` doesn't, and goes out only if this
request succeeds. It returns `false` if too much is queued. The target
must list this process in its `callers`. The fields are in
[Processes](processes.md#calls-between-processes).

In an object, `send_durable` sends a message for certain, across crashes and
restarts ([how it works](processes.md#durable-sends)):

```rust
let id = combd_sdk::send_durable(&json!({
    "to": "mailer", "path": "/welcome", "body": user, "max_retries": 5,
}));                                     // None: 10,000 are waiting already
```

If it's given up on, the object gets an `UNSENT` request. In a worker that
receives one, `req.message_id()` is the same each time it comes: the object
it's from, and its number there.

## `env` and `now_ms`

```rust
let level = combd_sdk::env("LOG_LEVEL").unwrap_or("info".into());
let me = combd_sdk::env("COMBD_PROCESS");
let now = combd_sdk::now_ms();   // ms since the epoch
```

`env` reads the app's vars and secrets, and the host's `COMBD_ORG`,
`COMBD_APP`, `COMBD_PROCESS`, `COMBD_NODE`, and `COMBD_TIMEOUT_MS`. The clock is coarse on
purpose, to 1 ms.

`json!`, `Value`, and `to_json` come from `serde_json`.

## Async handlers: `task`

An `http` process can take many requests at once in one instance, and go on
with the others where one waits. Write the handler as an `async fn`, and use
`cell_async!` in place of `cell!`:

```rust
use combd_sdk::{cell_async, json, task, Request, Response};

async fn handle(_req: Request<'_>) -> Response {
    let (user, posts) = task::join(
        task::call(&json!({ "to": "user", "id": "ann", "method": "GET" })),
        task::pg::query("main", "SELECT body FROM posts WHERE author = $1", &[json!("ann")]),
    )
    .await;
    match posts {
        Ok(posts) => Response::json(200, &json!({ "user": user["body"], "posts": posts })),
        Err(e) => Response::text(500, &e),
    }
}

cell_async!(handle);
```

| | What it does |
|---|---|
| `task::sleep(ms).await` | Wait. |
| `task::call(&msg).await` | Ask another process, as `call`. |
| `task::send(&msg)` | Tell another process. It goes out now, whatever comes of the request after. |
| `task::db::query(db, q, params).await`, `task::db::batch(db, statements).await` | A shared database, as `db`. |
| `task::pg::query(pool, q, params).await` | A pooled statement, as `pg::query`. |
| `task::pg::exec(pool, q, params).await` | The same in Postgres's own bytes, as `pg::exec`. A session has it too. |
| `task::pg::describe(pool, q, types).await` | What a statement takes and gives: its parameters' types and its columns. It doesn't run. |
| `task::pg::open(pool).await` | A Postgres session: one connection, yours until it's dropped. |
| `task::join(a, b).await` | Both at once. |
| `task::join_all(list).await` | All of them at once, their results in order. |
| `task::spawn(work)` | Work beside the handler, which may go on after the answer. |

Nothing starts until it's awaited, joined, or spawned, as with any Rust
future: two `.await`s in a row are one after the other. The futures are
ordinary ones, so another crate's combinators work on them too.

A transaction is a session. Dropping one closes it, which rolls back what
isn't committed, so `?` is safe anywhere:

```rust
async fn pay(from: i64, to: i64) -> Result<(), String> {
    let mut pg = task::pg::open("main").await?;
    pg.query("BEGIN", &[]).await?;
    pg.query("UPDATE accounts SET n = n - 1 WHERE id = $1", &[json!(from)]).await?;
    pg.query("UPDATE accounts SET n = n + 1 WHERE id = $1", &[json!(to)]).await?;
    pg.query("COMMIT", &[]).await?;
    Ok(())
}
```

Work after the answer:

```rust
task::spawn(async move {
    task::call(&json!({ "to": "log", "id": "today", "path": "/add" })).await;
});
Response::text(200, "done")   // sent now
```

What to know:

- **Only waiting lets others run.** A long computation holds up every
  request on the instance. So do `pg::query` and `call` from outside
  `task`.
- **Use `task::send`, not `send`.** A message that's too big is an error
  there. The plain one takes the instance down.
- **A panic takes the instance**, and every request on it that isn't
  answered gets a `500`. Return errors. Keep what must not be lost before
  the answer, or in a durable object: work after it is best effort.
- **State is shared.** A `thread_local!` is every request's on that
  instance, and may change while you wait.
- A request gets 30 s to answer, or its process's `timeout_ms` if that's
  longer. Spawned work has 30 s more.
  After the answer it's kept only while something it asked for is on its
  way.
- A wait you drop, like the loser of a race with a `sleep`, is cancelled
  and holds nothing up. What was already asked of a database, a process, or
  another service may still happen there.
- A message over 1 MB is an error, and so is a statement over 10 MB with its
  values. So is more than 16 MB of them started in one go.

`cell_async!(worker, object)` takes a second, ordinary handler, for the
durable objects and WebSocket sessions in the same module.
[`examples/quotes`](https://github.com/jtwebman/combd/tree/main/examples/quotes)
is a small app that does.

### In a durable object

A durable object with
[`max_concurrent`](processes.md#many-requests-at-once) takes other requests
while one waits. Its handler is async too: `cell_async!(worker, async
object)`.

```rust
async fn object(req: Request<'_>) -> Response {
    // Committed before the call goes out.
    sql::run("INSERT INTO orders (id, state) VALUES (?, 'asked')", &[json!(req.body)]).unwrap();
    let r = task::call(&json!({ "to": "stock", "path": "/take", "body": req.body })).await;
    // Others ran meanwhile. This commits with the answer.
    let state = if r["status"] == 200 { "ok" } else { "none left" };
    sql::run("UPDATE orders SET state = ? WHERE id = ? AND state = 'asked'", &[json!(state), json!(req.body)]).unwrap();
    Response::text(200, state)
}

cell_async!(worker, async object);
```

`sql`, `alarm`, `send_durable`, `tick_every`, and `ws` are as in any object,
and commit or leave with the stretch they're in. Only what waits differs: use
those in `task`, and `.wait(..)` for `fetch` and `redis`.
The plain ones crash the request. `task::send` goes out once the stretch is
safe, and not at all if it crashes.

If the module has no worker, `cell_async!(object)` is enough. One function
can be both: `Request::kind` is `do` for an object's.

## WebSockets: `ws`

A durable object can hold many WebSockets, like a chat room. Its handler
gets what happens on them, one event at a time:

```rust
use combd_sdk::{cell, ws, Request, Response};

fn handle(req: Request) -> Response {
    match ws::event(&req) {
        Some(ws::Event::Open { path, .. }) if path == "/ws" => ws::accept(),
        Some(ws::Event::Open { .. }) => ws::refuse(404, "no such socket"),
        Some(ws::Event::Text { socket, text }) => {
            let _ = ws::broadcast(text, Some(socket));   // everyone but the sender
            ws::done()
        }
        Some(ws::Event::Binary { socket, bytes }) => {
            let _ = socket.send_binary(&bytes);
            ws::done()
        }
        Some(ws::Event::Close { .. }) => ws::done(),
        None => Response::text(404, "not found"),
    }
}

cell!(handle);
```

| | What it does |
|---|---|
| `ws::event(&req)` | The event this request is, or `None`. Read it once. |
| `ws::accept()`, `ws::refuse(status, why)` | The answer to `Open`. |
| `ws::done()` | The answer to the rest. |
| `socket.send(text)`, `socket.send_binary(bytes)` | Send to one. An error if it's gone, or too big. |
| `socket.close(code)` | Close it, with 1000, or 3000 to 4999. No `Close` event follows. |
| `ws::list()` | The object's open sockets. |
| `ws::broadcast(text, except)`, `ws::broadcast_binary` | Send to all of them, but one if you like. How many it went to. |

- What a request sends goes out only if it succeeds, once its writes are
  safe.
- A message is at most 1 MB, and a request sends at most 16 MB in all, each
  copy of a broadcast counted. A broadcast that runs out is
  `Err(TooBig)`, and those before it still get theirs, unless you panic.
- An object with open sockets still leaves memory when it's quiet. Keep
  what you know of a socket in SQLite, by its id (`socket.0`), not in a
  `static`. The id doesn't fit a JavaScript number, so send it as text.
- In `Open`, `list` has the new socket already. In `Close`, it doesn't have
  the old one.

A `ws` process gets the same events, with its one socket.
[`examples/chat`](https://github.com/jtwebman/combd/tree/main/examples/chat)
is a chat with a page, one object per room.
[`examples/channels`](https://github.com/jtwebman/combd/tree/main/examples/channels)
is for a channel too big for one object.

## Not in the SDK yet

These work at the host ABI level, covered in
[Other languages](languages.md#the-host-abi):

- Postgres sessions outside an async handler: `pg_open`, `pg_query` with a
  handle, `pg_close`
- `handle_batch`
- a `ws` process's `HIBERNATE` and `WAKE` state (`ws_msg`)
