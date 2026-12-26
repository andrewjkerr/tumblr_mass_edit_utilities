use clap::{Parser, Subcommand};
use tumblr_site::config::Config;
use tumblr_site::web::{AppState, router};

/// One binary, three jobs: `serve` the website, run the background `worker`, or `migrate`
/// the database.
#[derive(Parser)]
#[command(name = "tumblr_site")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve,
    Worker,
    Migrate,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load `.env` if there is one (it is fine if there isn't).
    let _ = dotenvy::dotenv();
    init_tracing();

    match Cli::parse().command {
        Command::Serve => serve().await,
        Command::Worker => {
            println!("worker: not implemented yet");
            Ok(())
        }
        Command::Migrate => migrate().await,
    }
}

async fn migrate() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let pool = tumblr_site::db::connect(&config.database_url).await?;
    tumblr_site::db::migrate(&pool).await?;
    tracing::info!("migrations applied");
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    tracing::info!(addr = %config.bind_addr, "listening");
    let pool = tumblr_site::db::connect(&config.database_url).await?;
    let state = AppState {
        config: std::sync::Arc::new(config),
        pool,
        http: reqwest::Client::new(),
    };
    axum::serve(listener, router(state)).await?;
    Ok(())
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if std::env::var("APP_ENV").as_deref() == Ok("production") {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}
