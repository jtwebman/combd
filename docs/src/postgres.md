# Postgres pools

Cells reach Postgres through a pool the host runs. A cell never holds a
socket or a password. The node keeps the connections, and the URL lives in
a secret. A cell waiting on the database is paused and costs no CPU.

## The manifest

A pool is a process of type `pool`, with `module = "combd:postgres"`:

```toml
[secrets]
PG_URL = { secret = "pg-url", type = "url" }

[vars]
POOL_MAX = { type = "int", min = 1, default = 8 }

[http.api]
module = "x"
routes = ["/api/*"]

[pool.main]
module = "combd:postgres"
url = "$PG_URL"
max = "$POOL_MAX"
callers = ["api"]
```

Code names the pool `main`. Only processes in the required
`callers` list may use it. A pool has no routes.

| Setting | Default | What it does |
|---|---|---|
| `url` | required | The database URL, of type `url`, usually `$SECRET`. Add `sslmode=require` for TLS. |
| `ca` | none | Who signs the server's certificate, if it isn't a public CA. See [TLS](#tls). |
| `max` | 8 (1 to 10000) | The most connections, for the whole fleet. |
| `wait_ms` | 5000 (1 to 600000) | At `max`, how long an ask waits in line before it fails. |
| `lease_ms` | 60000 (1 to 86400000) | The longest a session may hold a connection before it's taken back. |
| `idle_ms` | 60000 (0 to 86400000) | A connection free this long closes. |
| `session_idle_ms` | 60000 (1 to 86400000) | An object's session unused this long is released. |
| `statement_timeout_ms` | 5000 (1 to 3600000) | Every statement's timeout, lock waits included. |
| `connection.timeout_ms` | 5000 (1 to 600000) | How long to connect. |
| `connection.retries` | 3 (0 to 10) | Connect attempts after the first, with backoff. |
| `on_manager_loss` | `"finish"` | When the pool's manager changes, older connections `finish` their lease or `stop` now. |

## Pooled statements

A pooled statement runs on whichever connection is free, as its own
transaction. In Rust:

```rust
use combd_sdk::{json, pg, Response};

match pg::query("main", "SELECT id, body FROM posts WHERE author = $1", &[json!("ann")]) {
    Ok(rows) => Response::json(200, &json!(rows)),
    Err(e) => Response::text(500, &e),
}
```

Parameters are `$1`, `$2`, .... The answer is the same JSON as an
object's own SQLite, `{"rows": [[...]], "changes": n}`, or `{"error":
"...", "code": "<SQLSTATE>"}`. In Rust an error is the SQLSTATE, then the
message, like `23505 duplicate key value ...`.

An error from Postgres also has its `detail`, `hint`, `constraint`, `table`,
and `column`, each only when Postgres gives one. The detail often holds values
from the row, so log it and don't show it to your users.

A pooled statement's connection is not reset after it, as with
PgBouncer's transaction mode and the pools apps keep themselves, like
Postgrex, Rails, and Prisma. What a statement changes in the session, like
a `SET`, a session advisory lock, or a temp table, stays for whichever
statement uses that connection next. Undo it in the app, or use a session.

## Types in JSON

| Postgres | In JSON |
|---|---|
| `bool`, `int2`, `int4`, `int8`, `oid`, `float4`, `float8` | A boolean or a number |
| A float's `NaN` and `Infinity` | `"NaN"`, `"Infinity"`, `"-Infinity"` |
| `numeric` | Text, like `"12.50"` |
| `text`, `varchar`, `char`, `name`, `citext`, an enum | Text |
| `json`, `jsonb` | As it is, big numbers and all |
| `bytea` | `{"b64": "..."}` |
| `uuid` | Text |
| `date`, `time` | `"2026-12-25"`, `"19:23:00.123456"` |
| `timestamp`, `timestamptz` | `"2026-12-25T19:23:00.123456"`, and the same with a `Z` at the end, in UTC |
| `vector` | An array of numbers |
| An array | An array, with others inside it if it has more dimensions |
| A domain | As the type it is made from |

A parameter takes the same forms. Any other type goes in as text, so
`"1 day"` works for an `interval`. To read one, cast it to text.

An `int8` is exact in the answer. JavaScript's `JSON.parse` rounds a number
past 2^53, so cast it to text there. As a parameter it can be text.

## Postgres's own bytes

`pg::exec` skips JSON. Your values go to Postgres in its binary format, and
its rows come back the same way. The node passes them through and doesn't
read them. Every type works, and every value is exact.

```rust
use combd_sdk::pg::{self, Numeric};

