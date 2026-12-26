# orders

A small shop's backend in Rust, with axum and sqlx. Products with photos,
accounts, orders that are paid for at a payment provider, a live feed over a
WebSocket, and a job that expires what nobody paid for.

It doesn't use combd. It's written as such a backend usually is, on tokio,
with its own pool and its own threads. It's here to be moved onto combd, so
the number of lines that change is a true one.

You need Postgres. `sqlx` gives each test a database of its own on it.

```sh
createdb orders
export DATABASE_URL=postgres://localhost/orders
cargo test
cargo run      # on 127.0.0.1:3001
```
