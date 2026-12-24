# Shared SQL databases

A database any process of the app can query by name. It's SQLite, on a
[durable object](storage.md) whose code combd ships, so it's stored, moved,
and backed up as any object is, with nothing else to run.

## The manifest

```toml
[http.api]
module = "shop"
routes = ["/api/*"]

[durable.main]
module = "combd:sql"
callers = ["api"]
```

`main` is the database's name. Only the processes in `callers` can query it,
and no route may lead to it. It takes a durable object's `timeout_ms`,
`mailbox`, and [placement](fleet.md#placement).

An app can have several databases, each under a name of its own. If the app
had a durable process of that name before, its objects are left as they were
and the database starts empty.

## Migrations

Its tables come from files in the app's folder:

```text
migrations/
└── main/
    ├── 0001_users.sql
    └── 0002_orders.sql
```

A file is `<number>_<name>.sql`, with any number of statements. They run in
the order of their numbers, each once. A database needs at least one.

**When they run.** A deploy first runs all of them on an empty database in
memory, for at most 10 seconds. If one fails, the deploy is refused. On the real database, the new
ones run just before the first query from the new version, in one transaction
with a note of which ran. So wherever the database is and however many nodes
the deploy reaches, each runs once, and no query of the new version comes
before them.

**If one fails there**, on the rows the database has, none of the new ones
happened. Every query gets an error that names the file, from the version
that has it, until you deploy a fix. It's tried again every 10 seconds.

- All the new ones together may take 1 second. They hold up that node's
  event loop meanwhile. Change a big table in steps, from the app.
- Don't change or remove a file that has run, and give a new one a higher
  number than any that has. Otherwise queries fail and say which file it is.
- Going back to an older version of the app undoes nothing. The old code runs
  on the new tables. There are no down migrations: write a new one.
- During a deploy, nodes on the old version still query the migrated
  database. Make changes it can live with: add a column in one deploy, and
  drop the old one in a later one.
- In that moment a query can also get "the database's node doesn't have this
  version of the app yet". Nothing was done. Try again.

## In Rust

```rust
use combd_sdk::{db, json, sql};

let rows = db::query("main", "SELECT id, name FROM users WHERE id = ?", &[json!(7)])?;

// Both, or neither:
db::batch("main", &[
    ("UPDATE accounts SET cents = cents - ? WHERE id = ?", &[json!(500), json!(1)]),
    ("UPDATE accounts SET cents = cents + ? WHERE id = ?", &[json!(500), json!(2)]),
])?;
```

A batch is one transaction: if a statement fails, none of them happened, and
the error says which it was. A transaction can't stay open between requests,
so put what depends on a row in the SQL itself.

In an [async handler](rust-sdk.md#async-handlers-task), use
`task::db::query(...).await` and `task::db::batch(...).await`.

An error's `sent` says whether the statements may have run anyway, as when
the answer timed out. When it's `false`, nothing was done.

From [another language](languages.md), `call` it: `{"to": "main", "body":
"{\"batch\": [{\"q\": \"SELECT ?\", \"p\": [1]}]}"}`. The answer's body is
`{"results": [{"rows": [[1]], "changes": 0}]}`, or `{"error", "sent": false}`.

## Values

| SQLite | In a row or a parameter |
|---|---|
| `NULL` | `null` |
| integer | a whole number, all 64 bits. One past 9223372036854775807 is refused. |
| real | a number. An infinity comes back as `null`. |
| text | a string |
| blob | `{"b64": "..."}`: `sql::blob(&bytes)` makes one, and `sql::bytes(&value)` reads it |

`true` and `false` are kept as 1 and 0.

## What it costs

A database is one object. Its queries run one at a time, reads too, on the
node that has it, and from another node each is a trip there and back. So it
writes as fast as one object does, and more nodes don't make it faster.
Batch what belongs together. For data that splits by user or by room, an
object for each has no such limit, and for more than one object can do,
there are [Postgres pools](postgres.md).

## Limits

- A request: 1 MB and 1000 statements, and 1 second in all.
- A statement: 100 ms.
- An answer: 4 MB, for all of a batch's rows together.
- A value: 2 MB. A database: 1 GB.
- An app's migrations for one database: 1 MB together.
- No `PRAGMA`, `ATTACH`, `BEGIN`, or virtual tables, as in
  [any object's SQL](storage.md#sql-from-a-cell). Tables named `_combd...`
  are combd's own.
