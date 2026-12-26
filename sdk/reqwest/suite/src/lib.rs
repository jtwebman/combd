//! What an app does with reqwest, case by case, and what came of it, in
//! words. `main.rs` runs it natively, on the real one. `cell` runs it in
//! combd. check.sh compares the two.

mod cases;

use std::fmt::Debug;

/// The server, and the same one at another origin.
pub const AT: &str = "http://127.0.0.1:28471";
pub const FAR: &str = "http://127.0.0.1:28472";
/// Nobody's there.
pub const GONE: &str = "http://127.0.0.1:28473/";

/// A case's lines.
#[derive(Default)]
pub struct Out(String, &'static str);

impl Out {
    pub fn say(&mut self, what: &str, v: impl Debug) {
        self.0 += &format!("{} {what}: {v:?}\n", self.1);
    }

    /// A result: a value, or what kind of error, and what it says. (What's
    /// under it is worded by others.)
    pub fn got<T: Debug>(&mut self, what: &str, r: reqwest::Result<T>) {
        match r {
            Ok(v) => self.say(what, v),
            Err(e) => {
                let is = [
                    (e.is_builder(), "builder"), (e.is_request(), "request"), (e.is_connect(), "connect"), (e.is_timeout(), "timeout"), (e.is_redirect(), "redirect"),
                    (e.is_status(), "status"), (e.is_body(), "body"), (e.is_decode(), "decode"),
                ];
                let is: Vec<_> = is.iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect();
                self.say(what, format!("{} error, {:?}: {e}", is.join("+"), e.status()));
            }
        }
    }

    /// What a /echo says it was sent. (Each has its own `accept-encoding`,
    /// `user-agent`, and address. One case shows them.)
    pub async fn echo(&mut self, what: &str, r: reqwest::Result<reqwest::Response>) {
        let text = match r {
            Ok(r) => r.text().await,
            Err(e) => Err(e),
        };
        self.got(what, text.map(|t| t.lines().filter(|l| !["user-agent: combd", "connection: ", "host: "].iter().any(|k| l.starts_with(k))).collect::<Vec<_>>().join("; ")));
    }
}

pub type Done = reqwest::Result<()>;

macro_rules! cases {
    ($($f:ident)*) => {
        pub fn names() -> Vec<&'static str> {
            vec![$(stringify!($f)),*]
        }
        pub async fn run(name: &str) -> String {
            let mut out = Out::default();
            let c = reqwest::Client::new();
            let done = match name {
                $(stringify!($f) => { out.1 = stringify!($f); cases::$f(&c, &mut out).await })*
                _ => Ok(out.say(name, "no such case")),
            };
            if let Err(e) = done {
                out.got("failed", Err::<(), _>(e));
            }
            out.0
        }
    };
}
cases! {
    plain headers queries json forms sign_in methods bodies large streams_up streams_down cut_off
    timeouts errors statuses redirects redirect_methods redirect_policies redirect_headers
    cookies packed multipart charsets no_body requests at_once dropped odd_headers odd_urls cannot
}

#[cfg(target_family = "wasm")]
mod cell {
    use combd_sdk::{Request, Response};
    use reqwest::Client;
    use std::error::Error;

    async fn handle(req: Request<'_>) -> Response {
        let name = req.path.trim_start_matches('/').to_string();
        let answer = match name.strip_prefix("own/") {
            Some(what) => own(what).await,
            None => super::run(&name).await,
        };
        Response::text(200, &answer)
    }

    /// What only a cell has.
    async fn own(what: &str) -> String {
        let https_only = Client::builder().https_only(true).build().unwrap();
        let r = match what {
            // Its CA is in combd.toml, or isn't.
            "tls" => Client::new().get("https://localhost:28474/hello").send().await,
            "tls-unknown" => Client::new().get("https://tls.localhost:28474/hello").send().await,
            "tls-down" => Client::new().get("https://localhost:28474/down").send().await,
            "tls-only" => https_only.get("https://localhost:28474/down").send().await,
            // Not in the `fetch` list, though a redirect says to go there.
            "denied" => Client::new().get("http://example.com/").send().await,
            "denied-hop" => Client::new().get(format!("{}/to/302?http://example.com/", super::AT)).send().await,
            "denied-port" => Client::new().get(format!("{}/to/302?http://tls.localhost:1/", super::AT)).send().await,
            _ => return "?\n".into(),
        };
        match r {
            Ok(r) => format!("{} {}\n", r.status(), r.text().await.unwrap()),
            Err(e) => format!("connect {} redirect {}: {e}: {}\n", e.is_connect(), e.is_redirect(), e.source().map(|s| s.to_string()).unwrap_or_default()),
        }
    }

    /// An object can't have a body as it comes: these go whole.
    async fn object(_: Request<'_>) -> Response {
        let c = Client::new();
        let mut all = String::new();
        for path in ["json", "to/302?/json", "packed/gzip", "bytes/3", "short"] {
            let r = match c.post(format!("{}/{path}", super::AT)).body("x").send().await {
                Ok(r) => r.text().await,
                Err(e) => Err(e),
            };
            all += &format!("{path}: {r:?}\n");
        }
        let up = c.post(super::AT).body(reqwest::Body::wrap_stream(futures_util::stream::iter([Ok::<_, std::io::Error>("a")]))).send().await;
        Response::text(200, &format!("{all}a stream: {}\n", up.unwrap_err().source().unwrap()))
    }

    combd_sdk::cell_async!(handle, async object);
}
