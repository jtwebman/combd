use crate::{Done, Out, AT, FAR, GONE};
use bytes::Bytes;
use futures_util::{future::join_all, stream, StreamExt, TryStreamExt};
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{redirect::Policy, Body, Client, Method, Request, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn at(path: &str) -> String {
    format!("{AT}/{path}")
}

fn far(path: &str) -> String {
    format!("{FAR}/{path}")
}

/// `n` pieces of a body, as a stream.
fn pieces(n: usize) -> Body {
    Body::wrap_stream(stream::iter((0..n).map(|i| Ok::<_, io::Error>(format!("piece {i} ")))))
}

/// Code that spawns needs these.
fn send<T: Send>(t: T) -> T {
    t
}

pub async fn plain(c: &Client, out: &mut Out) -> Done {
    let r = send(c.get(at("status/200")).send()).await?;
    out.say("answer", (r.status(), r.version(), r.url().as_str(), r.content_length(), r.headers().get("content-length")));
    out.got("text", send(r.text()).await);
    out.got("get", reqwest::get(at("status/200")).await?.bytes().await);
    out.say("debug", c.get(at("x")).header("a", "b"));
    out.say("debug of an answer", c.get(at("status/404")).send().await?);
    Ok(())
}

pub async fn headers(c: &Client, out: &mut Out) -> Done {
    out.say("all of them", c.get(at("echo")).send().await?.text().await?);
    let mut all = HeaderMap::new();
    all.insert("x-every", HeaderValue::from_static("1"));
    all.insert("x-other", HeaderValue::from_static("2"));
    let d = Client::builder().user_agent("suite/1").default_headers(all).build()?;
    out.say("with a user agent", d.get(at("echo")).send().await?.text().await?);
    out.echo("its own", d.get(at("echo")).header("x-other", "mine").header("x-many", "a").header("x-many", "b").header("accept", "text/html").send().await).await;
    let mut some = HeaderMap::new();
    some.insert("x-many", HeaderValue::from_static("c"));
    out.echo("in place of", c.get(at("echo")).header("x-many", "a").headers(some).send().await).await;
    let r = c.get(at("headers")).send().await?;
    out.say("answered", r.headers().iter().map(|(k, v)| format!("{k}: {:?}", String::from_utf8_lossy(v.as_bytes()))).collect::<Vec<_>>());
    out.got("a bad name", c.get(at("echo")).header("a b", "c").send().await.map(|r| r.status()));
    out.got("a bad value", c.get(at("echo")).header("a", "b\nc").send().await.map(|r| r.status()));
    Ok(())
}

pub async fn queries(c: &Client, out: &mut Out) -> Done {
    #[derive(Serialize)]
    struct Q<'a> {
        q: &'a str,
        page: Option<u32>,
        none: Option<u32>,
    }
    out.echo("struct", c.get(at("echo")).query(&Q { q: "a b&c=ü", page: Some(2), none: None }).send().await).await;
    out.echo("more", c.get(at("echo?a=1")).query(&[("b", "2"), ("b", "3")]).query(&[("c", 4)]).send().await).await;
    out.echo("none", c.get(at("echo")).query(&[(); 0].map(|_| ("a", "b"))).send().await).await;
    out.got("wrong", c.get(at("echo")).query("a").send().await.map(|r| r.status()));
    Ok(())
}

pub async fn json(c: &Client, out: &mut Out) -> Done {
    #[derive(Serialize, Deserialize, Debug)]
    struct User {
        name: String,
        n: u32,
    }
    out.got("read", c.get(at("json")).send().await?.json::<User>().await);
    out.echo("sent", c.post(at("echo")).json(&User { name: "bé".into(), n: 1 }).send().await).await;
    out.echo("with its own type", c.post(at("echo")).header("content-type", "application/x+json").json(&[1, 2]).send().await).await;
    let bad = c.get(at("status/200")).send().await?.json::<User>().await;
    out.say("under it", bad.as_ref().unwrap_err().source().unwrap().to_string());
    out.got("not json", bad);
    out.got("not that json", c.get(at("json")).send().await?.json::<Vec<u8>>().await);
    let keys = std::collections::HashMap::from([(vec![1], 1)]);
    out.got("can't be", c.post(at("echo")).json(&keys).send().await.map(|r| r.status()));
    Ok(())
}

