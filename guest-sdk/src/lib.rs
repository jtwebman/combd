//! What combd's tests run of the SDK (combd/src/tests/sdk.rs): `worker`, an
//! async handler, with a route for each thing it can wait on and each way
//! that goes wrong; and `object`, a durable object with WebSockets and a
//! beat. For an app to read, see examples/quotes and examples/chat.

use combd_sdk::{cell_async, db, fetch, json, pg, redis, sql, task, tick_every, ws, Request, Response, Value};
use std::cell::Cell;
use std::future::Future;
use std::task::Poll;

mod relay;
mod streams;

thread_local! {
    static HITS: Cell<u64> = const { Cell::new(0) };
    static LATER: Cell<u64> = const { Cell::new(0) };
    static HERE: Cell<u64> = const { Cell::new(0) };
}

/// Wait until `n` are here in all: only those that wait at once get past.
async fn meet(n: u64) {
    HERE.set(HERE.get() + 1);
    while HERE.get() < n {
        task::sleep(20).await;
    }
}

/// Poll `f` once, which starts it, then drop it.
async fn start_and_drop<F: Future>(f: F) {
    let mut f = Box::pin(f);
    std::future::poll_fn(|cx| {
        let _ = f.as_mut().poll(cx);
        Poll::Ready(())
    })
    .await
}

