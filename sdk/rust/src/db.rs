//! A shared database (`[durable.<name>]` with `module = "combd:sql"`, and
//! this process among its `callers`): one SQLite database for the whole app,
//! its tables made by the files in `migrations/<name>/`.
//!
//! ```ignore
//! use combd_sdk::{db, json};
//!
//! let rows = db::query("main", "SELECT id, name FROM users WHERE id = ?", &[json!(7)])?;
//!
//! // Both, or neither:
//! db::batch("main", &[
//!     ("UPDATE accounts SET cents = cents - ? WHERE id = ?", &[json!(500), json!(1)]),
//!     ("UPDATE accounts SET cents = cents + ? WHERE id = ?", &[json!(500), json!(2)]),
//! ])?;
//! ```
//!
//! In a `cell_async!` handler, use [`crate::task::db`]: other requests run
//! while one waits. Bytes go in as [`crate::sql::blob`], and come out through
//! [`crate::sql::bytes`].

pub use crate::redis::Error;
use crate::{json, to_json, Value};

pub type Rows = Vec<Vec<Value>>;

/// One statement, `?` for each of `params`; the rows it returns.
#[cfg(target_arch = "wasm32")]
pub fn query(db: &str, q: &str, params: &[Value]) -> Result<Rows, Error> {
    Ok(batch(db, &[(q, params)])?.remove(0))
}

/// Several, in one transaction: if one fails, none of them happened. Each
/// one's rows, in order.
#[cfg(target_arch = "wasm32")]
pub fn batch(db: &str, all: &[(&str, &[Value])]) -> Result<Vec<Rows>, Error> {
    read(&crate::call(&ask(db, all)?), all.len())
}

pub(crate) fn ask(db: &str, all: &[(&str, &[Value])]) -> Result<Value, Error> {
    let batch: Vec<Value> = all.iter().map(|(q, p)| json!({ "q": q, "p": p })).collect();
    let msg = json!({ "to": db, "body": to_json(&json!({ "batch": batch })) });
    // The host's own limit. Over it, it would crash the cell.
    if to_json(&msg).len() > 1 << 20 {
        return Err(Error { message: "too large: what one request asks of a database is at most 1 MB".into(), sent: false });
    }
    Ok(msg)
}

/// What the database said, or why it said nothing.
pub(crate) fn read(answer: &Value, n: usize) -> Result<Vec<Rows>, Error> {
    let mut v: Value = answer["body"].as_str().and_then(|b| serde_json::from_str(b).ok()).unwrap_or(Value::Null);
    let rows = |r: &mut Value| Some(serde_json::from_value(r.get_mut("rows")?.take()).ok()?);
    if let (Some(200), Some(all)) = (answer["status"].as_u64(), v["results"].as_array_mut()) {
        let all: Vec<Rows> = all.iter_mut().filter_map(rows).collect();
        if all.len() == n {
            return Ok(all);
        }
    }
    let message = v["error"].as_str().or(answer["error"].as_str()).unwrap_or("no answer").to_string();
    // Not told whether it was done, as when the time ran out: it may be.
    let sent = v["sent"].as_bool().unwrap_or(!message.starts_with("denied"));
    Err(Error { message, sent })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_and_answers() {
        let m = ask("main", &[("SELECT ?", &[json!("a\"b"), crate::sql::blob(b"\xff\0")]), ("SELECT 1", &[])]).unwrap();
        assert_eq!(m["to"], "main");
        let body: Value = serde_json::from_str(m["body"].as_str().unwrap()).unwrap();
        assert_eq!(body, json!({ "batch": [{ "q": "SELECT ?", "p": ["a\"b", { "b64": "/wA=" }] }, { "q": "SELECT 1", "p": [] }] }));
        // (Quotes double on the way: it's the message's size that counts.)
        assert!(!ask("main", &[(&"\"".repeat(400_000), &[])]).unwrap_err().sent);
        let ok = json!({ "status": 200, "body": r#"{"results":[{"changes":0,"rows":[[1,null]]},{"changes":1,"rows":[]}]}"# });
        assert_eq!(read(&ok, 2), Ok(vec![vec![vec![json!(1), json!(null)]], vec![]]));
        assert!(read(&ok, 1).unwrap_err().sent);
        for (answer, message, sent) in [
            (json!({ "status": 400, "body": r#"{"error":"no such table: t","sent":false}"# }), "no such table: t", false),
            (json!({ "error": "denied: a may not call main" }), "denied: a may not call main", false),
            (json!({ "error": "timeout" }), "timeout", true),
            (json!({ "status": 500, "body": r#"{"error":"storage"}"# }), "storage", true),
            (Value::Null, "no answer", true),
        ] {
            assert_eq!(read(&answer, 1), Err(Error { message: message.into(), sent }));
        }
        assert_eq!(crate::sql::bytes(&crate::sql::blob(&[0, 255])), Some(vec![0, 255]));
        assert_eq!(crate::sql::bytes(&json!("text")), None);
    }
}