pub async fn forms(c: &Client, out: &mut Out) -> Done {
    out.echo("form", c.post(at("echo")).form(&[("a", "1 2"), ("b", "ü&")]).send().await).await;
    out.got("wrong", c.post(at("echo")).form(&3).send().await.map(|r| r.status()));
    Ok(())
}

pub async fn sign_in(c: &Client, out: &mut Out) -> Done {
    out.echo("basic", c.get(at("echo")).basic_auth("ann", Some("pass")).send().await).await;
    out.echo("no password", c.get(at("echo")).basic_auth("ann", None::<&str>).send().await).await;
    out.echo("bearer", c.get(at("echo")).bearer_auth("t0ken").send().await).await;
    out.echo("in the url", c.get("http://ann:p%40ss@127.0.0.1:19471/echo").send().await).await;
    out.say("hidden", c.get(at("echo")).bearer_auth("t0ken"));
    Ok(())
}

pub async fn methods(c: &Client, out: &mut Out) -> Done {
    for r in [c.get(at("echo")), c.post(at("echo")), c.put(at("echo")), c.patch(at("echo")), c.delete(at("echo")), c.request(Method::OPTIONS, at("echo"))] {
        out.echo("empty", r.try_clone().unwrap().send().await).await;
        out.echo("with a body", r.body("abc").send().await).await;
    }
    let r = c.head(at("status/200")).send().await?;
    out.say("head", (r.status(), r.content_length(), r.headers().get("content-length").cloned(), r.text().await?));
    for m in ["PURGE", "TRACE"] {
        out.echo("another", c.request(Method::from_bytes(m.as_bytes()).unwrap(), at("echo")).send().await).await;
    }
    Ok(())
}

pub async fn bodies(c: &Client, out: &mut Out) -> Done {
    out.echo("str", c.post(at("echo")).body("abc").send().await).await;
    out.echo("string", c.post(at("echo")).body(String::from("abc")).send().await).await;
    out.echo("bytes", c.post(at("echo")).body(Bytes::from_static(&[0, 255, 3])).send().await).await;
    out.echo("vec", c.post(at("echo")).body(vec![9; 3000]).send().await).await;
    out.echo("none of it", c.post(at("echo")).body("").send().await).await;
    out.echo("its length", c.post(at("echo")).header("content-length", 3).body("abc").send().await).await;
    let r = c.get(at("status/200")).send().await?;
    out.echo("an answer's", c.post(at("echo")).body(r).send().await).await;
    out.got("an answer's bytes", c.get(at("bytes/100000")).send().await?.bytes().await.map(|b| b.len()));
    Ok(())
}

pub async fn large(c: &Client, out: &mut Out) -> Done {
    out.echo("up", c.put(at("echo")).body(vec![5; 12 << 20]).send().await).await;
    let r = c.get(at("bytes/13000000")).send().await?;
    out.say("down", (r.content_length(), r.bytes().await?.len()));
    out.got("refused before it's sent", c.put(at("early")).body(vec![5; 12 << 20]).send().await.map(|r| r.status()));
    Ok(())
}

pub async fn streams_up(c: &Client, out: &mut Out) -> Done {
    out.echo("chunks", c.post(at("echo")).body(pieces(3)).send().await).await;
    out.echo("a length", c.post(at("echo")).header("content-length", 16).body(pieces(2)).send().await).await;
    out.echo("nothing", c.post(at("echo")).body(pieces(0)).send().await).await;
    let big = stream::iter((0..200).map(|i| Ok::<_, io::Error>(Bytes::from(vec![i as u8; 100_000]))));
    out.echo("20 MB", c.post(at("echo")).body(Body::wrap_stream(big)).send().await).await;
    // (Enough of each that some has gone out.)
    let some = |n: usize| stream::iter((0..n).map(|_| Ok::<_, io::Error>(Bytes::from(vec![1; 100_000]))));
    let breaks = Body::wrap_stream(some(20).chain(stream::iter([Err(io::Error::other("no more"))])));
    let e = c.post(at("noted/broke")).body(breaks).send().await.map(|r| r.status());
    let mut under = vec![];
    let mut at_ = e.as_ref().err().and_then(|e| e.source());
    while let Some(e) = at_ {
        under.push(e.to_string());
        at_ = e.source();
    }
    out.say("the app's own error is under it", under.iter().any(|e| e.contains("no more")));
    out.got("breaks", e);
    out.got("its server knows", c.get(at("note/broke")).send().await?.text().await);
    out.got("shorter than it said", c.post(at("noted/less")).header("content-length", 3_000_000).body(Body::wrap_stream(some(20))).send().await.map(|r| r.status()));
    out.got("its server knows too", c.get(at("note/less")).send().await?.text().await);
    let down = c.get(at("chunks/5/1")).send().await?;
    out.echo("an answer, passed on", c.post(at("echo")).body(Body::wrap_stream(down.bytes_stream())).send().await).await;
    out.echo("a get with one", c.get(at("echo")).body(pieces(1)).send().await).await;
    Ok(())
}

