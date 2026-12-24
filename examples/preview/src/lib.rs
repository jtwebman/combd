//! A page's title, for a link: `GET /api/preview?<url>`.

use combd_sdk::fetch::{Fetch, Kind};
use combd_sdk::{cell_async, json, Request, Response};

async fn web(req: Request<'_>) -> Response {
    let Some((_, link)) = req.path.split_once('?') else { return Response::text(400, "want /api/preview?<url>\n") };
    let page = match Fetch::get(link).header("accept", "text/html").timeout_ms(5000).wait().await {
        Ok(page) => page,
        Err(e) => {
            let status = match e.kind {
                Kind::Bad | Kind::Denied => 400,
                Kind::Busy => 503,
                Kind::Timeout => 504,
                Kind::Failed => 502,
            };
            return Response::json(status, &json!({ "error": e.message }));
        }
    };
    Response::json(200, &json!({ "url": page.url, "status": page.status, "title": title(&page.text()) }))
}

/// What's in the first `<title>`, if there's one.
fn title(html: &str) -> Option<String> {
    // (ASCII only, so every byte stays where it was.)
    let low = html.to_ascii_lowercase();
    let from = low.find("<title")?;
    let from = from + low[from..].find('>')? + 1;
    let to = from + low[from..].find("</title")?;
    Some(html[from..to].split_whitespace().collect::<Vec<_>>().join(" "))
}

cell_async!(web);

#[cfg(test)]
mod tests {
    #[test]
    fn titles() {
        assert_eq!(super::title("<HTML><Title lang=en>\n Über \n us</TITLE>").as_deref(), Some("Über us"));
        assert_eq!(super::title("<title>no end"), None);
    }
}
