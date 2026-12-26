# sqlx in a cell

sqlx has no idea it's in one. These three crates stand in for crates under it,
through Cargo's `[patch.crates-io]`. No line of sqlx is copied or changed. How
an app uses them is in [the docs](https://docs.combd.dev/sqlx.html).

| | |
|---|---|
| `async-io` | The socket. In a cell it's a small Postgres server (`src/server.rs`). It reads what sqlx's driver writes, runs it on a combd pool, and answers as Postgres would. |
| `async-std` | Tasks, timers, and time limits, on `combd_sdk::task`. |
| `home` | One function, for `~/.pgpass`. The real crate doesn't build for a cell. |

Each has only what sqlx 0.8 calls. They also build for your own machine, with
real sockets that block, because sqlx's macros connect to a database while an
app compiles.

`suite` is sqlx code of every kind. `check.sh` runs it on real sqlx with a real
connection, then in combd, on the same Postgres, and compares what each case
gave. The two may differ only where `differences.txt` says. A line there with
`<` is real sqlx's, and one with `>` is a cell's.

```sh
export COMBD_PG_TEST=postgres://postgres:postgres@127.0.0.1:5432/postgres
./check.sh
```

For a new version of sqlx, run it again. If sqlx calls something new in the
crates below it, the build says what.
