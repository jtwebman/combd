//! orders: a small shop's backend, with axum and sqlx. Products with photos,
//! accounts, orders that are paid for at a payment provider, a live feed,
//! and a job that expires what nobody paid for.

pub mod auth;
pub mod error;
pub mod jobs;
pub mod live;
pub mod orders;
pub mod products;

use axum::http::{header, HeaderValue, Method};
#[cfg(target_family = "wasm")]
use axum::routing::any;
use axum::routing::{get, post, put};
use axum::{middleware, Router};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

// In a cell. (`main.rs` is for everywhere else.)
combd_axum::serve!({
    let app = start().await.expect("the app");
    router(app.clone()).route("/", any(move |method: Method| jobs::on_schedule(app.clone(), method)))
});

/// The app with its settings and its database, ready.
pub async fn start() -> Result<App, Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_env_filter(var("RUST_LOG", "info,tower_http=debug")).init();
    let db = PgPoolOptions::new().max_connections(10).connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&db).await?;
    Ok(App::new(
        db,
        Config {
            payments_url: var("PAYMENTS_URL", "http://127.0.0.1:9100/charge"),
            site: var("SITE", "http://localhost:3000"),
            expire_after: Duration::from_secs(var("EXPIRE_AFTER_SECS", "900").parse()?),
        },
    ))
}

pub fn var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

pub struct Config {
    /// Where to charge a card.
    pub payments_url: String,
    /// The site that may call this from a browser.
    pub site: String,
    /// How long an order waits to be paid for.
    pub expire_after: Duration,
}

/// What every handler has.
#[derive(Clone)]
pub struct App {
    pub db: PgPool,
    pub http: reqwest::Client,
    pub live: broadcast::Sender<live::Event>,
    pub config: Arc<Config>,
}

impl App {
    pub fn new(db: PgPool, config: Config) -> App {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("an HTTP client");
        App { db, http, live: broadcast::channel(256).0, config: Arc::new(config) }
    }
}

pub fn router(app: App) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(app.config.site.parse::<HeaderValue>().expect("a site"))
        .allow_methods([Method::GET, Method::POST, Method::PUT])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);
    let private = Router::new()
        .route("/products", post(products::create))
        .route("/products/{id}/photo", put(products::put_photo))
        .route("/orders", post(orders::create))
        .route("/orders/{id}", get(orders::get))
        .route("/orders/{id}/pay", post(orders::pay))
        .route("/orders.csv", get(orders::export))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require_user));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/signup", post(auth::sign_up))
        .route("/login", post(auth::log_in))
        .route("/products", get(products::list))
        .route("/products/by-ids", post(products::by_ids))
        .route("/products/{id}/photo", get(products::get_photo))
        .route("/live", get(live::watch))
        .merge(private)
        .layer(RequestBodyLimitLayer::new(5 << 20))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(cors)
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(app)
}
