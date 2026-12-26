//! axum code of every kind. `main.rs` serves it with `axum::serve`, and combd
//! serves it in a cell.

mod tasks;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Form, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, oneshot};
use tokio::time::{interval, sleep, timeout, Interval, MissedTickBehavior};
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

combd_axum::serve!(app().await);

#[derive(Clone)]
pub struct App {
    /// What happened, for `/log` to tell and forget.
    log: Arc<Mutex<Vec<String>>>,
    news: broadcast::Sender<String>,
    beat: Arc<tokio::sync::Mutex<Interval>>,
    /// A body, for another request to read.
    desk: Arc<Mutex<Option<Handed>>>,
}

type Handed = oneshot::Sender<(Body, oneshot::Sender<()>)>;

impl App {
    fn note(&self, what: impl Into<String>) {
        self.log.lock().unwrap().push(what.into());
    }
}

/// Notes when it's dropped.
struct Dropped(App, &'static str);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.note(self.1);
    }
}

pub async fn app() -> Router {
    let _ = tracing_subscriber::fmt().with_env_filter("info,tower_http=debug").with_ansi(false).try_init();
    sleep(Duration::from_millis(20)).await; // as a pool that connects
    let mut beat = interval(Duration::from_millis(300));
    beat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let app = App { log: Arc::default(), news: broadcast::channel(16).0, beat: Arc::new(tokio::sync::Mutex::new(beat)), desk: Arc::default() };
    tracing::info!("the router is made");
    Router::new().merge(router(app.clone())).nest("/whole", router(app))
}

fn router(app: App) -> Router {
    Router::new()
        .route("/hello", get(|| async { "hello" }))
        .route("/json", get(|| async { Json(Thing { id: 7, name: "ann".into() }) }).post(|Json(t): Json<Thing>| async { (StatusCode::CREATED, Json(t)) }))
        .route("/form", post(|Form(t): Form<Thing>| async { Json(t) }))
        .route("/query", get(|Query(t): Query<Thing>| async { Json(t) }))
        .route("/path/{id}/{name}", get(|Path((id, name)): Path<(i64, String)>| async move { format!("{id} {name}") }))
        .route("/headers", get(headers))
        .route("/set", get(set))
        .route("/status/{code}", get(|Path(code): Path<u16>| async move { StatusCode::from_u16(code).unwrap() }))
        .route("/go", get(|| async { Redirect::to("/hello") }))
        .route("/etag", get(|| async { ([(header::ETAG, "\"v1\"")], "tagged") }))
        .route("/ip", get(|ConnectInfo(at): ConnectInfo<SocketAddr>| async move { at.ip().to_string() }))
        .route("/size", post(|body: Body| async move { format!("{:?}", body.size_hint().exact()) }))
        .route("/upload", put(upload))
        .route("/bytes", post(|b: Bytes| async move { format!("{} bytes", b.len()) }))
        .route("/limited", post(upload).layer(RequestBodyLimitLayer::new(1000)))
        .route("/unlimited", post(|b: Bytes| async move { format!("{} bytes", b.len()) }).layer(DefaultBodyLimit::disable()))
        .route("/echo", post(|body: Body| async { body }))
        .route("/big/{kb}", get(big))
        .route("/slowly", get(slowly))
        .route("/broken", get(broken))
        .route("/broken-soon", get(|| async { Body::from_stream(futures_util::stream::iter([Ok("a"), Err(std::io::Error::other("no more"))])) }))
        .route("/broken-first", get(|| async { Body::from_stream(futures_util::stream::iter([Err::<&str, _>(std::io::Error::other("nothing"))])) }))
        .route("/sse", get(sse))
        .route("/endless", get(endless))
        .route("/hang", get(hang))
        .route("/late", get(late).layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_millis(100))))
        .route("/panic", get(|| async { if true { panic!("on purpose") } }))
        .route("/news", get(news).post(|State(app): State<App>, said: String| async move { app.news.send(said).map_or(0, |n| n).to_string() }))
        .route("/zip/{kb}", get(big).layer(CompressionLayer::new()))
        .route("/multipart", post(multipart))
        .route("/beat", get(beat))
        .route("/desk", get(take).post(hand))
        .route("/after", post(after))
        .route("/after/wait", post(wait_after))
        .route("/log", get(|State(app): State<App>| async move { std::mem::take(&mut *app.log.lock().unwrap()).join("\n") }))
        .route("/tasks", get(tasks::all))
        .route("/ws", any(ws))
        .route("/admin", get(|| async { "in" }).route_layer(from_fn_with_state(app.clone(), only_admins)))
        .layer(CorsLayer::new().allow_origin("https://shop.example".parse::<HeaderValue>().unwrap()).allow_methods([Method::GET, Method::PUT]).allow_headers([header::CONTENT_TYPE]))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(SameId))
        .with_state(app)
}