pub async fn streams_down(c: &Client, out: &mut Out) -> Done {
    let mut r = c.get(at("chunks/3/50")).send().await?;
    out.say("length", (r.content_length(), r.headers().get("transfer-encoding").cloned()));
    while let Some(b) = r.chunk().await? {
        out.say("chunk", b);
    }
    out.got("after its end", r.chunk().await);
    let mut s = send(c.get(at("chunks/3/50")).send().await?.bytes_stream());
    while let Some(b) = s.next().await {
        out.got("stream", b);
    }
    // It's here before the server is done.
    let (t, mut r) = (Instant::now(), c.get(at("chunks/4/300")).send().await?);
    r.chunk().await?;
    out.say("the first came early", t.elapsed() < Duration::from_millis(600));
    out.got("until it closes", c.get(at("to-the-end")).send().await?.text().await);
    Ok(())
}

pub async fn cut_off(c: &Client, out: &mut Out) -> Done {
    out.got("no answer", c.get(at("nothing")).send().await.map(|r| r.status()));
    out.got("not http", c.get(at("garbage")).send().await.map(|r| r.status()));
    out.got("short", c.get(at("short")).send().await?.text().await);
    out.got("chunks", c.get(at("cut/2/1")).send().await?.bytes().await);
    let got: Vec<_> = c.get(at("cut/2/50")).send().await?.bytes_stream().collect().await;
    out.say("what came", got.iter().filter(|b| b.is_ok()).count());
    out.got("then", got.into_iter().next_back().unwrap());
    Ok(())
}

pub async fn timeouts(c: &Client, out: &mut Out) -> Done {
    let ms = Duration::from_millis;
    let t = Instant::now();
    out.got("for a request", c.get(at("wait/2000")).timeout(ms(200)).send().await.map(|r| r.status()));
    out.say("and no later", t.elapsed() < ms(1000));
    let d = Client::builder().timeout(ms(300)).build()?;
    out.got("for a client", d.get(at("wait/2000")).send().await.map(|r| r.status()));
    out.got("longer for one", d.get(at("wait/500")).timeout(ms(5000)).send().await.map(|r| r.status()));
    out.got("in the body", d.get(at("chunks/20/100")).send().await?.bytes().await);
    let mut r = d.get(at("chunks/20/100")).send().await?;
    out.got("a chunk", r.chunk().await);
    out.got("chunks", async { while r.chunk().await?.is_some() {} Ok(()) }.await);
    let e = Client::builder().read_timeout(ms(300)).build()?;
    out.got("between reads, it's fine", e.get(at("chunks/10/100")).send().await?.bytes().await.map(|b| b.len()));
    out.got("between reads", e.get(at("chunks/3/600")).send().await?.bytes().await);
    out.got("before any", e.get(at("wait/2000")).send().await.map(|r| r.status()));
    out.got("redirects count", d.get(at("to/302?/wait/2000")).send().await.map(|r| r.status()));
    let f = Client::builder().connect_timeout(ms(300)).build()?;
    out.got("to connect, and an answer has longer", f.get(at("wait/800")).send().await.map(|r| r.status()));
    let t = Instant::now();
    out.got("to connect", f.get("https://127.0.0.1:19475/").send().await.map(|r| r.status()));
    out.say("and no later", t.elapsed() < ms(2000));
    // As good as none.
    for far in [Duration::MAX, Duration::from_secs(u64::MAX / 2), Duration::from_secs(u64::MAX / 1000 + 1)] {
        let g = Client::builder().timeout(far).read_timeout(far).connect_timeout(far).build()?;
        out.got("for ever", g.get(at("chunks/2/50")).send().await?.bytes().await);
        out.got("for ever, for one", g.get(at("wait/600")).timeout(far).send().await.map(|r| r.status()));
        out.got("for ever, to connect", g.get(GONE).send().await.map(|r| r.status()));
    }
    Ok(())
}