let rows = pg::exec(
    "main",
    "SELECT id, price FROM items WHERE id = ANY($1)",
    &[vec![1i64, 2, 3].into()],
)?;
for r in 0..rows.len() {
    let id: i64 = rows.get(r, 0)?;
    let price: Option<Numeric> = rows.get(r, 1)?;
}
```

`exec` fails with a `pg::Error`, and `get` with a `String`. A function that
returns `Result<_, Box<dyn std::error::Error>>` takes both with `?`.

| Rust | Postgres |
|---|---|
| `bool`, `i16`, `i32`, `i64`, `f32`, `f64` | `bool`, `int2`, `int4`, `int8`, `float4`, `float8` |
| `&str`, `String` | `text` |
| `Vec<u8>`, `&[u8]` | `bytea` |
| `[u8; 16]` | `uuid` |
| `Value` | `jsonb` |
| `pg::Numeric` | `numeric`, as text |
| `pg::Timestamptz`, `pg::Timestamp` | The same, in microseconds since 1970 |
| `pg::Vector` | pgvector's `vector` |
| `Vec<T>` | An array of one dimension |
| `Option<T>` | One that may be `NULL` |

- A parameter's Rust type is its Postgres type. An `i32` works for an `int8`
  column, because Postgres is told that it's an `int4`.
- For an enum, use `pg::Param::untyped("happy")`. Postgres takes the type from
  the statement.
- A column reads as its own type or a wider one. An `int8` won't read as an
  `i32`. A text column, an enum, `json`, and `jsonb` read as text.
- For any other type, `rows.raw(row, column)` has the bytes, and
  `rows.columns` has each column's name, type number, and type name. A
  parameter can be bytes too: `pg::Param { oid, bytes }`.
- A type that has no binary format in Postgres gives an error. Cast it to
  text.
- The error is a `pg::Error`, with `code`, `message`, `detail`, `hint`,
  `constraint`, `table`, and `column`.

An answer holds 16 MB at most. One row of over 17 MB also closes the
connection, and a session on it ends. To read more, use a session's `pages`, which
gives about 1 MB at a time and has no limit:

```rust
let mut db = task::pg::open("main").await?;
let mut page = db.pages("SELECT id, body FROM posts", &[]).await?;
loop {
    for r in 0..page.len() {
        let id: i64 = page.get(r, 0)?;
    }
    if !page.more {
        break;
    }
    page = db.next().await?;
}
```

`open` fails with a `String` too, so the same return type works here.

A `SELECT` is read with a cursor, so nothing runs between two pages, and the
time you take over one doesn't count towards `statement_timeout_ms`. The
session still ends at `lease_ms`, 60 s by default, however far it got. Raise
that for a long export to a slow client. The database doesn't end a session
that waits in a transaction any sooner.

A statement that writes, or locks its rows with `FOR UPDATE`, has no cursor.
Its rows come up to 16 MB at a time, and past the first 16 MB your time does
count. If the session closes before the last of those, its connection closes
too.

A statement and its values are 10 MB at most. An app can have 64 MB of
requests over 16 KB on their way from one node, and one more gives an error.

This needs combd 0.2.1 on every node. On an older one the call gives an error
that says so, and the statement doesn't run.

## Sessions

A session leases one connection, so everything session-scoped
works on it: transactions over many statements, row locks, advisory locks,
`SET`. The host calls are `pg_open` for a handle, `pg_query` on it, and
`pg_close` ([Other languages](languages.md#the-host-abi)). In Rust, an
async handler has them as
[`task::pg::open`](rust-sdk.md#async-handlers-task). The SDK doesn't wrap
them for other handlers yet.

- An `http` request's sessions end with the request.
- A durable object's sessions last across its requests, until it closes
  them, it crashes, it leaves memory, or a session sits unused for
  `session_idle_ms`. A durable object can hold a transaction open across
  many messages.
- A WebSocket session (`ws`) can't open one. It uses pooled statements.
- An event cell uses `pg_open_async` and friends, or in Rust,
  `task::pg::open`.

When a session is closed, crashes, or passes `lease_ms`, its connection
is reset with a rollback, then what `DISCARD ALL` does. Every lock is
released. The holder's next call after `lease_ms` gets an error.

To hear `NOTIFY`, use a [source](sources.md), not a session with `LISTEN`.

## sqlx

Code written for [sqlx](https://github.com/launchbadge/sqlx) runs on a pool
with no change. See [sqlx](sqlx.md).

## How the pool behaves

- It starts a connection when it's asked and none is free, up to `max`.
- A pooled statement waits about 20 ms for a connection that's at work, then
  asks for one more. So quick statements share a few connections, and a slow
  one doesn't hold up the others while there's room under `max`.
- At `max`, an ask waits in line, and fails after `wait_ms`. A session
  waiting for a whole connection goes ahead of pooled statements.
- A connection free for `idle_ms` closes.
- "Too many clients" from the database makes an ask wait, not fail.

## One pool for the fleet

A pool is one for the whole fleet, not one per node. Run 1000 nodes
against a Postgres that takes 100 connections, set `max = 100`, and it
never sees more than 100.

- Every node takes part in every pool. One node is the pool's manager,
  which keeps the books. The catalog names it, and a new one takes over
  if its node goes quiet.
- A connection starts on the node of the cell that asked. At `max`, a
  free connection on the nearest node is leased instead, and its
  statements go over the wire.
- Once a second, each node tells the manager what its connections are
  doing, so a lost message can't leak one.
- When a node goes quiet for a lease (`COMBD_LEASE_MS`), the manager gives up
  on its connections, and others may take their place.
- When the manager changes, older connections finish their lease or stop,
  as `on_manager_loss` says. Until they're gone, the database may see more
  than `max` for a moment.

## Where a pool may connect

In a fleet, a pool's URL comes from a deploy, so a node checks where it
points. A database on a public or private network works with no setting.
A pool can't reach the node itself, at any of its addresses, a link-local
address, or a Unix socket. So an app can't log in
to a Postgres on the node that trusts local users, or probe the node's
own ports. The name is looked up once, and the connection goes to the
address that was checked.

For a Postgres on the same machine as the node, list it in
`COMBD_POOL_ALLOW`, like `127.0.0.1/32`.

On one node, with `combd dev` or `serve-apps`, the apps are your own, and
nothing else is checked.

No pool reaches a cloud's [metadata service](fetch.md#private-networks), on one
node or in a fleet, whatever is listed.

## TLS

With `sslmode=require` in the URL, a connection is TLS or nothing. The
server's certificate is checked against the public roots. libpq's
`require` doesn't check that. `verify-full` and `verify-ca` mean the same here.
Without one of them, connections are plain.

Leave out what another library adds to the URL, such as sqlx's
`statement-cache-capacity`. With an option it doesn't know, the pool doesn't
start, and the log says so.

### A private CA

Some databases have a certificate from a CA of their own, as Amazon RDS and
many companies' do. Give the pool that CA's certificate, in PEM:

```toml
[secrets]
PG_URL = { secret = "pg-url", type = "url" }
PG_CA = { secret = "pg-ca", type = "certificate" }

