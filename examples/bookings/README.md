# bookings: sqlx in a cell

Rooms, booked a day at a time. The code is sqlx's own: `migrate!`,
`query_as`, an enum, a transaction, and `fetch`. It runs on a combd pool, and
only the URL says so: `postgres://main` is the pool `main` in `combd.toml`.

When two people want the same room on the same day, the database decides. The
second one's transaction fails on the constraint `one_a_day`, and that's a
409. The guest it added goes too.

Start a Postgres, and name it in `combd.dev.toml`:

```toml
[secrets]
pg-url = "postgres://postgres:postgres@127.0.0.1:5432/postgres"
```

Then:

```sh
rustup target add wasm32-wasip1
cd examples/bookings
combd dev                                              # http://bookings.localhost:8080
curl -X POST http://bookings.localhost:8080/api/bookings -d '{"room": "attic", "day": "2027-01-01", "guest": "ann"}'
curl -X POST http://bookings.localhost:8080/api/bookings -d '{"room": "attic", "day": "2027-01-01", "guest": "bob"}'
curl http://bookings.localhost:8080/api/bookings
curl http://bookings.localhost:8080/api/guests
```

[The docs](https://docs.combd.dev/sqlx.html) say what works in another way
than on a connection of your own.
