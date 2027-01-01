//! Rate limiter tests.
//!
//! Everything here runs offline with injected time, except the `live_redis` module, which is
//! ignored unless asked for:
//! `REDIS_URL=redis://127.0.0.1:6379 cargo test --test ratelimit_tests -- --ignored`

use astrea_sda_api::services::ratelimit::{
    local::{Clock, LocalStore},
    middleware::client_address,
    Policy, RateLimitConfig, RateLimits,
};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A clock that only moves when told to.
#[derive(Clone, Default)]
struct ManualClock(Arc<AtomicU64>);

impl ManualClock {
    fn clock(&self) -> Clock {
        let millis = self.0.clone();
        Arc::new(move || Duration::from_millis(millis.load(Ordering::SeqCst)))
    }

    fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// The `n`th of many distinct addresses.
fn nth_ip(n: u32) -> IpAddr {
    IpAddr::V4((0x0a00_0000 + n).into())
}

fn config(pairs: &[(&str, &str)]) -> Result<RateLimitConfig, String> {
    RateLimitConfig::from_lookup(|k| {
        pairs
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, v)| v.to_string())
    })
}

// ── Configuration ───────────────────────────────────────────────────────────

#[test]
fn defaults_limit_auth_far_below_the_api_and_trust_no_proxy() {
    let c = config(&[]).unwrap();
    assert_eq!(
        c.api,
        Policy::SlidingWindow {
            limit: 100,
            window_secs: 60
        }
    );
    assert_eq!(
        c.auth,
        Policy::SlidingWindow {
            limit: 10,
            window_secs: 60
        }
    );
    assert_eq!(c.trusted_proxy_hops, 0);
    assert_eq!(c.key_prefix, "rl:");
    assert_eq!(c.redis_timeout, Duration::from_millis(250));
}

#[test]
fn every_setting_is_read() {
    let c = config(&[
        ("RATE_LIMIT_ALGORITHM", "token_bucket"),
        ("RATE_LIMIT_MAX", "50"),
        ("RATE_LIMIT_WINDOW_SECS", "100"),
        ("RATE_LIMIT_AUTH_MAX", "6"),
        ("RATE_LIMIT_AUTH_WINDOW_SECS", "120"),
        ("RATE_LIMIT_PREFIX", "myapp:"),
        ("RATE_LIMIT_TRUSTED_PROXY_HOPS", "2"),
        ("RATE_LIMIT_REDIS_TIMEOUT_MS", "40"),
    ])
    .unwrap();
    assert_eq!(
        c.api,
        Policy::TokenBucket {
            capacity: 50,
            refill_per_sec: 0.5
        }
    );
    assert_eq!(
        c.auth,
        Policy::TokenBucket {
            capacity: 6,
            refill_per_sec: 0.05
        }
    );
    assert_eq!(c.key_prefix, "myapp:");
    assert_eq!(c.trusted_proxy_hops, 2);
    assert_eq!(c.redis_timeout, Duration::from_millis(40));

    let c = config(&[
        ("RATE_LIMIT_ALGORITHM", "TOKEN_BUCKET"),
        ("RATE_LIMIT_REFILL_RATE", "5.0"),
    ])
    .unwrap();
    assert_eq!(
        c.api,
        Policy::TokenBucket {
            capacity: 100,
            refill_per_sec: 5.0
        }
    );
}

