//! Accounts, and what goes in and out of them.

use combd_sdk::pg::{self, Numeric, Timestamptz};
use combd_sdk::{cell, json, Request, Response};

const TABLES: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS ledger_accounts (id bigserial PRIMARY KEY, email text NOT NULL CONSTRAINT one_account_an_email UNIQUE)",
    "CREATE TABLE IF NOT EXISTS ledger_entries (account bigint NOT NULL CONSTRAINT an_account_that_exists REFERENCES ledger_accounts, amount numeric NOT NULL, at timestamptz NOT NULL DEFAULT now())",
];

fn web(req: Request) -> Response {
    answer(req).unwrap_or_else(|e| match e.constraint.as_deref() {
        Some("one_account_an_email") => Response::text(409, "that email has an account\n"),
        Some("an_account_that_exists") => Response::text(404, "no such account\n"),
        // (Not `e.detail`: it has values from the row.)
        _ => Response::text(500, &format!("{e}\n")),
    })
}

fn answer(req: Request) -> Result<Response, pg::Error> {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    let body = req.json();
    Ok(match (req.method, &path[1..]) {
        ("POST", ["setup"]) => {
            for t in TABLES {
                pg::exec("main", t, &[])?;
            }
            Response::text(200, "")
        }
        ("POST", ["accounts"]) => {
            let Some(email) = body["email"].as_str() else { return Ok(Response::text(400, "want an email\n")) };
            let r = pg::exec("main", "INSERT INTO ledger_accounts (email) VALUES ($1) RETURNING id", &[email.into()])?;
            Response::json(201, &json!({ "id": r.get::<i64>(0, 0).ok() }))
        }
        (method, ["accounts", id]) => {
            let Ok(id) = id.parse::<i64>() else { return Ok(Response::text(404, "no such account\n")) };
            if method == "POST" {
                let Some(amount) = body["amount"].as_str().and_then(Numeric::new) else { return Ok(Response::text(400, "want an amount, as text\n")) };
                pg::exec("main", "INSERT INTO ledger_entries (account, amount) VALUES ($1, $2)", &[id.into(), amount.into()])?;
            }
            let r = pg::exec("main", "SELECT coalesce(sum(amount), 0), max(at) FROM ledger_entries WHERE account = $1", &[id.into()])?;
            let last = r.get::<Option<Timestamptz>>(0, 1).ok().flatten();
            Response::json(200, &json!({ "balance": r.get::<Numeric>(0, 0).map(|n| n.to_string()).ok(), "last_ms": last.map(|t| t.0 / 1000) }))
        }
        _ => Response::text(404, "not found\n"),
    })
}

cell!(web);
