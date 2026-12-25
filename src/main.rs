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
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::Notify;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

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

    let stopping = Arc::new(Notify::new());
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let stopping = stopping.clone();
        async move {
            shutdown_signal().await;
            tracing::info!("Shutdown requested: no new connections, draining requests in flight");
            stopping.notify_one();
        }
    });
    let grace = config.shutdown_grace;
    tokio::select! {
        result = server => result.map_err(|e| format!("server error: {e}")),
        () = async { stopping.notified().await; tokio::time::sleep(grace).await } => {
            tracing::warn!("Requests still in flight after {}s; closing them", grace.as_secs());
            Ok(())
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