#[test]
fn set_but_invalid_values_stop_startup() {
    for (key, value) in [
        ("RATE_LIMIT_ALGORITHM", "INVALID_ALGORITHM"),
        ("RATE_LIMIT_ALGORITHM", "noop"),
        ("RATE_LIMIT_MAX", "not_a_number"),
        ("RATE_LIMIT_MAX", "0"),
        ("RATE_LIMIT_MAX", "-5"),
        ("RATE_LIMIT_WINDOW_SECS", "60s"),
        ("RATE_LIMIT_WINDOW_SECS", "0"),
        ("RATE_LIMIT_WINDOW_SECS", "86401"),
        ("RATE_LIMIT_REFILL_RATE", "nope"),
        ("RATE_LIMIT_REFILL_RATE", "0"),
        ("RATE_LIMIT_REFILL_RATE", "-1"),
        ("RATE_LIMIT_REFILL_RATE", "NaN"),
        ("RATE_LIMIT_REFILL_RATE", "inf"),
        ("RATE_LIMIT_REFILL_RATE", "1e-300"),
        ("RATE_LIMIT_AUTH_MAX", "0"),
        ("RATE_LIMIT_AUTH_MAX", "ten"),
        ("RATE_LIMIT_AUTH_WINDOW_SECS", "0"),
        ("RATE_LIMIT_TRUSTED_PROXY_HOPS", "-1"),
        ("RATE_LIMIT_TRUSTED_PROXY_HOPS", "true"),
        ("RATE_LIMIT_REDIS_TIMEOUT_MS", "0"),
        ("RATE_LIMIT_REDIS_TIMEOUT_MS", "60000"),
        ("RATE_LIMIT_TRUST_FORWARDED_FOR", "true"),
        ("TRUST_FORWARDED_FOR", "1"),
    ] {
        let error = config(&[(key, value)]).expect_err(&format!("{key}={value} was accepted"));
        assert!(error.contains(key), "{key}={value}: unhelpful {error:?}");
    }
}

#[tokio::test]
async fn an_unusable_redis_url_stops_startup() {
    assert!(RateLimits::new(config(&[]).unwrap(), Some("not a url")).is_err());
}

// ── In-process limiter ──────────────────────────────────────────────────────

const WINDOW: Policy = Policy::SlidingWindow {
    limit: 5,
    window_secs: 60,
};
const BUCKET: Policy = Policy::TokenBucket {
    capacity: 5,
    refill_per_sec: 0.5,
};

#[test]
fn limit_is_enforced_per_client() {
    for policy in [WINDOW, BUCKET] {
        let store = LocalStore::new(policy, 1024, ManualClock::default().clock());
        for used in 1..=5 {
            let d = store.check(ip("192.0.2.1"));
            assert!(d.allowed);
            assert_eq!((d.limit, d.remaining, d.retry_after), (5, 5 - used, None));
        }
        let d = store.check(ip("192.0.2.1"));
        assert!(!d.allowed);
        assert_eq!((d.limit, d.remaining), (5, 0));
        assert!(d.retry_after.is_some());
        assert!(store.check(ip("192.0.2.2")).allowed);
    }
}

#[test]
fn sliding_window_rolls_over_without_a_boundary_burst() {
    let time = ManualClock::default();
    let store = LocalStore::new(WINDOW, 1024, time.clock());
    let client = ip("192.0.2.1");
    let allowed_of = |n: usize| (0..n).filter(|_| store.check(client).allowed).count();

    time.advance(Duration::from_secs(59));
    assert_eq!(allowed_of(10), 5);

    // Two seconds on, in the next window: a fixed window would allow 5 more. The previous 5
    // still weigh 5 * 59/60 = 4.9, leaving room for 1.
    time.advance(Duration::from_secs(2));
    assert_eq!(allowed_of(10), 1);

    // Halfway through, the previous window weighs 2.5: 1 used, so 2 more reach 5.5.
    time.advance(Duration::from_secs(29));
    assert_eq!(allowed_of(10), 2);

    // Two idle windows later the client starts afresh.
    time.advance(Duration::from_secs(120));
    assert_eq!(allowed_of(10), 5);
}

#[test]
fn token_bucket_refills_at_its_rate_up_to_capacity() {
    let time = ManualClock::default();
    let store = LocalStore::new(BUCKET, 1024, time.clock());
    let client = ip("192.0.2.1");
    let allowed_of = |n: usize| (0..n).filter(|_| store.check(client).allowed).count();

    assert_eq!(allowed_of(10), 5);
    time.advance(Duration::from_secs(6));
    assert_eq!(allowed_of(10), 3);
    time.advance(Duration::from_secs(3600));
    assert_eq!(allowed_of(10), 5);
}

