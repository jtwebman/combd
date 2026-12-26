# reqwest in a cell

The real reqwest has two clients: one on hyper and tokio's sockets, and one
for browsers, which is all it has on wasm. A cell has neither. So this is a
library of ours with the same names, on combd's own `fetch`. How an app uses
it is in [the docs](https://docs.combd.dev/reqwest.html).

An app takes it through Cargo's `[patch.crates-io]`, so its own code and the
crates it uses keep `reqwest`. Outside a cell it's the real one, from its
repository.

| | |
|---|---|
| `src/cell` | The library, for a cell. |
| `suite` | reqwest code of every kind, and a server for it. |
| `check.sh` | Runs the suite on the real one, then in combd, and compares. |
| `differences.txt` | Where the two may differ. `<` is the real one's, `>` a cell's. |
| `own.txt` | What only a cell has: the `fetch` list, a private CA, objects. |

```sh
(cd ../../combd && cargo build --release)
./check.sh
```

It follows 0.12, whose API no longer changes. Its error texts and its rules
for redirects are the same as the real one's, except where the docs say.