pub async fn errors(c: &Client, out: &mut Out) -> Done {
    out.got("nobody there", c.get(GONE).send().await.map(|r| r.status()));
    out.got("no such name", c.get("http://nowhere.invalid/").send().await.map(|r| r.status()));
    for url in ["not a url", "/path", "ftp://127.0.0.1/", "data:text/plain,a", "http://"] {
        out.got(url, c.get(url).send().await.map(|r| r.status()));
    }
    let e = c.get(GONE).send().await.unwrap_err();
    out.say("its url", e.url());
    out.say("without it", e.without_url().to_string());
    out.got("https only", Client::builder().https_only(true).build()?.get(at("echo")).send().await.map(|r| r.status()));
    fn boxed(e: reqwest::Error) -> Box<dyn Error + Send + Sync> {
        e.into()
    }
    out.say("boxed", boxed(c.get("no").send().await.unwrap_err()).to_string());
    Ok(())
}

pub async fn statuses(c: &Client, out: &mut Out) -> Done {
    for s in [200, 201, 304, 400, 404, 429, 500, 503] {
        let r = c.get(at(&format!("status/{s}"))).send().await?;
        out.got("status", r.error_for_status_ref().map(|r| r.status()));
        out.got("then", r.error_for_status().map(|r| r.status()));
    }
    out.got("in its own words", c.get(at("worded")).send().await?.error_for_status().map(|r| r.status()));
    Ok(())
}

pub async fn redirects(c: &Client, out: &mut Out) -> Done {
    let show = |r: Response| (r.status(), r.url().to_string());
    out.got("one", c.get(at("to/302?/status/200")).send().await.map(show));
    out.got("relative", c.get(at("to/301?../status/404")).send().await.map(show));
    out.got("elsewhere", c.get(at(&format!("to/302?{}", far("status/200")))).send().await.map(show));
    out.got("with a fragment", c.get(at("to/302?/status/200#here")).send().await.map(show));
    out.got("no location", c.get(at("lost")).send().await.map(show));
    out.got("a bad one", c.get(at("to/302?http://[")).send().await.map(show));
    out.got("another scheme", c.get(at("to/302?ftp://127.0.0.1/a")).send().await.map(show));
    out.got("304 with one", c.get(at("to/304?/status/200")).send().await.map(show));
    out.got("300 with one", c.get(at("to/300?/status/200")).send().await.map(show));
    out.got("for ever", c.get(at("loop/0")).send().await.map(show));
    out.got("to nobody", c.get(at(&format!("to/302?{GONE}"))).send().await.map(show));
    Ok(())
}

pub async fn redirect_methods(c: &Client, out: &mut Out) -> Done {
    for s in [301, 302, 303, 307, 308] {
        let to = at(&format!("to/{s}?/echo"));
        out.echo(&format!("{s} post"), c.post(&to).header("content-type", "text/x").body("abc").send().await).await;
        out.echo(&format!("{s} put"), c.put(&to).header("content-type", "text/x").body("abc").send().await).await;
        out.got(&format!("{s} head"), c.head(&to).send().await.map(|r| (r.status(), r.url().to_string())));
        out.echo(&format!("{s} a stream"), c.post(&to).body(pieces(1)).send().await).await;
    }
    Ok(())
}