#[test]
fn a_client_that_honours_retry_after_is_let_in() {
    for policy in [
        WINDOW,
        BUCKET,
        Policy::SlidingWindow {
            limit: 1,
            window_secs: 1,
        },
        Policy::TokenBucket {
            capacity: 3,
            refill_per_sec: 0.3,
        },
    ] {
        let time = ManualClock::default();
        let store = LocalStore::new(policy, 1024, time.clock());
        let client = ip("192.0.2.1");
        time.advance(Duration::from_millis(17_300));
        for round in 0..50 {
            while store.check(client).allowed {}
            let wait = store.check(client).retry_after.unwrap();
            assert!(wait >= Duration::from_secs(1) && wait <= Duration::from_secs(121));
            time.advance(wait);
            assert!(
                store.check(client).allowed,
                "{policy:?} round {round}: refused after waiting {wait:?}"
            );
        }
    }
}

#[test]
fn memory_is_bounded_and_flooding_does_not_free_a_throttled_client() {
    for policy in [WINDOW, BUCKET] {
        let store = LocalStore::new(policy, 256, ManualClock::default().clock());
        let throttled = ip("192.0.2.1");
        while store.check(throttled).allowed {}

        for n in 0..50_000 {
            assert!(store.check(nth_ip(n)).allowed);
        }
        assert_eq!(store.len(), 256);
        assert!(!store.check(throttled).allowed);
    }
}

