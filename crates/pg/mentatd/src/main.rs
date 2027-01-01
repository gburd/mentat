use anyhow::Context;
use mentatd::config::Config;
use mentatd::metrics;
use mentatd::pool::{create_pool, describe};
use mentatd::server::{create_router, AppState};
use std::future::IntoFuture;
use std::path::PathBuf;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

/// How long the requests it is working on can hold up a stop. Docker kills a
/// container after 10 seconds.
const STOP_LIMIT: Duration = Duration::from_secs(8);

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    let config = load_config()?;

    init_logging(&config.logging.level, &config.logging.format);

    metrics::register_metrics();

    info!("Starting mentatd server");
    for warning in &config.warnings {
        warn!("{warning}");
    }
    info!("Configuration:");
    info!("  Server: {}:{}", config.server.host, config.server.port);
    info!(
        "  Database: {}",
        describe(&config.database.connection_string)
    );
    info!("  Pool size: {}", config.database.pool_size);
    info!(
        "  API key auth: {}",
        if config.server.api_key.is_some() {
            "enabled"
        } else {
            "disabled (set MENTATD_API_KEY to enable)"
        }
    );

    let timeout = Duration::from_secs(config.server.timeout);
    let pool = create_pool(&config.database, timeout).map_err(|e| {
        error!("Failed to create connection pool: {}", e);
        anyhow::anyhow!("Database connection failed: {}", e)
    })?;

    info!("Testing database connection...");
    let client = pool.get().await.map_err(|e| {
        let e = anyhow::Error::new(e);
        error!("Failed to get database connection: {e:#}");
        e.context("Database connection test failed")
    })?;

    let version: String = client
        .query_one("SELECT pg_catalog.version()", &[])
        .await
        .map_err(|e| {
            error!("Failed to query database: {}", e);
            anyhow::anyhow!("Database query failed: {}", e)
        })?
        .get(0);

    info!(
        "Connected to PostgreSQL: {}",
        version.lines().next().unwrap_or("unknown")
    );

    let state = AppState::new(pool, config.clone());
    if let Err(e) = state.extension_schema(&client).await {
        warn!("{e}");
    }
    // The pool would be one connection short for as long as this is held.
    drop(client);

    let app = create_router(state);

    // An IPv6 address can have the brackets it has in a URL.
    let host = config.server.host.trim_matches(['[', ']']);
    let host_port = (host, config.server.port);
    let listener = tokio::net::TcpListener::bind(host_port)
        .await
        .with_context(|| format!("can't listen on {}:{}", host_port.0, host_port.1))?;
    let addr = listener.local_addr()?;

    if config.server.api_key.is_none() && !addr.ip().is_loopback() {
        warn!(
            "No API key is set and {} is reachable from other hosts: anyone who can \
             connect can read and change the data. Set MENTATD_API_KEY.",
            addr
        );
    }

    info!("Server listening on http://{}", addr);
    info!("WebSocket endpoint: ws://{}/ws", addr);
    info!("Health check: http://{}/health", addr);
    info!("Metrics: http://{}/metrics", addr);

    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        stop_signal().await;
        stopping.send(()).ok();
    });
    // A client that never finishes its request must not keep the server alive.
    let give_up = async {
        stopped.await.ok();
        tokio::time::sleep(STOP_LIMIT).await;
    };
    tokio::select! {
        result = server.into_future() => result?,
        () = give_up => warn!("Stopped with requests unfinished after {STOP_LIMIT:?}"),
    }

    Ok(())
}

/// Waits for SIGTERM or SIGINT. In a container mentatd is process 1, for which
/// the kernel ignores signals that have no handler.
async fn stop_signal() {
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("Stopping");
}

/// The file `MENTATD_CONFIG` names (an error if it can't be read), else
/// `mentatd.toml` in the current directory if there is one, else the
/// environment.
fn load_config() -> anyhow::Result<Config> {
    let default = PathBuf::from("mentatd.toml");
    let path = match std::env::var_os("MENTATD_CONFIG") {
        Some(p) => PathBuf::from(p),
        None if default.exists() => default,
        None => return Ok(Config::from_env()),
    };
    Config::from_file(&path).map_err(|e| anyhow::anyhow!("Config file {}: {}", path.display(), e))
}

fn init_logging(level: &str, format: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));

    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);

    match format {
        "json" => subscriber.json().init(),
        "pretty" => subscriber.pretty().init(),
        _ => subscriber.compact().init(),
    }
}
