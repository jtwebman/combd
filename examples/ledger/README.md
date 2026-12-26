# ledger: Postgres in its own bytes

Accounts and what goes in and out of them. The amounts are `numeric`, and
they stay exact all the way: `pg::exec` passes Postgres's own bytes, and
`pg::Numeric` reads them. No float touches them, and no JSON.

When a statement breaks a rule of the database, the error names the rule. So
a second account with the same email is a 409, and an account that isn't
there is a 404, with no query to look first.

Start a Postgres, and name it in `combd.dev.toml`:

```toml
[secrets]
pg-url = "postgres://postgres:postgres@127.0.0.1:5432/postgres"
```

Then:

```sh
cd examples/ledger
combd dev                                              # http://ledger.localhost:8080
curl -X POST http://ledger.localhost:8080/api/setup
curl -X POST http://ledger.localhost:8080/api/accounts -d '{"email": "ann@example.com"}'
curl -X POST http://ledger.localhost:8080/api/accounts/1 -d '{"amount": "0.10"}'
curl -X POST http://ledger.localhost:8080/api/accounts/1 -d '{"amount": "0.20"}'
curl http://ledger.localhost:8080/api/accounts/1       # 0.30, not 0.30000000000000004
```

## A database with its own CA

`./tls.sh` makes a CA, and starts a Postgres in Docker with a certificate from
it. It prints a `combd.dev.toml` with the URL and the CA:

```sh
./tls.sh > combd.dev.toml
combd dev
```

Take `pg-ca` out of that file, and nothing connects. combd's log says
`UnknownIssuer`. `./tls.sh stop` removes the database.