#[test]
fn concurrent_requests_cannot_overspend() {
    let store = LocalStore::new(
        Policy::SlidingWindow {
            limit: 100,
            window_secs: 60,
        },
        1024,
        ManualClock::default().clock(),
    );
    let allowed = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..100 {
                    if store.check(ip("192.0.2.1")).allowed {
                        allowed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    assert_eq!(allowed.into_inner(), 100);
}

// ── Client identity ─────────────────────────────────────────────────────────

mod identity {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    const PEER: &str = "10.0.0.7";

    fn client(forwarded: &[&[u8]], hops: usize) -> IpAddr {
        let mut headers = HeaderMap::new();
        for value in forwarded {
            headers.append("x-forwarded-for", HeaderValue::from_bytes(value).unwrap());
        }
        headers.insert("x-real-ip", HeaderValue::from_static("6.6.6.6"));
        client_address(&headers, ip(PEER), hops)
    }

    #[test]
    fn forwarded_headers_are_ignored_without_trusted_proxies() {
        assert_eq!(client(&[b"1.2.3.4"], 0), ip(PEER));
    }

    #[test]
    fn hops_count_from_the_right_past_spoofed_entries() {
        assert_eq!(client(&[b"203.0.113.9"], 1), ip("203.0.113.9"));
        assert_eq!(client(&[b"1.1.1.1, 203.0.113.9"], 1), ip("203.0.113.9"));
        assert_eq!(
            client(&[b"1.1.1.1, 203.0.113.9, 198.51.100.2"], 2),
            ip("203.0.113.9")
        );
        // A header sent twice is one list, in order.
        assert_eq!(
            client(&[b"1.1.1.1, 2.2.2.2", b"203.0.113.9"], 1),
            ip("203.0.113.9")
        );
        assert_eq!(client(&[b"1.1.1.1, 2.2.2.2", b"9.9.9.9"], 2), ip("2.2.2.2"));
        // Garbage from the client cannot hide the proxy's entry.
        assert_eq!(client(&[b"\xff\xfe,,;, 203.0.113.9"], 1), ip("203.0.113.9"));
    }

    #[test]
    fn missing_or_malformed_entries_fall_back_to_the_peer() {
        assert_eq!(client(&[], 1), ip(PEER));
        assert_eq!(client(&[b""], 1), ip(PEER));
        assert_eq!(client(&[b"1.1.1.1, unknown"], 1), ip(PEER));
        assert_eq!(client(&[b"1.1.1.1, "], 1), ip(PEER));
        // Fewer entries than proxies: the request did not come through all of them.
        assert_eq!(client(&[b"1.1.1.1"], 2), ip(PEER));
    }

    #[test]
    fn address_forms_of_one_client_are_one_client() {
        assert_eq!(client(&[b"203.0.113.9:4711"], 1), ip("203.0.113.9"));
        assert_eq!(client(&[b"::ffff:203.0.113.9"], 1), ip("203.0.113.9"));
        assert_eq!(client(&[b"2001:db8:1:2:aaaa::1"], 1), ip("2001:db8:1:2::"));
        assert_eq!(
            client(&[b"[2001:db8:1:2:bbbb::9]:443"], 1),
            ip("2001:db8:1:2::")
        );
        assert_ne!(client(&[b"2001:db8:1:3::1"], 1), ip("2001:db8:1:2::"));
    }
}

// ── Through the router ──────────────────────────────────────────────────────

mod http {
    use super::*;
    use astrea_sda_api::{
        auth::AuthState, build_router, config::ServerConfig, repository::SatelliteRepository,
    };
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Method, Request, StatusCode},
        response::Response,
        Router,
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;

    const AUTH_PATHS: [&str; 6] = [
        "/v1/auth/login",
        "/v1/auth/signup",
        "/v1/auth/token",
        "/api/v1/auth/login",
        "/api/v1/auth/signup",
        "/api/v1/auth/token",
    ];

    /// These requests carry no token, so getting past the limiter means a 401. It also shows
    /// that unauthenticated traffic is charged.
    const ADMITTED: StatusCode = StatusCode::UNAUTHORIZED;

    async fn app(settings: &[(&str, &str)], time: &ManualClock) -> Router {
        let limits = RateLimits::with_clock(config(settings).unwrap(), None, time.clock()).unwrap();
        build_router(
            SatelliteRepository::new(None).await,
            AuthState::development(),
            limits,
            &ServerConfig::from_env().unwrap(),
        )
        .unwrap()
    }

    async fn send(app: &Router, method: Method, path: &str, peer: &str) -> Response {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-forwarded-for", uuid::Uuid::new_v4().to_string())
            .body(Body::from("{}"))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(ip(peer), 5000)));
        app.clone().oneshot(req).await.unwrap()
    }

    fn header<'a>(response: &'a Response, name: &str) -> &'a str {
        response.headers()[name].to_str().unwrap()
    }

    #[tokio::test]
    async fn denied_requests_get_429_with_headers_and_json_until_the_window_passes() {
        let time = ManualClock::default();
        let app = app(&[("RATE_LIMIT_MAX", "3")], &time).await;
        let path = "/v1/satellites";

        for remaining in ["2", "1", "0"] {
            let ok = send(&app, Method::GET, path, "192.0.2.1").await;
            assert_eq!(ok.status(), ADMITTED);
            assert_eq!(header(&ok, "RateLimit-Limit"), "3");
            assert_eq!(header(&ok, "RateLimit-Remaining"), remaining);
            assert_eq!(header(&ok, "X-RateLimit-Algorithm"), "sliding_window");
            assert!(!ok.headers().contains_key("Retry-After"));
        }

        // The `/api/v1` alias is the same budget.
        let denied = send(&app, Method::GET, "/api/v1/satellites", "192.0.2.1").await;
        assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(header(&denied, "RateLimit-Limit"), "3");
        assert_eq!(header(&denied, "RateLimit-Remaining"), "0");
        assert_eq!(header(&denied, "X-RateLimit-Algorithm"), "sliding_window");
        let wait: u64 = header(&denied, "Retry-After").parse().unwrap();
        assert_eq!(wait, 61);
        let body = axum::body::to_bytes(denied.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"error": "Too Many Requests", "status": 429, "retryAfter": wait})
        );

        let other = send(&app, Method::GET, path, "192.0.2.2").await;
        assert_eq!(other.status(), ADMITTED);

        time.advance(Duration::from_secs(wait));
        let ok = send(&app, Method::GET, path, "192.0.2.1").await;
        assert_eq!(ok.status(), ADMITTED);
    }

    #[tokio::test]
    async fn credential_endpoints_share_one_strict_budget_apart_from_the_api() {
        let time = ManualClock::default();
        let settings = [("RATE_LIMIT_MAX", "20"), ("RATE_LIMIT_AUTH_MAX", "6")];
        let app = app(&settings, &time).await;

        for path in AUTH_PATHS {
            let r = send(&app, Method::POST, path, "192.0.2.1").await;
            assert_ne!(r.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
            assert_eq!(header(&r, "RateLimit-Limit"), "6", "{path}");
        }
        for path in AUTH_PATHS {
            let r = send(&app, Method::POST, path, "192.0.2.1").await;
            assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        }

        // The API budget is untouched, and `/auth/me` belongs to it.
        let r = send(&app, Method::GET, "/v1/auth/me", "192.0.2.1").await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(header(&r, "RateLimit-Remaining"), "19");
        for _ in 0..19 {
            let r = send(&app, Method::GET, "/v1/satellites", "192.0.2.1").await;
            assert_eq!(r.status(), ADMITTED);
        }
        let r = send(&app, Method::GET, "/v1/auth/me", "192.0.2.1").await;
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);

        // And a spent API budget does not lock a client out of logging in.
        for _ in 0..21 {
            send(&app, Method::GET, "/v1/satellites", "192.0.2.3").await;
        }
        let r = send(&app, Method::POST, "/v1/auth/login", "192.0.2.3").await;
        assert_ne!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn a_request_without_a_peer_address_is_refused() {
        let app = app(&[], &ManualClock::default()).await;
        let req = Request::get("/v1/satellites").body(Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}

// ── Redis failure and recovery, against a stand-in server ───────────────────

mod redis_failure {
    use super::*;
    use std::sync::atomic::AtomicU8;
    use std::time::Instant;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// Closes every connection.
    const DOWN: u8 = 0;
    /// Reads commands and never replies.
    const HUNG: u8 = 1;
    /// Answers; every rate limit script reports the client as over its limit.
    const DENYING: u8 = 2;

    async fn fake_redis(mode: Arc<AtomicU8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, mode.clone()));
            }
        });
        url
    }

    async fn serve(stream: TcpStream, mode: Arc<AtomicU8>) -> std::io::Result<()> {
        let mut stream = BufReader::new(stream);
        while let Some(command) = read_command(&mut stream).await? {
            match mode.load(Ordering::SeqCst) {
                DOWN => return Ok(()),
                HUNG => continue,
                _ if command.eq_ignore_ascii_case("EVALSHA") => {
                    stream.write_all(b"*4\r\n:0\r\n:0\r\n:3\r\n:0\r\n").await?;
                }
                _ => stream.write_all(b"+OK\r\n").await?,
            }
        }
        Ok(())
    }

    /// Reads one RESP command and returns its name.
    async fn read_command(stream: &mut BufReader<TcpStream>) -> std::io::Result<Option<String>> {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        let args: usize = line.trim()[1..].parse().unwrap();
        let mut name = None;
        for _ in 0..args {
            line.clear();
            stream.read_line(&mut line).await?;
            let mut arg = vec![0; line.trim()[1..].parse::<usize>().unwrap() + 2];
            stream.read_exact(&mut arg).await?;
            name.get_or_insert_with(|| String::from_utf8_lossy(&arg).trim().to_string());
        }
        Ok(name)
    }

    /// Waits until a fresh client is denied, which only the stand-in server does.
    async fn wait_until_redis_decides(
        limits: &RateLimits,
        clients: &mut impl Iterator<Item = u32>,
    ) {
        let started = Instant::now();
        while limits
            .api
            .as_ref()
            .unwrap()
            .check(nth_ip(clients.next().unwrap()))
            .await
            .allowed
        {
            assert!(started.elapsed() < Duration::from_secs(20), "no recovery");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn limits_hold_while_redis_is_down_or_hung_and_redis_is_picked_up_again() {
        let mode = Arc::new(AtomicU8::new(DOWN));
        let url = fake_redis(mode.clone()).await;
        let settings = config(&[
            ("RATE_LIMIT_MAX", "3"),
            ("RATE_LIMIT_REDIS_TIMEOUT_MS", "100"),
        ])
        .unwrap();
        let limits =
            RateLimits::with_clock(settings, Some(&url), ManualClock::default().clock()).unwrap();
        let api = limits.api.clone().unwrap();
        let mut clients = 100..;

        // Down at boot.
        let allowed_locally = |client: IpAddr| {
            let api = api.clone();
            async move {
                let mut allowed = 0;
                for _ in 0..10 {
                    allowed += u32::from(api.check(client).await.allowed);
                }
                allowed
            }
        };
        assert_eq!(allowed_locally(nth_ip(1)).await, 3);

        // Comes up: its decisions are used without a restart.
        mode.store(DENYING, Ordering::SeqCst);
        wait_until_redis_decides(&limits, &mut clients).await;

        // Hangs with a connection open: one bounded wait, then no waiting, limits still on.
        mode.store(HUNG, Ordering::SeqCst);
        let started = Instant::now();
        assert_eq!(allowed_locally(nth_ip(2)).await, 3);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");

        // Answers again.
        mode.store(DENYING, Ordering::SeqCst);
        wait_until_redis_decides(&limits, &mut clients).await;
    }

    #[tokio::test]
    async fn losing_redis_does_not_refill_a_spent_budget() {
        let mode = Arc::new(AtomicU8::new(DENYING));
        let url = fake_redis(mode.clone()).await;
        let limits = RateLimits::with_clock(
            config(&[("RATE_LIMIT_MAX", "3")]).unwrap(),
            Some(&url),
            ManualClock::default().clock(),
        )
        .unwrap();
        wait_until_redis_decides(&limits, &mut (100..)).await;
        let api = limits.api.clone().unwrap();
        for _ in 0..3 {
            assert!(!api.check(nth_ip(1)).await.allowed);
        }
        mode.store(DOWN, Ordering::SeqCst);
        for _ in 0..5 {
            assert!(!api.check(nth_ip(1)).await.allowed);
        }
    }
}

// ── Live Redis ──────────────────────────────────────────────────────────────

mod live_redis {
    use super::*;
    use std::time::Instant;

    /// Two replicas sharing one Redis must allow one budget between them.
    async fn replicas_share_a_budget(algorithm: &str) {
        let url = std::env::var("REDIS_URL").expect("REDIS_URL must point at a live Redis");
        let prefix = format!("test:{}:", uuid::Uuid::new_v4());
        let settings = config(&[
            ("RATE_LIMIT_ALGORITHM", algorithm),
            ("RATE_LIMIT_MAX", "5"),
            ("RATE_LIMIT_WINDOW_SECS", "3600"),
            ("RATE_LIMIT_PREFIX", &prefix),
            ("RATE_LIMIT_REDIS_TIMEOUT_MS", "2000"),
        ])
        .unwrap();
        let replica = || {
            RateLimits::new(settings.clone(), Some(&url))
                .unwrap()
                .api
                .unwrap()
        };
        let (a, b) = (replica(), replica());

        // Both are connected once B sees what A spent on a client B has never met.
        let started = Instant::now();
        for n in 100.. {
            a.check(nth_ip(n)).await;
            if b.check(nth_ip(n)).await.remaining == 3 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "not shared");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let client = nth_ip(1);
        for (replica, remaining) in [(&a, 4), (&b, 3), (&a, 2), (&b, 1), (&a, 0)] {
            let d = replica.check(client).await;
            assert!(d.allowed);
            assert_eq!((d.limit, d.remaining), (5, remaining));
        }
        for replica in [&a, &b] {
            let d = replica.check(client).await;
            assert!(!d.allowed);
            assert_eq!(d.remaining, 0);
            assert!(d.retry_after.unwrap() >= Duration::from_secs(1));
        }
    }

    #[tokio::test]
    #[ignore = "needs a live Redis at REDIS_URL"]
    async fn sliding_window_is_shared_between_replicas() {
        replicas_share_a_budget("SLIDING_WINDOW").await;
    }

    #[tokio::test]
    #[ignore = "needs a live Redis at REDIS_URL"]
    async fn token_bucket_is_shared_between_replicas() {
        replicas_share_a_budget("TOKEN_BUCKET").await;
    }
}
