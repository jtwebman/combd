use orders::{jobs, router, App, Config};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

fn var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.into())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_env_filter(var("RUST_LOG", "info,tower_http=debug")).init();
    let db = PgPoolOptions::new().max_connections(10).connect(&std::env::var("DATABASE_URL")?).await?;
    sqlx::migrate!().run(&db).await?;
    let app = App::new(
        db,
        Config {
            payments_url: var("PAYMENTS_URL", "http://127.0.0.1:9100/charge"),
            site: var("SITE", "http://localhost:3000"),
            expire_after: Duration::from_secs(var("EXPIRE_AFTER_SECS", "900").parse()?),
        },
    );
    tokio::spawn(jobs::expire_orders(app.clone(), Duration::from_secs(30)));
    let listener = tokio::net::TcpListener::bind(var("LISTEN", "127.0.0.1:3001")).await?;
    tracing::info!("listening on {}", listener.local_addr()?);
    axum::serve(listener, router(app)).with_graceful_shutdown(async { drop(tokio::signal::ctrl_c().await) }).await?;
    Ok(())
}
