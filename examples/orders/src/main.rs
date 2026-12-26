use orders::{jobs, router, start, var};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = start().await?;
    tokio::spawn(jobs::expire_orders(app.clone(), Duration::from_secs(30)));
    let listener = tokio::net::TcpListener::bind(var("LISTEN", "127.0.0.1:3001")).await?;
    tracing::info!("listening on {}", listener.local_addr()?);
    axum::serve(listener, router(app)).with_graceful_shutdown(async { drop(tokio::signal::ctrl_c().await) }).await?;
    Ok(())
}
