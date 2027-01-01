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
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::future::Future;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Semaphore};
use tower::{Service, ServiceExt};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Longest a connection may take to send a complete request head. It also runs while a keep-alive
/// connection is idle, so it has to outlast the idle timeout of a load balancer (60 s on AWS ALB):
/// if this side closed first, a request already on its way would become a 502.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(75);
/// Accepted sockets beyond this are dropped. Each one can hold a database connection.
const MAX_CONNECTIONS: usize = 256;
/// Pause after an accept that failed for want of a resource, such as file descriptors.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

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
    serve(listener, app, shutdown_signal(), grace, HEADER_READ_TIMEOUT).await;
    Ok(())
}

/// Accepts connections until `shutdown`, then waits at most `grace` for them to finish.
/// The request-header timer and the connection cap live here because `axum::serve` exposes neither.
async fn serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    grace: Duration,
    header_timeout: Duration,
) {
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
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
                    // The peer gave up before it was accepted.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    // Out of file descriptors or memory: existing requests will free some.
                    Err(e) => {
                        tracing::error!("accept failed, retrying: {e}");
                        tokio::time::sleep(ACCEPT_RETRY).await;
                        continue;
                    }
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
                    if let Err(e) = drive_connection(app, stream, peer, shutdown_rx, header_timeout).await {
                        tracing::debug!(%peer, "connection closed: {e}");
                    }
                });
            }
        }
    }

    drop(listener);
    // Every connection holds a permit until it has finished.
    let drained = permits.acquire_many(MAX_CONNECTIONS as u32);
    if tokio::time::timeout(grace, drained).await.is_err() {
        tracing::warn!(
            "Connections still open after {}s; closing them",
            grace.as_secs()
        );
    }
}

async fn drive_connection(
    app: axum::Router,
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
    header_timeout: Duration,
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

    // HTTP/1 only: detecting the version waits for the first bytes without any timer, so a silent
    // socket would keep its place under the connection cap for ever.
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(TokioIo::new(stream), service);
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;

    const LONG: Duration = Duration::from_secs(30);

    async fn start(
        app: axum::Router,
        header_timeout: Duration,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let shutdown = async move {
            let _ = stopped.await;
        };
        let server = tokio::spawn(serve(listener, app, shutdown, LONG, header_timeout));
        (addr, stop, server)
    }

    #[tokio::test]
    async fn sockets_that_never_send_a_request_are_closed() {
        let (addr, _stop, _server) = start(axum::Router::new(), Duration::from_millis(200)).await;
        // Nothing at all, and the start of an HTTP/2 preface.
        for sent in ["", "PRI * HTTP/2"] {
            let mut socket = TcpStream::connect(addr).await.unwrap();
            socket.write_all(sent.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut answer))
                .await
                .unwrap_or_else(|_| panic!("socket still open after sending {sent:?}"))
                .ok();
        }
    }

    #[tokio::test]
    async fn shutdown_finishes_the_request_in_flight_and_then_returns_at_once() {
        let (entered_tx, mut entered) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new().route(
            "/slow",
            get(move || async move {
                let _ = entered_tx.send(()).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                "done"
            }),
        );
        let (addr, stop, server) = start(app, LONG).await;
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        entered.recv().await.unwrap();

        let asked = Instant::now();
        stop.send(()).unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        assert!(answer.ends_with("done"), "{answer}");
        server.await.unwrap();
        assert!(asked.elapsed() < Duration::from_secs(10));
        assert!(TcpStream::connect(addr).await.is_err());
    }
}