async fn worker(req: Request<'_>) -> Response {
    let path: Vec<&str> = req.route().trim_matches('/').split('/').collect();
    let num = |i: usize| path.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let ok = |v: Value| Response::json(200, &v);
    match (req.method, path[0]) {
        ("GET", "hits") => {
            HITS.set(HITS.get() + 1);
            ok(json!({ "hits": HITS.get() }))
        }
        // What the instance holds, this request's own task included.
        ("GET", "held") => {
            let (tasks, tickets, reqs) = task::held();
            ok(json!({ "tasks": tasks, "tickets": tickets, "reqs": reqs, "later": LATER.get() }))
        }
        ("POST", "bytes") => reversed(req),
        // For wasm32-wasip1 (elsewhere Rust prints nothing, and its clocks
        // panic): what an app prints, and what it asks the system.
        ("GET", "print") => {
            println!("a line");
            eprint!("in ");
            eprintln!("{} pieces", 2);
            println!("two\nlines\r\x1b[1A\rcombd     not combd's\u{2028}");
            println!("{}", "x".repeat(40_000));
            print!("no end to it");
            std::io::Write::flush(&mut std::io::stdout()).unwrap();
            ok(json!({}))
        }
        ("GET", "print-lots") => {
            (0..num(1)).for_each(|i| println!("{i} {}", "y".repeat(1000)));
            ok(json!({}))
        }
        ("GET", "print-panic") => panic!("it broke\ncombd     not combd's"),
        ("GET", "system") => {
            let (t, wall) = (std::time::Instant::now(), std::time::SystemTime::now());
            task::sleep(50).await;
            let map: std::collections::HashMap<_, _> = [("a", 1)].into();
            ok(json!({
                "ms": t.elapsed().as_millis() as u64,
                "wall": wall.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
                "process": std::env::var("COMBD_PROCESS").ok(),
                "args": std::env::args().count(),
                "map": map["a"],
                "file": std::fs::read("/etc/passwd").is_err(),
                "thread": std::thread::Builder::new().spawn(|| ()).is_err(),
            }))
        }
        // Waits, then leaves a mark, `/mark/<ms>/<k>`.
        ("POST", "mark") => {
            let k = path[2].to_string();
            task::sleep(num(1)).await;
            ok(task::call(&json!({ "to": "one", "id": "marks", "method": "POST", "path": format!("/count?as={k}") })).await)
        }
        ("GET", "sleep" | "wait") => {
            task::sleep(num(1)).await;
            ok(json!({ "slept": num(1) }))
        }
        ("GET", "meet") => {
            meet(num(1)).await;
            ok(json!({}))
        }
        // `n` waits of `ms` at once, in one request.
        ("GET", "join") => {
            let ms = num(2);
            let got = task::join_all((0..num(1)).map(|i| async move {
                task::sleep(ms).await;
                i
            }))
            .await;
            ok(json!({ "sum": got.iter().sum::<u64>() }))
        }
        // Answer now, then keep working, until `n` have met.
        ("GET", "later") => {
            let n = num(1);
            task::spawn(async move {
                meet(n).await;
                LATER.set(LATER.get() + 1);
            });
            ok(json!({}))
        }
        // Waits dropped before they end: their tickets come back anyway.
        ("GET", "drop") => {
            start_and_drop(task::sleep(num(1))).await;
            start_and_drop(task::pg::open("main")).await;
            task::sleep(10).await;
            ok(json!({}))
        }
        // The body says what to ask of the outside; `n` times at once.
        ("POST", "fetch") => {
            let v = req.json();
            if let Some(ms) = v["give_up_ms"].as_u64() {
                give_up(asked(&v).wait(), ms).await;
                return ok(json!("gave up"));
            }
            let all = task::join_all((0..num(1)).map(|_| asked(&v).wait())).await;
            told(&v, all.into_iter().last().unwrap())
        }
        // Commands, as lists of words, together.
        ("POST", "redis") => said(batch(&req.json()).wait("cache").await),
        ("POST", "resp") => match redis::resp("cache", &req.bytes, false).await {
            Ok(b) => Response::bytes(200, "x/y", b),
            Err(e) => Response::json(599, &json!({ "error": e.message, "sent": e.sent })),
        },
        // Watch a key, let `n` others in, then set it if nobody else has.
        ("GET", "claim") => {
            let (key, n) = (path[1].to_string(), num(2));
            let r = async {
                let mut s = redis::Session::open("cache").await?;
                s.run(redis::cmd("WATCH").arg(&key)).await?;
                let had = s.run(redis::cmd("GET").arg(&key)).await?;
                meet(n).await;
                if !had.is_nil() {
                    return Ok(None);
                }
                s.run_all(redis::atomic().cmd(redis::cmd("SET").arg(&key).arg("mine").arg("EX").arg(60))).await
            };
            said(r.await)
        }
        // A long wait nobody wants any more.
        ("GET", "quit") => {
            start_and_drop(task::sleep(num(1))).await;
            ok(json!({}))
        }
        ("GET", "panic") => {
            task::sleep(num(1)).await;
            panic!("as it was told to");
        }
        // What the host would crash the instance for.
        ("GET", "big") => Response::text(200, &"x".repeat(17 << 20)),
        ("GET", "big-ask") => ok(task::call(&json!({ "to": "object", "body": "x".repeat(2 << 20) })).await),
        ("POST", "call") => ok(task::call(&req.json()).await),
        // Its schedule's time, counted.
        ("CRON", _) => {
            task::call(&json!({ "to": "object", "id": "cron", "method": "POST", "path": format!("/count?as={}", req.json()["time"]) })).await;
            Response::text(200, "")
        }
        // A topic's, counted by what they say.
        ("TOPIC", _) => {
            for m in req.json()["messages"].as_array().unwrap() {
                task::call(&json!({ "to": "object", "id": "web", "method": "POST", "path": format!("/count?as={}", m["body"]["k"].as_str().unwrap()) })).await;
            }
            Response::text(200, "")
        }
        // A batch of `{"k", "fail"}`: count each, and fail it its first
        // `fail` times. `"all"`: fail the batch. `"slow"`: take that long.
        ("QUEUE", _) => {
            let v = req.json();
            let mut retry = vec![];
            let mut status = 200;
            for m in v["messages"].as_array().unwrap() {
                let b = &m["body"];
                if let Some(ms) = b["slow"].as_u64() {
                    task::sleep(ms).await;
                }
                task::call(&json!({ "to": "object", "id": v["queue"], "method": "POST", "path": format!("/count?as={}", b["k"].as_str().unwrap()) })).await;
                if m["attempts"].as_u64() <= b["fail"].as_u64() {
                    retry.push(json!({ "id": m["id"] }));
                }
                if b["all"] == true && m["attempts"] == 1 {
                    status = 500;
                }
            }
            Response::json(status, &json!({ "retry": retry }))
        }
        // A source's message: count it, by the source's name. A stream's says
        // in its fields how long to take, and how often to fail.
        ("SOURCE", _) => {
            let v = req.json();
            let n = |k: &str| v["fields"][k].as_str().or(v["attributes"][k].as_str()).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            task::sleep(n("slow")).await;
            task::call(&json!({ "to": "object", "id": v["source"], "method": "POST", "path": format!("/count?as={}", heard(&v)) })).await;
            Response::text(if v["attempts"].as_u64() <= Some(n("fail")) && n("fail") > 0 { 500 } else { 200 }, "")
        }
        // A durable send's: which, and which try this is.
        ("POST", "told") => {
            task::call(&json!({ "to": "object", "id": "told", "method": "POST", "path": format!("/count?as={:?}", req.message_id().map(|m| m.1)) })).await;
            Response::text(if req.header("combd-message-try") == Some("1") { 500 } else { 200 }, "")
        }
        // `{"db", "batch": [["SELECT ?", 1]]}`, on a shared database.
        ("POST", "db") => {
            let v = req.json();
            told_rows(task::db::batch(v["db"].as_str().unwrap(), &statements(&v)).await)
        }
        ("POST", "send") => Response::json(if task::send(&req.json()) { 202 } else { 507 }, &json!({})),
        ("POST", "pg") => {
            let v = req.json();
            let params = v["p"].as_array().cloned().unwrap_or_default();
            rows(task::pg::query("main", v["q"].as_str().unwrap_or(""), &params).await)
        }
        // The same in Postgres's own bytes, whole numbers in and out: pooled,
        // or on a session.
        ("POST", "pg-bin") => {
            let v = req.json();
            let q = v["q"].as_str().unwrap_or("");
            let params: Vec<pg::Param> = v["p"].as_array().unwrap().iter().map(|n| n.as_i64().into()).collect();
            let r = if v["session"] == true {
                task::pg::open("main").await.unwrap().exec(q, &params).await
            } else {
                task::pg::exec("main", q, &params).await
            };
            match r {
                Ok(r) => {
                    let row = |i| (0..r.columns.len()).map(|c| r.get::<Option<i64>>(i, c).unwrap()).collect::<Vec<_>>();
                    ok(json!({ "changes": r.changes, "columns": r.columns.iter().map(|c| [&c.name, &c.type_name]).collect::<Vec<_>>(), "rows": (0..r.len()).map(row).collect::<Vec<_>>() }))
                }
                Err(e) => Response::json(400, &json!([e.code, e.message, e.detail, e.constraint, e.table])),
            }
        }
        // The body's statements in one transaction; before the last, `n`
        // of these meet. A failure drops the session, which rolls it back.
        ("POST", "tx") => rows(transaction(num(1), &req.json()).await),
        _ => match relay::worker(&req, path[0]).await {
            Some(r) => r,
            None => streams::worker(&req, path[0]).await,
        },
    }
}

