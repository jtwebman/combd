//! `GET /?page=URL`: the page's links, and what each one says. The code is
//! reqwest's own, as it would be anywhere.

use combd_sdk::{cell_async, json, Request, Response, Value};
use futures_util::{stream, StreamExt};
use reqwest::{Client, Url};
use std::error::Error;
use std::sync::OnceLock;
use std::time::Duration;

const MOST: usize = 50; // links of a page
const PAGE: usize = 1 << 20; // bytes of it that are read

static HTTP: OnceLock<Client> = OnceLock::new();

async fn handle(req: Request<'_>) -> Response {
    let http = HTTP.get_or_init(|| Client::builder().user_agent("combd-links/1").timeout(Duration::from_secs(10)).build().unwrap());
    let asked = Url::parse("http://links").unwrap().join(req.path).ok();
    let Some(page) = asked.and_then(|u| u.query_pairs().find(|(k, _)| k == "page").map(|(_, v)| v.into_owned())) else {
        return Response::text(400, "?page=https://...\n");
    };
    match links(http, &page).await {
        Ok(all) => {
            // Ten at a time, each answer as it comes.
            let said: Vec<Value> = stream::iter(all).map(|url| check(http, url)).buffer_unordered(10).collect().await;
            Response::json(200, &json!({ "page": page, "links": said }))
        }
        Err(e) => Response::text(if e.is_builder() { 400 } else { 502 }, &format!("{e}: {}\n", e.source().map(|s| s.to_string()).unwrap_or_default())),
    }
}

/// Where the page at `page` links to.
async fn links(http: &Client, page: &str) -> reqwest::Result<Vec<Url>> {
    let mut r = http.get(page).send().await?.error_for_status()?;
    let (at, mut html) = (r.url().clone(), vec![]);
    while let Some(b) = r.chunk().await? {
        html.extend_from_slice(&b);
        if html.len() > PAGE {
            break;
        }
    }
    let html = String::from_utf8_lossy(&html);
    let mut all: Vec<Url> = vec![];
    for rest in html.split("href=\"").skip(1) {
        let href = rest.split('"').next().unwrap_or("").replace("&amp;", "&");
        if let Ok(mut url) = at.join(&href) {
            url.set_fragment(None);
            if url.scheme().starts_with("http") && !all.contains(&url) {
                all.push(url);
            }
        }
    }
    all.truncate(MOST);
    Ok(all)
}

async fn check(http: &Client, url: Url) -> Value {
    let said = match http.head(url.clone()).send().await {
        Ok(r) => json!(r.status().as_u16()),
        Err(e) if e.is_timeout() => json!("too slow"),
        Err(e) if e.is_connect() => json!("no connection"),
        Err(e) if e.is_redirect() => json!("it redirects too often, or to http"),
        Err(e) => json!(e.to_string()),
    };
    json!({ "url": url.as_str(), "said": said })
}

cell_async!(handle);
