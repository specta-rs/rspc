use std::{env, sync::Arc};

use postgres_changelog::{PgChangeLog, demo};
use rspc::FreshnessScope;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url =
        env::var("DATABASE_URL").map_err(|_| "set DATABASE_URL to a local PostgreSQL database")?;
    let log = Arc::new(PgChangeLog::connect(&url).await?);
    let app = demo::app(log, FreshnessScope::shared()).await?;
    let listener = TcpListener::bind("127.0.0.1:4000").await?;
    println!("http://{}/rspc", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