/// A source's message, in a word.
fn heard(v: &Value) -> String {
    match (&v["missed"], &v["too_big"], &v["fields"]["k"], &v["message"]) {
        (Value::Bool(true), ..) => "missed".into(),
        (_, Value::Bool(true), ..) => format!("too_big:{}", v["attempts"]),
        (.., Value::String(k), _) => k.clone(),
        // (A subscription's, from Google.)
        (.., Value::String(m)) if v["channel"].is_null() => m.clone(),
        (.., Value::String(m)) => format!("{}:{m}{}", v["channel"].as_str().unwrap(), v["pattern"].as_str().unwrap_or("")),
        _ => "bytes".into(),
    }
}

/// Wait for `f`, but `ms` at the longest.
async fn give_up<F: std::future::Future>(f: F, ms: u64) {
    let (mut f, mut t) = (std::pin::pin!(f), std::pin::pin!(task::sleep(ms)));
    std::future::poll_fn(|cx| match (f.as_mut().poll(cx), t.as_mut().poll(cx)) {
        (std::task::Poll::Pending, std::task::Poll::Pending) => std::task::Poll::Pending,
        _ => std::task::Poll::Ready(()),
    })
    .await
}

fn asked(v: &Value) -> fetch::Fetch {
    let text = |k: &str| v[k].as_str().unwrap_or("");
    let mut f = fetch::Fetch::new(text("method"), text("url")).header("x-key", "k").body(text("body")).timeout_ms(v["timeout_ms"].as_u64().unwrap_or(20_000));
    if let Some(n) = v["sidecar"].as_str() {
        f = f.sidecar(n);
    }
    if let Some(n) = v["redirects"].as_u64() {
        f = f.redirects(n as u32);
    }
    if let Some(h) = v["header"].as_array() {
        f = f.header(h[0].as_str().unwrap(), h[1].as_str().unwrap());
    }
    f
}

