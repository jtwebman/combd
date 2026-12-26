//! live: streams in async handlers (`combd_sdk::task::stream`). See
//! combd.toml.
//!
//!   GET /          a page that shows the time and who's watching
//!   GET /events    the same, as server-sent events, once a second
//!   POST /shout    sends back a text of any size, in capitals, as it comes

use combd_sdk::task::{self, stream};
use combd_sdk::{cell_async, json, now_ms, Request, Response};
use std::cell::Cell;

const PAGE: &str = "<!doctype html><title>live</title><h1 id=t>...</h1><script>
new EventSource('/events').onmessage = e => {
  const { now, watching } = JSON.parse(e.data);
  t.textContent = new Date(now).toLocaleTimeString() + ', ' + watching + ' watching';
};
</script>";

thread_local! {
    static WATCHING: Cell<u32> = const { Cell::new(0) };
}

/// One who watches, until it's dropped, however that comes.
struct Watcher;

impl Watcher {
    fn new() -> Watcher {
        WATCHING.set(WATCHING.get() + 1);
        Watcher
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        WATCHING.set(WATCHING.get() - 1);
    }
}

async fn web(req: Request<'_>) -> Response {
    match (req.method, req.route()) {
        ("GET", "/") => Response::bytes(200, "text/html; charset=utf-8", PAGE),
        ("GET", "/events") => events().await,
        ("POST", "/shout") => shout().await,
        _ => Response::text(404, "GET /, GET /events, or POST /shout\n"),
    }
}

/// An answer with no end of its own: it goes on until the client leaves.
async fn events() -> Response {
    let _here = Watcher::new();
    let mut out = stream::start(Response::bytes(200, "text/event-stream", "").header("cache-control", "no-cache")).await;
    loop {
        // (Each instance counts its own.)
        let news = json!({ "now": now_ms(), "watching": WATCHING.get() });
        if out.write(format!("data: {news}\n\n").as_bytes()).await.is_err() {
            return out.done();
        }
        task::sleep(1000).await;
    }
}

async fn shout() -> Response {
    let mut out = stream::start(Response::text(200, "")).await;
    while let Ok(Some(mut text)) = stream::read().await {
        text.make_ascii_uppercase();
        if out.write(&text).await.is_err() {
            break; // the client is gone
        }
    }
    out.done()
}

cell_async!(web);