pub async fn redirect_policies(c: &Client, out: &mut Out) -> Done {
    let show = |r: Response| (r.status(), r.url().to_string());
    let with = |p: Policy| Client::builder().redirect(p).build();
    let none = with(Policy::none())?.get(at("to/302?/status/200")).send().await?;
    out.say("none", (none.status(), none.headers().get("location").cloned(), none.text().await?));
    for n in [0, 1, 2] {
        out.got(&format!("limited to {n}"), with(Policy::limited(n))?.get(at("to/302?/to/302?/status/200")).send().await.map(show));
    }
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let own = with(Policy::custom(move |a| {
        s.lock().unwrap().push((a.status(), a.url().to_string(), a.previous().iter().map(|u| u.to_string()).collect::<Vec<_>>()));
        match a.url().path() {
            "/loop/3" => a.stop(),
            "/status/500" => a.error("not there"),
            _ => a.follow(),
        }
    }))?;
    out.got("custom stops", own.get(at("loop/1")).send().await.map(show));
    out.say("it saw", seen.lock().unwrap());
    let e = own.get(at("to/302?/status/500")).send().await.map(show);
    out.say("under it", e.as_ref().unwrap_err().source().unwrap().to_string());
    out.got("custom says no", e);
    let _ = c;
    Ok(())
}

pub async fn redirect_headers(c: &Client, out: &mut Out) -> Done {
    let ask = |c: &Client, to: String| c.get(at(&format!("to/302?{to}"))).header("cookie", "a=1").header("x-key", "secret").header("accept-language", "en").bearer_auth("t0ken").send();
    out.echo("same origin", ask(c, "/echo".into()).await).await;
    out.echo("another", ask(c, far("echo")).await).await;
    out.echo("there and back", ask(c, far(&format!("to/302?{}", at("echo")))).await).await;
    out.echo("a password in the next URL", c.get(at("to/302?http://ann:pw@127.0.0.1:19471/echo")).send().await).await;
    out.echo("a password in the last one", c.get(at(&format!("to/302?http://ann:pw@127.0.0.1:19471/to/302?{}", far("echo")))).send().await).await;
    out.echo("no referer", ask(&Client::builder().referer(false).build()?, "/echo".into()).await).await;
    Ok(())
}

pub async fn cookies(c: &Client, out: &mut Out) -> Done {
    let r = c.get(at("cookies")).send().await?;
    out.say("read", r.cookies().map(|c| (c.name().to_string(), c.value().to_string(), c.http_only(), c.same_site_lax(), c.path().map(String::from), c.max_age())).collect::<Vec<_>>());
    out.echo("none kept", c.get(at("echo")).send().await).await;
    // (Which of two comes first isn't said: they're shown in order.)
    let mine = |t: String| {
        let mut all: Vec<_> = t.lines().filter_map(|l| l.strip_prefix("cookie: ")).flat_map(|l| l.split("; ")).map(String::from).collect();
        all.sort();
        all
    };
    let d = Client::builder().cookie_store(true).build()?;
    d.get(at("cookies")).send().await?;
    out.say("kept", mine(d.get(at("echo")).send().await?.text().await?));
    out.say("elsewhere on it", mine(d.clone().get(at("echo/x")).send().await?.text().await?));
    out.say("its own cookie", mine(d.get(at("echo")).header("cookie", "z=9").send().await?.text().await?));
    out.say("set by a redirect", mine(d.get(at("cookie-to")).send().await?.text().await?));
    d.get(at("eat")).send().await?;
    out.say("one gone", mine(d.get(at("echo")).send().await?.text().await?));
    let jar = Arc::new(reqwest::cookie::Jar::default());
    jar.add_cookie_str("mine=1", &Url::parse(AT).unwrap());
    let e = Client::builder().cookie_provider(jar.clone()).build()?;
    out.say("a jar", mine(e.get(at("echo")).send().await?.text().await?));
    use reqwest::cookie::CookieStore;
    out.say("read from it", jar.cookies(&Url::parse(AT).unwrap()));
    Ok(())
}

pub async fn packed(c: &Client, out: &mut Out) -> Done {
    for how in ["gzip", "deflate", "br", "zip", "none", "short", "bad"] {
        let r = c.get(at(&format!("packed/{how}"))).send().await?;
        out.say(how, (r.content_length(), r.headers().get("content-encoding").cloned()));
        out.got(how, r.text().await);
    }
    let r = c.head(at("packed/gzip")).send().await?;
    out.say("head", (r.status(), r.text().await?));
    let d = Client::builder().no_gzip().build()?;
    let r = d.get(at("packed/gzip")).send().await?;
    out.say("not asked for", (r.content_length(), r.headers().get("content-encoding").cloned(), r.bytes().await?.len()));
    out.echo("asked for", d.get(at("echo")).send().await).await;
    out.echo("its own", c.get(at("echo")).header(header::ACCEPT_ENCODING, "identity").send().await).await;
    Ok(())
}

