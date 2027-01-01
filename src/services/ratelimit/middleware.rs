//! Axum middleware: identifies the client, charges its budget, answers 429 when it is spent.

use super::{RateLimitDecision, RouteLimiter};
use axum::http::request::Parts;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

/// Client address stored by the rate limiter for audit records.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedClient(pub IpAddr);

/// The address to write on an audit line: the one the rate limiter charged, else the socket peer.
pub fn client_for_audit(parts: &Parts) -> String {
    if let Some(ResolvedClient(address)) = parts.extensions.get::<ResolvedClient>() {
        return address.to_string();
    }
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The address a request is charged to.
///
/// Each trusted proxy appends the address it received the connection from to `X-Forwarded-For`,
/// so with `trusted_proxy_hops` proxies the client is that many entries from the right. Entries
/// further left are whatever the client sent and are never read. If the entry is missing or not
/// an address, the request is charged to the socket peer.
pub fn client_address(headers: &HeaderMap, peer: IpAddr, trusted_proxy_hops: usize) -> IpAddr {
    rate_limit_unit(forwarded_client(headers, trusted_proxy_hops).unwrap_or(peer))
}

fn forwarded_client(headers: &HeaderMap, trusted_proxy_hops: usize) -> Option<IpAddr> {
    let from_right = trusted_proxy_hops.checked_sub(1)?;
    // Repeated headers are one list in order. Split as bytes: a client could otherwise make the
    // whole value unreadable with one non-ASCII byte and be charged as the proxy.
    let entry = headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .flat_map(|value| value.as_bytes().rsplit(|&b| b == b','))
        .nth(from_right)?;
    let entry = std::str::from_utf8(entry).ok()?.trim();
    // Some load balancers append `address:port`.
    entry
        .parse::<IpAddr>()
        .or_else(|_| entry.parse::<SocketAddr>().map(|a| a.ip()))
        .ok()
}

/// IPv6 hosts are given a whole /64 and can use any address in it, so the /64 is the client.
fn rate_limit_unit(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        v4 => v4,
    }
}

/// Charges each request to the client's budget in `limiter`.
pub async fn rate_limit_layer(
    State(limiter): State<RouteLimiter>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(limiter) = limiter else {
        if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied()
        {
            req.extensions_mut().insert(ResolvedClient(peer.ip()));
        }
        return next.run(req).await;
    };
    let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        // Only possible if the server is started without connect info. Refusing is the one
        // answer that neither lifts the limit nor charges every client to one budget.
        tracing::error!(
            "rate limiter: no peer address; serve with into_make_service_with_connect_info"
        );
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, None);
    };

    let client = client_address(req.headers(), peer.ip(), limiter.trusted_proxy_hops);
    req.extensions_mut().insert(ResolvedClient(client));
    let decision = limiter.check(client).await;
    let mut response = if decision.allowed {
        next.run(req).await
    } else {
        tracing::debug!(%client, "rate limit exceeded");
        error_response(StatusCode::TOO_MANY_REQUESTS, decision.retry_after)
    };
    set_headers(
        &decision,
        limiter.policy().algorithm_name(),
        response.headers_mut(),
    );
    response
}

fn error_response(status: StatusCode, retry_after: Option<std::time::Duration>) -> Response {
    let mut body = json!({
        "error": status.canonical_reason(),
        "status": status.as_u16(),
    });
    if let Some(wait) = retry_after {
        body["retryAfter"] = wait.as_secs().into();
    }
    (status, Json(body)).into_response()
}

fn set_headers(decision: &RateLimitDecision, algorithm: &'static str, headers: &mut HeaderMap) {
    headers.insert("ratelimit-limit", decision.limit.into());
    headers.insert("ratelimit-remaining", decision.remaining.into());
    headers.insert("x-ratelimit-algorithm", HeaderValue::from_static(algorithm));
    if let Some(wait) = decision.retry_after {
        headers.insert(header::RETRY_AFTER, wait.as_secs().into());
    }
}
