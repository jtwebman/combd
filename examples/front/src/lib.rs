//! front: a fetch that streams (`combd_sdk::fetch`). See combd.toml.
//!
//!   GET /loud/<path>    the service's answer, in capitals, as it comes
//!   anything else       goes to the service, and its answer comes back

use combd_sdk::fetch::{Answer, Error, Fetch, Kind};
use combd_sdk::task::stream;
use combd_sdk::{cell_async, env, Request, Response};

/// What of a request's and an answer's headers goes on.
const ASKED: [&str; 5] = ["accept", "content-type", "if-none-match", "range", "accept-encoding"];
const TOLD: [&str; 8] = ["location", "content-type", "content-encoding", "content-range", "accept-ranges", "etag", "last-modified", "cache-control"];

async fn web(req: Request<'_>) -> Response {
    // (Here a real one would look at who's asking.)
    match req.path.strip_prefix("/loud/") {
        Some(path) if req.method == "GET" => loud(path).await,
        _ => pass(&req).await,
    }
}

fn to(method: &str, path: &str) -> Fetch {
    // The service's own redirects are the client's to follow.
    Fetch::new(method, &format!("{}{path}", env("BACK").unwrap_or_default().trim_end_matches('/'))).redirects(0)
}

/// None of either body comes here.
async fn pass(req: &Request<'_>) -> Response {
    let mut ask = to(req.method, req.path);
    for name in ASKED {
        if let Some(v) = req.header(name) {
            ask = ask.header(name, v);
        }
    }
    let up = if matches!(req.method, "GET" | "HEAD") {
        ask.open_async().await
    } else {
        // Its length goes along if the client gave one.
        let up = ask.streamed(req.header("content-length").and_then(|n| n.parse().ok())).open_async().await;
        // (If that can't be, `answer` says why.)
        let _ = up.pipe_body().await;
        up
    };
    match up.answer().await {
        Ok(a) => up.pipe_answer(head(&a)).await,
        Err(e) => failed(e),
    }
}

/// This one is read, a piece at a time.
async fn loud(path: &str) -> Response {
    let up = to("GET", &format!("/{path}")).open_async().await;
    let mut out = match up.answer().await {
        Ok(a) => stream::start(head(&a)).await,
        Err(e) => return failed(e),
    };
    loop {
        match up.read().await {
            Ok(Some(mut bytes)) => {
                bytes.make_ascii_uppercase();
                if out.write(&bytes).await.is_err() {
                    return out.done(); // the client is gone
                }
            }
            Ok(None) => return out.done(),
            // It broke off. An answer that isn't `done` does too.
            Err(stream::Gone) => return Response::text(502, ""),
        }
    }
}

fn head(a: &Answer) -> Response {
    let r = Response { status: a.status, headers: vec![], body: vec![] };
    TOLD.iter().filter_map(|n| Some((n, a.header(n)?))).fold(r, |r, (n, v)| r.header(n, v))
}

fn failed(e: Error) -> Response {
    let status = if e.kind == Kind::Timeout { 504 } else { 502 };
    Response::text(status, &format!("{}\n", e.message))
}

cell_async!(web);