pub async fn multipart(c: &Client, out: &mut Out) -> Done {
    use reqwest::multipart::{Form, Part};
    let mut say = |what: &str, t: String, boundary: String| out.say(what, t.replace(&boundary, "BOUNDARY").lines().filter(|l| !l.starts_with("user-agent: combd")).collect::<Vec<_>>());
    let form = Form::new().text("name", "ann ü").part("file", Part::bytes(vec![b'a'; 5]).file_name("a \"b\".txt").mime_str("text/plain")?);
    let b = form.boundary().to_string();
    say("whole", c.post(at("echo")).multipart(form).send().await?.text().await?, b);
    let mut h = HeaderMap::new();
    h.insert("x-part", HeaderValue::from_static("1"));
    let form = Form::new().part("na\"me ü", Part::stream(pieces(2)).headers(h.clone())).percent_encode_attr_chars();
    let b = form.boundary().to_string();
    say("a stream", c.post(at("echo")).multipart(form).send().await?.text().await?, b);
    let form = Form::new().part("na\"me", Part::stream_with_length(pieces(2), 16)).percent_encode_noop();
    let b = form.boundary().to_string();
    say("a stream with its length", c.post(at("echo")).multipart(form).send().await?.text().await?, b);
    let form = Form::new();
    let b = form.boundary().to_string();
    say("empty", c.post(at("echo")).multipart(form).send().await?.text().await?, b);
    out.got("a bad type", Part::text("a").mime_str("no").map(|_| ()));
    Ok(())
}

pub async fn charsets(c: &Client, out: &mut Out) -> Done {
    out.got("said", c.get(at("latin")).send().await?.text().await);
    out.got("over the default", c.get(at("latin")).send().await?.text_with_charset("utf-16").await);
    out.got("the default", c.post(at("status/200")).send().await?.text_with_charset("utf-16be").await);
    Ok(())
}

pub async fn no_body(c: &Client, out: &mut Out) -> Done {
    for s in ["status/204", "status/304", "bytes/0"] {
        let mut r = c.get(at(s)).send().await?;
        out.say(s, (r.status(), r.content_length(), r.chunk().await?));
    }
    Ok(())
}

pub async fn requests(c: &Client, out: &mut Out) -> Done {
    let mut r = Request::new(Method::POST, Url::parse(&at("echo")).unwrap());
    *r.body_mut() = Some("abc".into());
    r.headers_mut().insert("x-a", HeaderValue::from_static("1"));
    *r.timeout_mut() = Some(Duration::from_secs(5));
    out.say("cloned", r.try_clone().map(|r| (r.method().clone(), r.body().and_then(|b| b.as_bytes()).map(<[u8]>::len), r.timeout().copied())));
    out.echo("executed", c.execute(r).await).await;
    out.say("a stream isn't", c.post(at("echo")).body(pieces(1)).try_clone().is_none());
    let built = c.get(at("echo")).query(&[("a", 1)]).build()?;
    out.say("built", (built.url().as_str(), built.headers().len()));
    let h = http::Request::post(at("echo")).header("x-b", "2").body("from http").unwrap();
    out.echo("of http's", c.execute(h.try_into()?).await).await;
    let back: http::Request<Body> = c.post(at("echo")).body("x").build()?.try_into()?;
    out.say("to http's", (back.method().clone(), back.uri().clone()));
    let r: Response = http::Response::builder().status(StatusCode::CREATED).header("a", "b").body("made").unwrap().into();
    out.say("an answer made", (r.status(), r.url().to_string(), r.content_length(), r.text().await?));
    use reqwest::ResponseBuilderExt;
    let r: Response = http::Response::builder().url(Url::parse("http://a.b/").unwrap()).body("").unwrap().into();
    out.say("with a url", r.url().as_str());
    let (_, r) = c.get("no").build_split();
    out.got("split", r.map(|_| ()));
    Ok(())
}