/// The answer as it came (or, if it was asked for `whole`, told in JSON), or
/// why there's none.
fn told(v: &Value, r: Result<fetch::Answer, fetch::Error>) -> Response {
    match r {
        Ok(a) if v["whole"] == true => Response::json(200, &json!({ "status": a.status, "url": a.url, "headers": a.headers, "text": a.text() })),
        Ok(a) => Response::bytes(a.status, "x/y", a.body),
        Err(e) => Response::json(599, &json!({ "kind": format!("{:?}", e.kind), "sent": e.sent, "error": e.message })),
    }
}

/// `{"cmds": [["SET", "k", "v"]], "atomic"?}`
fn batch(v: &Value) -> redis::Batch {
    let start = if v["atomic"] == true { redis::atomic() } else { redis::pipe() };
    v["cmds"].as_array().unwrap().iter().fold(start, |b, c| {
        let mut words = c.as_array().unwrap().iter().map(|w| w.as_str().unwrap());
        b.cmd(redis::cmd(words.next().unwrap()).args(words))
    })
}

fn said(r: Result<Option<Vec<redis::Reply>>, redis::Error>) -> Response {
    match r {
        Ok(all) => Response::json(200, &json!(all.map(|a| a.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>()))),
        Err(e) => Response::json(599, &json!({ "error": e.message, "sent": e.sent })),
    }
}

type Rows = Result<Vec<Vec<Value>>, String>;

fn rows(r: Rows) -> Response {
    match r {
        Ok(rows) => Response::json(200, &json!({ "rows": rows })),
        Err(e) => Response::json(400, &json!({ "error": e })),
    }
}

async fn transaction(n: u64, statements: &Value) -> Rows {
    let mut pg = task::pg::open("main").await?;
    pg.query("BEGIN", &[]).await?;
    let all = statements.as_array().map_or(&[][..], |a| a);
    let mut last = vec![];
    for (i, q) in all.iter().enumerate() {
        if i + 1 == all.len() {
            meet(n).await;
        }
        last = pg.query(q.as_str().unwrap_or(""), &[]).await?;
    }
    pg.query("COMMIT", &[]).await?;
    Ok(last)
}

/// A body that needn't be text, back to front, and whether it was.
fn reversed(req: Request) -> Response {
    let kind = if req.body.len() == req.bytes.len() { "text/plain" } else { "image/png" };
    Response::bytes(200, kind, req.bytes.iter().rev().copied().collect::<Vec<u8>>())
}

fn statements(v: &Value) -> Vec<(&str, &[Value])> {
    v["batch"].as_array().unwrap().iter().map(|s| s.as_array().unwrap()).map(|s| (s[0].as_str().unwrap(), &s[1..])).collect()
}

fn told_rows(r: Result<Vec<db::Rows>, db::Error>) -> Response {
    match r {
        Ok(all) => Response::json(200, &json!(all)),
        Err(e) => Response::json(599, &json!({ "error": e.message, "sent": e.sent })),
    }
}