[pool.main]
module = "combd:postgres"
url = "$PG_URL"
ca = "$PG_CA"
callers = ["api"]
```

```sh
combd secret put acme/shop pg-ca https://node:8443 < ca.pem
```

- With a `ca`, a connection is always TLS, whatever the URL says.
- Only that CA is trusted, and only for this pool. The public roots aren't,
  and neither your other connections nor other apps trust it.
- The certificate must be for the host in the URL, and not past its end.
- The value can have more than one certificate, one after the other, up to
  16 KB. While you change CAs, put both. For RDS, use your region's bundle,
  since the one for all regions is too big.
- Update every node to 0.2.1 first. A node on 0.2.0 goes on with the app's
  version from before, without the `ca`. Nodes lend each other connections, so
  the others may get one of its connections, which no CA was checked for.
- With an optional secret (`"PG_CA?"`) that isn't set, the pool goes by the
  URL and the public roots. That's handy for `combd dev`.

There's no way to skip the check. If a connection fails, the node's log says
why, like `invalid peer certificate: UnknownIssuer`.

## Examples

[`examples/ledger`](https://github.com/jtwebman/combd/tree/main/examples/ledger)
keeps money in `numeric` with `pg::exec`, and answers by the constraint that
failed. It can also run on a database with a private CA.

[`examples/bookings`](https://github.com/jtwebman/combd/tree/main/examples/bookings)
uses sqlx, with migrations, a transaction, and a stream of rows.

[`examples/x`](https://github.com/jtwebman/combd/tree/main/examples/x) is
an X clone on Postgres: users, posts, follows, likes, a home timeline. It
has one `http` process and one pool.