pub async fn at_once(c: &Client, out: &mut Out) -> Done {
    let t = Instant::now();
    let all = join_all((0..30).map(|_| async { c.get(at("wait/300")).send().await?.text().await })).await;
    out.say("fine", all.iter().filter(|r| r.as_ref().is_ok_and(|t| t == "at last")).count());
    out.say("together", t.elapsed() < Duration::from_secs(3));
    Ok(())
}

pub async fn dropped(c: &Client, out: &mut Out) -> Done {
    // One loses a race, and the client is as good as before.
    let slow = std::pin::pin!(c.get(at("wait/3000")).send());
    let fast = std::pin::pin!(c.get(at("wait/10")).send());
    match futures_util::future::select(slow, fast).await {
        futures_util::future::Either::Left(_) => out.say("the slow one", ()),
        futures_util::future::Either::Right((r, _)) => out.got("the fast one", r.map(|r| r.status())),
    }
    let mut r = c.get(at("chunks/100/20")).send().await?;
    r.chunk().await?;
    drop(r);
    out.got("after", c.get(at("status/200")).send().await?.text().await);
    let sum = c.get(at("chunks/3/1")).send().await?.bytes_stream().try_fold(0, |n, b| async move { Ok(n + b.len()) }).await;
    out.got("folded", sum);
    Ok(())
}

pub async fn odd_headers(c: &Client, out: &mut Out) -> Done {
    let ask = |k: &'static str, v: &'static [u8]| c.post(at("echo")).header(k, HeaderValue::from_bytes(v).unwrap()).body("abc").send();
    out.echo("another host", ask("host", b"example.com").await).await;
    out.echo("its host", ask("host", b"127.0.0.1:19471").await).await;
    out.echo("te", ask("te", b"trailers").await).await;
    out.echo("connection", ask("connection", b"close").await).await;
    out.echo("not text", ask("x-raw", b"caf\xe9").await).await;
    out.echo("text", ask("x-raw", "café".as_bytes()).await).await;
    Ok(())
}

pub async fn odd_urls(c: &Client, out: &mut Out) -> Done {
    out.echo("a fragment", c.get(at("echo#part")).send().await).await;
    out.echo("spaces", c.get(at("echo/a b?c d")).send().await).await;
    out.echo("dots", c.get(at("x/../echo/%2e%2E/é")).send().await).await;
    out.echo("string", c.get(&at("echo")).send().await).await;
    out.echo("url", c.get(Url::parse(&at("echo")).unwrap()).send().await).await;
    Ok(())
}

/// What a cell can't have, and says so.
pub async fn cannot(_: &Client, out: &mut Out) -> Done {
    const CA: &[u8] = include_bytes!("ca.pem");
    let b = Client::builder;
    let made = |b: reqwest::ClientBuilder| b.build().map(|_| "a client").map_err(|e| format!("{e}: {}", e.source().unwrap()));
    out.say("any certificate", made(b().danger_accept_invalid_certs(true)));
    out.say("any host's certificate", made(b().danger_accept_invalid_hostnames(true)));
    out.say("any certificate, then not", made(b().danger_accept_invalid_certs(true).danger_accept_invalid_certs(false)));
    out.say("a CA", made(b().add_root_certificate(reqwest::Certificate::from_pem(CA)?)));
    out.say("no CAs", made(b().tls_built_in_root_certs(false)));
    out.say("a proxy", made(b().proxy(reqwest::Proxy::all("http://127.0.0.1:1")?)));
    out.say("a proxy, then not", made(b().proxy(reqwest::Proxy::all("http://127.0.0.1:1")?).no_proxy()));
    out.say("an address", made(b().resolve("a.b", ([127, 0, 0, 1], 80).into())));
    out.say("its own address", made(b().local_address(std::net::IpAddr::from([127, 0, 0, 1]))));
    out.say("http/2 only", made(b().http2_prior_knowledge()));
    out.say("tuned", made(b().pool_max_idle_per_host(3).pool_idle_timeout(Duration::from_secs(5)).tcp_nodelay(true).tcp_keepalive(None).http1_only()));
    Ok(())
}
