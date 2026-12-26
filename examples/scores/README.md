# scores: the redis crate in a cell

The best scores of a game. The code is the `redis` crate's own: one shared
connection, a transaction, and a Lua script. Two lines in `Cargo.toml` put it
on a combd pool.

```sh
rustup target add wasm32-wasip1
cd examples/scores
docker run -d --rm -p 127.0.0.1:6380:6379 redis:7
printf '[secrets]\nredis-url = "redis://127.0.0.1:6380"\n' > combd.dev.toml
combd dev                                              # http://scores.localhost:8080
curl -X POST http://scores.localhost:8080/chess/ann/120
curl -X POST http://scores.localhost:8080/chess/bob/90
curl http://scores.localhost:8080/chess
```

A player may send 5 scores in 10 seconds. The sixth gets a 429.

[The docs](https://docs.combd.dev/redis-crate.html) say what works in another
way than with a connection of your own.