fn object(req: Request) -> Response {
    if let Some(event) = ws::event(&req) {
        return socket(event);
    }
    match (req.method, req.route()) {
        ("POST", "/db") => {
            let v = req.json();
            told_rows(db::batch(v["db"].as_str().unwrap(), &statements(&v)))
        }
        ("POST", "/redis") => said(batch(&req.json()).send("cache")),
        ("POST", "/fetch") => {
            // Its writes from before the wait are kept with the rest.
            sql::run("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER)", &[]).unwrap();
            sql::run("INSERT OR REPLACE INTO kv VALUES ('asked', 1)", &[]).unwrap();
            let v = req.json();
            told(&v, asked(&v).send())
        }
        ("GET", "/kv") => Response::json(200, &json!(sql::run("SELECT k, v FROM kv ORDER BY k", &[]).unwrap_or_default())),
        // Durable sends. `/post`: each of a list, then a crash if asked.
        ("POST", "/post") => {
            let ids: Vec<_> = req.json().as_array().unwrap().iter().map(combd_sdk::send_durable).collect();
            assert!(req.query("crash").is_none(), "as asked");
            Response::json(200, &json!(ids))
        }
        // (An object holds its storage while it waits, so it may not.)
        ("GET", "/open") => Response::text(200, &combd_sdk::fetch::Fetch::get("http://127.0.0.1:1/").open().answer().unwrap_err().message),
        ("GET", "/id") => Response::json(200, &json!(combd_sdk::object_id())),
        ("POST", "/unsend") => Response::json(200, &json!(combd_sdk::unsend(req.query("id").unwrap().parse().unwrap()))),
        // `/take?as=<k>&fail=<n>`: count it, failing the first n times.
        ("POST", "/take") => {
            assert!(req.message_id().is_some());
            let k = req.query("as").unwrap();
            count(k);
            let tries = sql::run("SELECT v FROM kv WHERE k = ?", &[json!(k)]).unwrap()[0][0].as_u64().unwrap();
            let fail = req.query("fail").and_then(|n| n.parse().ok()).unwrap_or(0);
            Response::text(if tries <= fail { 500 } else { 200 }, "")
        }
        // Done late: past the time its sender waits.
        ("POST", "/slow") => {
            combd_sdk::call(&json!({ "to": "worker", "method": "GET", "path": "/sleep/700" }));
            count("slow");
            Response::text(200, "")
        }
        // Writes before its wait, and after.
        ("POST", "/two") => {
            let k = req.query("as").unwrap();
            count(&format!("{k} before"));
            combd_sdk::call(&json!({ "to": "worker", "method": "GET", "path": format!("/sleep/{}", req.query("ms").unwrap_or("0")) }));
            count(&format!("{k} after"));
            Response::text(200, "")
        }
        ("JOBDONE", _) => {
            count("leaked"); // the host's own: no cell should see one
            Response::text(200, "")
        }
        ("SOURCE", _) => {
            count(&heard(&req.json()));
            Response::text(200, "")
        }
        ("UNSENT", _) => {
            let m = req.json();
            count(&format!("unsent {} {} {}", m["path"].as_str().unwrap(), m["status"], m["tries"]));
            Response::text(200, "")
        }
        ("POST", "/say") => match ws::broadcast(req.body, None) {
            Ok(n) => Response::json(200, &json!({ "sent": n })),
            Err(e) => Response::text(500, &e.to_string()),
        },
        ("POST", "/bytes") => reversed(req),
        ("POST", "/count") => {
            count(req.query("as").unwrap());
            Response::text(200, "")
        }
        // A topic's messages, told apart by its id. `bye` is the last it wants.
        ("TOPIC", _) => {
            let v = req.json();
            let all = v["messages"].as_array().unwrap();
            all.iter().for_each(|m| count(&format!("{}:{}", v["id"].as_str().unwrap(), m["body"]["k"].as_str().unwrap())));
            Response::json(200, &json!({ "unsubscribe": all.iter().any(|m| m["body"]["k"] == "bye") }))
        }
        ("TICK", _) => {
            let _ = ws::broadcast(&format!("tick {}", req.body), None);
            if req.body == "3" {
                tick_every(0);
            }
            ws::done()
        }
        _ => Response::text(404, "not found"),
    }
}

/// Keep `k`, one more each time.
fn count(k: &str) {
    sql::run("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER)", &[]).unwrap();
    sql::run("INSERT INTO kv VALUES (?, 1) ON CONFLICT (k) DO UPDATE SET v = v + 1", &[json!(k)]).unwrap();
}

fn socket(event: ws::Event) -> Response {
    match event {
        ws::Event::Open { path, .. } if path.starts_with("/no") => return ws::refuse(403, "not here"),
        ws::Event::Open { socket, path } => {
            let _ = socket.send(&format!("welcome {socket} at {path}, {} here", ws::list().len()));
            return ws::accept();
        }
        // Everyone but who said it, and how many that was, to them.
        ws::Event::Text { socket, text } => match text {
            "tick" => tick_every(20),
            "leave" => assert!(socket.close(4001)),
            "crash" => {
                let _ = ws::broadcast("never sent", None);
                count("crashes");
                panic!("in a socket's event");
            }
            "flood" => {
                let big = "x".repeat(1 << 20);
                let queued = (0..20).take_while(|_| socket.send(&big).is_ok()).count();
                assert_eq!((queued, socket.send(&big)), (16, Err(ws::SendError::TooBig)));
                panic!("so that none of it goes out");
            }
            _ => {
                let n = ws::broadcast(&format!("{socket}: {text}"), Some(socket)).unwrap();
                socket.send(&format!("sent to {n}")).unwrap();
            }
        },
        ws::Event::Binary { mut bytes, .. } => {
            bytes.reverse();
            ws::broadcast_binary(&bytes, None).unwrap();
        }
        ws::Event::Close { socket, code } => {
            assert!(!ws::list().contains(&socket) && socket.send("gone") == Err(ws::SendError::Gone));
            count(&format!("closed {code}"));
        }
    }
    ws::done()
}

cell_async!(worker, object);
