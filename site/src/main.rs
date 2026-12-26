use std::sync::Arc;

use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;
use tumblr_site::config::Config;
use tumblr_site::jobs::cleanup;
use tumblr_site::jobs::limiter::{BudgetKeeper, WorkerBudget};
use tumblr_site::jobs::privatize::PrivatizeRunner;
use tumblr_site::jobs::runner::{RunnerConfig, run_forever};
use tumblr_site::tumblr::client::HttpTumblr;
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
        Command::Worker => worker().await,
        Command::Migrate => migrate().await,
    }
}

async fn worker() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let pool = tumblr_site::db::connect(&config.database_url).await?;

    // Ctrl-C or SIGTERM (what `docker stop` sends) asks the worker to finish its current step
    // and then stop, instead of dying in the middle of one.
    let shutdown = CancellationToken::new();
    tokio::spawn(cancel_on_signal(shutdown.clone()));

    // The worker is the one process that enforces the call budget (exactly one worker may run).
    let retention_days = config.retention_days;
    let budget = BudgetKeeper::Worker(Arc::new(WorkerBudget::new(
        pool.clone(),
        config.call_limits,
    )));
    let api = HttpTumblr::new(
        tumblr_site::tumblr::client::default_http_client(),
        Arc::new(config),
        pool.clone(),
    )
    .with_budget(budget);
    let runner = PrivatizeRunner::new(api, pool.clone());

    // Delete old data once an hour.
    let retention = std::time::Duration::from_secs(u64::from(retention_days) * 24 * 60 * 60);
    tokio::spawn(cleanup::run_hourly(
        pool.clone(),
        retention,
        shutdown.clone(),
    ));

    tracing::info!("worker started");
    run_forever(pool, runner, RunnerConfig::default(), shutdown).await;
    Ok(())
}

async fn cancel_on_signal(shutdown: CancellationToken) {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("could not listen for SIGTERM");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    tracing::info!("shutdown requested; finishing the current step");
    shutdown.cancel();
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
        http: tumblr_site::tumblr::client::default_http_client(),
    };
    // `with_connect_info` lets handlers see the client's address (used by the login limit).
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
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
