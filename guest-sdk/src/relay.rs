//! Fetches that stream, for combd/src/tests/relay.rs: what the plain worker
//! in guest-relay does, and what only an async one can.

use super::start_and_drop;
use combd_sdk::fetch::{Fetch, Kind};
use combd_sdk::task::{self, fetch::Open, stream};
use combd_sdk::{json, Request, Response};

fn to(req: &Request) -> String {
    format!("http://127.0.0.1:{}/{}", req.query("port").unwrap_or("1"), req.query("path").unwrap_or(""))
}

async fn get(req: &Request<'_>) -> Open {
    Fetch::get(&to(req)).open_async().await
}

async fn begin(status: u16) -> stream::Answer {
    stream::start(Response { status, headers: vec![], body: vec![] }).await
}

/// `None`: it isn't one of these.
pub async fn worker(req: &Request<'_>, what: &str) -> Option<Response> {
    Some(match what {
        "relay" => {
            let up = Fetch::new("PUT", &to(req)).streamed(req.query("length").map(|n| n.parse().unwrap())).open_async().await;
            loop {
                match stream::read().await {
                    Ok(Some(b)) if up.write(&b).await.is_ok() => {}
                    Ok(_) => break,
                    Err(stream::Gone) => return Some(Response::text(400, "gone")),
                }
            }
            let head = match up.answer().await {
                Ok(a) => a,
                Err(e) => return Some(Response::json(599, &json!({ "kind": format!("{:?}", e.kind), "sent": e.sent, "error": e.message }))),
            };
            let mut a = begin(head.status).await;
            loop {
                match up.read().await {
                    Ok(Some(b)) if a.write(&b).await.is_ok() => {}
                    Ok(_) => break,
                    // (An answer that isn't `done` breaks off.)
                    Err(stream::Gone) => return Some(Response::text(500, "cut off")),
                }
            }
            a.done()
        }
        "pipe" => {
            let up = Fetch::new("PUT", &to(req)).streamed(req.query("length").map(|n| n.parse().unwrap())).open_async().await;
            if req.query("first").is_some() {
                start_and_drop(stream::read()).await;
            }
            if up.pipe_body().await.is_err() {
                return Some(Response::text(400, "gone"));
            }
            let head = match up.answer().await {
                Ok(a) => a,
                Err(e) => return Some(Response::json(599, &json!({ "kind": format!("{:?}", e.kind), "sent": e.sent, "error": e.message }))),
            };
            let a = up.pipe_answer(Response { status: head.status, headers: vec![], body: if req.query("plain").is_some() { vec![] } else { b"> ".to_vec() } }).await;
            assert!(req.query("crash").is_none(), "after it's piped");
            a
        }
        // It waits for the answer to what it goes on asking.
        "forgets" => {
            let up = Fetch::new("PUT", &to(req)).streamed(None).open_async().await;
            let _ = up.read().await;
            Response::text(200, "")
        }
        "leave" => {
            let _up = get(req).await;
            let up = get(req).await;
            let head = up.answer().await.unwrap();
            Response::text(200, &head.status.to_string())
        }
        "crash" => {
            let up = get(req).await;
            up.answer().await.unwrap();
            panic!("with a fetch at work");
        }
        "take" => {
            let up = get(req).await;
            up.answer().await.unwrap();
            let mut n = 0;
            let end = loop {
                match up.read().await {
                    Ok(Some(b)) => n += b.len(),
                    end => break end,
                }
            };
            Response::text(200, &format!("{n} {end:?}"))
        }
        "lots" => {
            let (mut all, mut bad) = (vec![], 0);
            for _ in 0..101 {
                all.push(get(req).await);
            }
            for o in &all {
                bad += matches!(o.answer().await, Err(e) if e.kind == Kind::Bad) as u32;
            }
            Response::text(200, &bad.to_string())
        }
        // Reads and writes that are given up, and gone on with; and both at once.
        "giveup" => {
            let up = Fetch::new("PUT", &to(req)).streamed(None).open_async().await;
            let up = &up;
            let write = async {
                while let Ok(Some(b)) = stream::read().await {
                    up.write(&[]).await.unwrap();
                    start_and_drop(up.write(&b)).await;
                }
                up.write(&[]).await.unwrap();
            };
            write.await;
            up.answer().await.unwrap();
            let mut a = begin(200).await;
            loop {
                start_and_drop(up.read()).await;
                task::sleep(1).await;
                let Some(b) = up.read().await.unwrap() else { return Some(a.done()) };
                a.write(&b).await.unwrap();
            }
        }
        _ => return None,
    })
}
