# redis in a cell

The real `redis` crate opens a socket and has a task that reads from it for as
long as the connection lives. A cell has no sockets, and its tasks end with
their request. So here a `Client` and its connections are ours, on a combd
pool, and all the rest is the real crate: commands, pipelines, scripts, types,
and how answers and errors are read. How an app uses it is in
[the docs](https://docs.combd.dev/redis-crate.html).

An app takes it through Cargo's `[patch.crates-io]`, with combd's `tokio`
(`../axum/tokio`), so its own code and the crates it uses keep `redis`.
Outside a cell it's all of the real one, from its repository.

| | |
|---|---|
| `src/pool.rs` | A client and its connections, on a pool. |
| `cell` | The real crate, with the features a cell has a use for. |
| `suite` | redis code of every kind. |
| `check.sh` | Runs the suite on the real one, then in combd, and compares. |
| `differences.txt` | Where the two may differ. `<` is the real one's, `>` a cell's. |

```sh
(cd ../../combd && cargo build --release)
COMBD_REDIS_TEST=redis://127.0.0.1:6379 ./check.sh
```

Its keys begin with `combd-suite:`, and it removes them.

It's for redis 1.x. To take a new version, change the tag in `Cargo.toml` and
`cell/Cargo.toml`, and run the check.
