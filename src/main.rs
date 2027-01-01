use astrea_sda_api::{
    auth::AuthState,
    build_router,
    config::{env_bool, ServerConfig},
    http::shutdown_signal,
    repository::SatelliteRepository,
    services::{
        pipeline::{DiscoveryPipeline, SyncSettings},
        ratelimit::{RateLimitConfig, RateLimits},
    },
};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Semaphore};
use tower::{Service, ServiceExt};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// A client that has not sent its request line has this long before the socket is closed.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Accepted sockets beyond this are dropped. Each one can hold a database connection.
const MAX_CONNECTIONS: usize = 256;

/// Hours between catalogue refreshes from the discovery feed.
const PIPELINE_INTERVAL_HOURS: u64 = 6;

/// `RUST_LOG` chooses verbosity, but security events (target `astrea::audit`) are always on.
/// `LOG_FORMAT=json` emits one JSON object per line for log collectors.
fn init_logging() -> Result<(), String> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("astrea_sda_api=info,tower_http=info"))
        .add_directive(
            "astrea::audit=info"
                .parse()
                .map_err(|e| format!("audit log directive: {e}"))?,
        );
    let registry = tracing_subscriber::registry().with(filter);
    match std::env::var("LOG_FORMAT")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("" | "text") => registry.with(tracing_subscriber::fmt::layer()).init(),
        Some("json") => registry
            .with(tracing_subscriber::fmt::layer().json())
            .init(),
        Some(other) => {
            return Err(format!(
                "LOG_FORMAT={other:?}: expected \"text\" or \"json\""
            ))
        }
    }
    Ok(())
}

/// Every configuration error stops startup here, before the listener is bound.
async fn run() -> Result<(), String> {
    let config = ServerConfig::from_env()?;
    let enable_pipeline = env_bool("ENABLE_DISCOVERY_PIPELINE", true)?;
    let sync_settings = SyncSettings::from_env()?;
    let rate_limit_config = RateLimitConfig::from_env()?;

    let repo = SatelliteRepository::connect(&config).await?;
    // After the repository, which creates the schema. Also loads and checks the signing keys.
    let auth_state = AuthState::from_env(config.environment).await?;
    let limits = RateLimits::new(rate_limit_config, config.redis_url.as_deref())?;
    let app = build_router(repo.clone(), auth_state, limits, &config)?;

    let addr = config.socket_addr();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    tracing::info!(
        environment = ?config.environment,
        "Astrea SDA API listening on http://{addr}"
    );

    if enable_pipeline {
        tracing::info!("Starting the discovery pipeline ({PIPELINE_INTERVAL_HOURS}-hour refresh)");
        DiscoveryPipeline::start_background_sync(repo, sync_settings, PIPELINE_INTERVAL_HOURS);
    }

    let grace = config.shutdown_grace;
    serve(listener, app, grace).await
}

/// Accepts connections until shutdown, then waits `grace` for them to finish.
/// The request-header timer and the connection cap live here because `axum::serve` exposes neither.
async fn serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    grace: Duration,
) -> Result<(), String> {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("Shutdown requested: no new connections, draining requests in flight");
        let _ = shutdown_tx.send(true);
    });

    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::ConnectionAborted
                            || e.kind() == std::io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    Err(e) => return Err(format!("accept failed: {e}")),
                };
                let permit = match Arc::clone(&permits).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        drop(stream);
                        tracing::warn!(%peer, "connection cap reached; dropping the socket");
                        continue;
                    }
                };
                let app = app.clone();
                let shutdown_rx = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = drive_connection(app, stream, peer, shutdown_rx).await {
                        tracing::debug!(%peer, "connection closed: {e}");
                    }
                });
            }
        }
    }

    tokio::time::sleep(grace).await;
    tracing::warn!(
        "Requests still in flight after {}s; closing them",
        grace.as_secs()
    );
    Ok(())
}

async fn drive_connection(
    app: axum::Router,
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut make = app.into_make_service_with_connect_info::<SocketAddr>();
    std::future::poll_fn(|cx| Service::<SocketAddr>::poll_ready(&mut make, cx))
        .await
        .map_err(|e| format!("connection service not ready: {e}"))?;
    let service = make
        .call(peer)
        .await
        .map_err(|e| format!("connection service failed: {e}"))?;
    let service = hyper_util::service::TowerToHyperService::new(
        service.map_request(|request: hyper::Request<Incoming>| request.map(axum::body::Body::new)),
    );

    let io = TokioIo::new(stream);
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT);
    let connection = builder.serve_connection_with_upgrades(io, service);
    tokio::pin!(connection);

    tokio::select! {
        result = connection.as_mut() => {
            result.map_err(|e| e.to_string())
        }
        changed = shutdown.changed() => {
            if changed.is_err() || *shutdown.borrow() {
                connection.as_mut().graceful_shutdown();
            }
            connection.as_mut().await.map_err(|e| e.to_string())
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(e) = init_logging() {
        eprintln!("astrea-sda-api: {e}");
        return ExitCode::FAILURE;
    }
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("Startup failed: {e}");
            ExitCode::FAILURE
        }
    }
}