/// (The same in both, so the two can be compared.)
#[derive(Clone)]
struct SameId;

impl MakeRequestId for SameId {
    fn make_request_id<B>(&mut self, _: &axum::http::Request<B>) -> Option<RequestId> {
        Some(RequestId::new(HeaderValue::from_static("made-here")))
    }
}

#[derive(Serialize, Deserialize)]
struct Thing {
    id: i64,
    name: String,
}

async fn headers(headers: HeaderMap) -> String {
    let mut all: Vec<String> = headers.iter().filter(|(n, _)| *n != "host" && !n.as_str().starts_with("combd-")).map(|(n, v)| format!("{n}={v:?}")).collect();
    all.sort();
    all.join("\n")
}

async fn set() -> impl IntoResponse {
    let mut h = HeaderMap::new();
    h.append(header::SET_COOKIE, HeaderValue::from_static("a=1; Path=/"));
    h.append(header::SET_COOKIE, HeaderValue::from_static("b=2"));
    h.insert(HeaderName::from_static("x-any"), HeaderValue::from_bytes(b"caf\xe9").unwrap());
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (h, "set")
}

async fn only_admins(State(app): State<App>, req: Request, next: Next) -> Response {
    if req.headers().get("authorization").is_none_or(|a| a != "admin") {
        app.note("refused");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut answer = next.run(req).await;
    answer.headers_mut().insert("x-checked", HeaderValue::from_static("yes"));
    answer
}

/// FNV-1a, so that a wrong byte shows.
#[derive(Clone, Copy)]
pub struct Sum(pub u64, pub u64);

impl Sum {
    pub fn new() -> Sum {
        Sum(0, 0xcbf29ce484222325)
    }
    pub fn add(&mut self, b: &[u8]) {
        self.0 += b.len() as u64;
        self.1 = b.iter().fold(self.1, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    }
}

impl std::fmt::Display for Sum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes, {:x}", self.0, self.1)
    }
}

