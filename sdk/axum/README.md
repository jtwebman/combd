# axum in a cell

`combd-axum` calls an axum `Router` with each request a cell gets, and sends
what it answers. How an app uses it is in
[the docs](https://docs.combd.dev/axum.html).

`tokio` stands in for the real one, through Cargo's `[patch.crates-io]`. axum's
default features need tokio's network, which doesn't build for a cell. No line
of axum or tokio is copied or changed.

- On your own machine it's the real tokio, all of it, passed on.
- In a cell, `sync`, the `io` traits, and the macros are the real ones. Tasks
  and time are combd's (`src/task.rs`, `src/time.rs`). The network is only its
  types.

It takes the real tokio from GitHub by its tag, since a patch hides the one on
crates.io. For a new version, change the tag in `tokio/Cargo.toml`.

`suite` is a router with something of every kind, and a client on a plain
socket. `check.sh` serves the router with `axum::serve` and in combd, twice,
with streams and with whole bodies. It asks each the same things, and compares
the answers. They may differ only where `differences.txt` says. A line there
with `<` is axum's own, and one with `>` is a cell's.

```sh
(cd ../../combd && cargo build --release)
./check.sh
```
