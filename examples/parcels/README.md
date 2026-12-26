# parcels: axum and sqlx in a cell

Parcels, and the places they've been. The router is plain axum, and the
queries are plain sqlx. The same code runs in two ways:

- In a cell, by the line `combd_axum::serve!(app().await)` in `src/lib.rs`. Its
  database is the pool `main` in `combd.toml`.
- On your own machine, by `src/main.rs`, with a database of your own.

Start a Postgres, and name it in `combd.dev.toml`:

```toml
[secrets]
pg-url = "postgres://postgres:postgres@127.0.0.1:5432/postgres"
```

Then:

```sh
rustup target add wasm32-wasip1
cd examples/parcels
combd dev                                              # http://parcels.localhost:8080
curl http://parcels.localhost:8080/parcels --json '{"code": "a1", "goes_to": "Oslo", "stops": ["Bergen"]}'
curl http://parcels.localhost:8080/parcels/a1/stops -d 'Voss'
curl http://parcels.localhost:8080/parcels/a1
curl http://parcels.localhost:8080/stops.csv
```

Without combd:

```sh
DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres cargo run   # http://127.0.0.1:3000
```

`/stops.csv` is read from the database as it's sent, so it can be of any size.
When something fails halfway, the download breaks off.

[The docs](https://docs.combd.dev/axum.html) say what works in another way than
under `axum::serve`.