async fn upload(State(app): State<App>, body: Body) -> Response {
    let mut sum = Sum::new();
    let mut body = body.into_data_stream();
    while let Some(b) = body.next().await {
        match b {
            Ok(b) => sum.add(&b),
            Err(_) => {
                app.note(format!("an upload was cut off, some of it here: {}", sum.0 > 0));
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
    }
    sum.to_string().into_response()
}

pub fn pattern(piece: u64) -> Vec<u8> {
    (0..8192u64).map(|i| (i ^ (piece * 31)) as u8).collect()
}

async fn big(State(app): State<App>, Path(kb): Path<u64>) -> Body {
    let guard = Dropped(app, "a big answer is over");
    Body::from_stream(futures_util::stream::iter((0..kb / 8).map(move |i| {
        let _ = &guard;
        Ok::<_, Infallible>(pattern(i))
    })))
}

fn beats(n: usize, ms: u64) -> impl Stream<Item = usize> {
    futures_util::stream::unfold(0, move |i| async move {
        if i == n {
            return None;
        }
        sleep(Duration::from_millis(ms)).await;
        Some((i, i + 1))
    })
}

async fn slowly() -> Body {
    Body::from_stream(beats(4, 150).map(|i| Ok::<_, Infallible>(format!("{i}\n"))))
}

async fn broken() -> Body {
    Body::from_stream(beats(3, 20).map(|i| if i < 2 { Ok(format!("{i}\n")) } else { Err(std::io::Error::other("on purpose")) }))
}

async fn sse() -> impl IntoResponse {
    Sse::new(beats(2, 250).map(|i| Ok::<_, Infallible>(Event::default().id(i.to_string()).data("beat")))).keep_alive(KeepAlive::new().interval(Duration::from_millis(100)))
}

async fn endless(State(app): State<App>) -> Body {
    let guard = Dropped(app, "the endless answer was dropped");
    Body::from_stream(beats(usize::MAX, 20).map(move |i| {
        let _ = &guard;
        Ok::<_, Infallible>(format!("{i}\n"))
    }))
}

async fn hang(State(app): State<App>) -> &'static str {
    let _guard = Dropped(app.clone(), "the waiting handler is over");
    sleep(Duration::from_millis(1000)).await;
    app.note("the waiting handler went on");
    "waited"
}

async fn late(State(app): State<App>) -> &'static str {
    let _guard = Dropped(app, "the late handler was dropped");
    sleep(Duration::from_secs(5)).await;
    "late"
}

/// Everything said from now on, until "bye".
async fn news(State(app): State<App>) -> Body {
    let mut news = app.news.subscribe();
    app.note("someone listens");
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        while let Ok(said) = news.recv().await {
            let bye = said == "bye";
            if tx.send(Ok::<_, Infallible>(said)).await.is_err() || bye {
                return;
            }
        }
    });
    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}

async fn multipart(mut parts: Multipart) -> String {
    let mut out = vec![];
    while let Some(p) = parts.next_field().await.unwrap() {
        let (name, file) = (p.name().unwrap_or("").to_string(), p.file_name().map(String::from));
        out.push(format!("{name} {file:?} {}", p.bytes().await.unwrap().len()));
    }
    out.join("\n")
}

/// The next of a beat that all requests share, if it's soon.
async fn beat(State(app): State<App>) -> &'static str {
    timeout(Duration::from_millis(100), async { app.beat.lock().await.tick().await }).await.map_or("not yet", |_| "beat")
}

/// Reads the body that the next request to come hands it.
async fn take(State(app): State<App>) -> String {
    let (tx, rx) = oneshot::channel();
    *app.desk.lock().unwrap() = Some(tx);
    app.note("someone waits for a body");
    let (body, _done) = rx.await.unwrap();
    axum::body::to_bytes(body, 1000).await.map_or_else(|e| e.to_string(), |b| format!("{b:?}"))
}

async fn hand(State(app): State<App>, body: Body) {
    let to = app.desk.lock().unwrap().take().unwrap();
    let (tx, rx) = oneshot::channel();
    let _ = to.send((body, tx));
    let _ = rx.await;
}

async fn after(State(app): State<App>) -> &'static str {
    tokio::spawn(async move {
        sleep(Duration::from_millis(100)).await;
        app.note("the task went on after the answer");
    });
    "answered"
}

/// Its task waits for another request, then for a timer.
async fn wait_after(State(app): State<App>) -> &'static str {
    let mut news = app.news.subscribe();
    let guard = Dropped(app.clone(), "the waiting task is over");
    tokio::spawn(async move {
        let _guard = guard;
        let heard = news.recv().await;
        app.note(format!("the task heard {heard:?}"));
        sleep(Duration::from_millis(5)).await;
        app.note("and it slept");
    });
    "answered"
}

async fn ws(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(m)) = socket.recv().await {
            if let Message::Text(t) = m {
                if socket.send(Message::Text(format!("you said {t}").into())).await.is_err() {
                    return;
                }
            }
        }
    })
}
