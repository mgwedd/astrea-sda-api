use astrea_sda_api::{
    config::{RoleQuota, ServerConfig},
    error::AppError,
    services::compute::{AstreaComputeEngine, EngineError},
};
use axum::{http::StatusCode, response::IntoResponse};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[test]
fn test_server_config_defaults_and_env_parsing() {
    let config = ServerConfig::from_env().unwrap();
    // Default safe footprint when ENV vars are omitted (3 express, 1 heavy)
    assert_eq!(config.express_cores, 3);
    assert_eq!(config.heavy_cores, 1);
    assert_eq!(config.compute_job_quota.for_role("viewer"), 5);
    assert_eq!(config.compute_job_quota.for_role("admin"), 50);
}

#[test]
fn test_complexity_gatekeeper_rejection_and_estimation() {
    // Five release-build measurements of the 60 s conjunction screen, in milliseconds.
    // The estimate must accept or refuse with the 20 s cap and stay within a factor of two.
    let rows = [
        (2000, 6.0 / 24.0, 8_090.0, true),
        (5000, 1.0 / 24.0, 8_400.0, true),
        (600, 3.0, 15_200.0, true),
        (600, 1.0, 4_330.0, true),
        (2000, 1.0, 33_960.0, false),
    ];
    for (n, days, measured_ms, accept) in rows {
        let est = AstreaComputeEngine::estimate_complexity(n, days, 60.0);
        let ratio = |ms: u64| ms as f64 / measured_ms;
        match (accept, est) {
            (true, Ok(ms)) => assert!(
                (0.5..=2.0).contains(&ratio(ms)),
                "{n} sats / {days} d estimated {ms} ms against {measured_ms}"
            ),
            (false, Err(err)) => {
                let msg = err.to_string();
                assert!(msg.contains("20000ms"), "{msg}");
                assert_eq!(
                    err.into_response().status(),
                    StatusCode::UNPROCESSABLE_ENTITY
                );
            }
            (true, Err(err)) => panic!("{n} sats / {days} d was refused: {err}"),
            (false, Ok(ms)) => panic!("{n} sats / {days} d was accepted at {ms} ms"),
        }
    }
}

#[tokio::test]
async fn run_executes_on_rayon_express_pool_and_returns_inner_error_untouched() {
    let engine = AstreaComputeEngine::new(&ServerConfig::from_env().unwrap());
    let name = engine
        .run(1, "u".into(), "viewer".into(), |_| -> Result<String, ()> {
            Ok(std::thread::current().name().unwrap_or("").to_string())
        })
        .await
        .unwrap()
        .unwrap();
    assert!(name.starts_with("rayon-express-"), "{name}");

    let heavy = engine
        .run(
            10_000,
            "u".into(),
            "viewer".into(),
            |_| -> Result<String, ()> {
                Ok(std::thread::current().name().unwrap_or("").to_string())
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(heavy.starts_with("rayon-heavy-"), "{heavy}");

    let inner = engine
        .run(
            1,
            "u".into(),
            "viewer".into(),
            |_| -> Result<(), &'static str> { Err("bad") },
        )
        .await
        .unwrap();
    assert_eq!(inner, Err("bad"));
}

fn block_until_cancelled(
    started: Arc<AtomicUsize>,
    stopped: Arc<AtomicUsize>,
) -> impl FnOnce(tokio_util::sync::CancellationToken) -> Result<(), ()> + Send + 'static {
    move |token| {
        started.fetch_add(1, Ordering::SeqCst);
        while !token.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        stopped.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn wait_for(cond: impl Fn() -> bool) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("condition not reached in 2 s");
}

#[tokio::test]
async fn user_quota_rejects_instead_of_queueing_and_evicts_idle_users() {
    // More express slots than the 5 held jobs, so the other callers reach the quota check.
    let engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 10,
        compute_job_quota: RoleQuota::parse("default=5,admin=50").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));

    // Hold the user's 3 slots with jobs that run until cancelled.
    let held: Vec<_> = (0..5)
        .map(|_| {
            let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
            tokio::spawn(async move {
                e.run(1, "u".into(), "viewer".into(), block_until_cancelled(s, d))
                    .await
            })
        })
        .collect();
    wait_for(|| started.load(Ordering::SeqCst) == 5).await;

    let over = engine
        .run(1, "u".into(), "viewer".into(), |_| Ok::<_, ()>(()))
        .await;
    assert_eq!(over.err(), Some(EngineError::QuotaExceeded));

    // Another user is unaffected, and the same id as admin has its own, 10x larger quota.
    assert!(engine
        .run(1, "other".into(), "viewer".into(), |_| Ok::<_, ()>(()))
        .await
        .is_ok());
    assert!(engine
        .run(1, "u".into(), "admin".into(), |_| Ok::<_, ()>(()))
        .await
        .is_ok());

    // Dropping the callers cancels the jobs, frees the slots and evicts the idle users.
    for h in &held {
        h.abort();
    }
    wait_for(|| stopped.load(Ordering::SeqCst) == 5).await;
    wait_for(|| engine.user_limits.is_empty()).await;
}

#[tokio::test]
async fn dropping_the_caller_cancels_a_running_job() {
    let engine = AstreaComputeEngine::new(&ServerConfig::from_env().unwrap());
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
    let h = tokio::spawn(async move {
        e.run(1, "u".into(), "viewer".into(), block_until_cancelled(s, d))
            .await
    });
    wait_for(|| started.load(Ordering::SeqCst) == 1).await;
    assert_eq!(stopped.load(Ordering::SeqCst), 0);
    h.abort();
    wait_for(|| stopped.load(Ordering::SeqCst) == 1).await;
}

#[tokio::test]
async fn admin_quota_comes_from_its_own_role_entry() {
    // Enough express slots that only the per-user quota can reject.
    let engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 60,
        compute_job_quota: RoleQuota::parse("default=5,admin=50").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let held: Vec<_> = (0..50)
        .map(|_| {
            let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
            tokio::spawn(async move {
                e.run(1, "a".into(), "admin".into(), block_until_cancelled(s, d))
                    .await
            })
        })
        .collect();
    wait_for(|| started.load(Ordering::SeqCst) == 50).await;

    let over = engine
        .run(1, "a".into(), "admin".into(), |_| Ok::<_, ()>(()))
        .await;
    assert_eq!(over.err(), Some(EngineError::QuotaExceeded));

    for h in &held {
        h.abort();
    }
    wait_for(|| stopped.load(Ordering::SeqCst) == 50).await;
    wait_for(|| engine.user_limits.is_empty()).await;
}

#[tokio::test]
async fn user_quota_follows_config() {
    let engine = AstreaComputeEngine::new(&ServerConfig {
        compute_job_quota: RoleQuota::parse("default=1").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
    let h = tokio::spawn(async move {
        e.run(1, "u".into(), "viewer".into(), block_until_cancelled(s, d))
            .await
    });
    wait_for(|| started.load(Ordering::SeqCst) == 1).await;
    let over = engine
        .run(1, "u".into(), "viewer".into(), |_| Ok::<_, ()>(()))
        .await;
    assert_eq!(over.err(), Some(EngineError::QuotaExceeded));
    h.abort();
}

#[test]
fn role_quota_parses_and_rejects_malformed_specs() {
    let q = RoleQuota::parse(" default=2, Editor=10 ,admin=50").unwrap();
    assert_eq!(q.for_role("viewer"), 2);
    assert_eq!(q.for_role("unknown-role"), 2);
    assert_eq!(q.for_role("editor"), 10);
    assert_eq!(q.for_role("EDITOR"), 10);
    assert_eq!(q.for_role("admin"), 50);

    // No `default` entry means 5; an empty spec is all defaults.
    assert_eq!(RoleQuota::parse("admin=7").unwrap().for_role("viewer"), 5);
    assert_eq!(
        RoleQuota::parse("").unwrap(),
        RoleQuota::parse("default=5").unwrap()
    );

    for bad in [
        "admin=0",
        "editor=x",
        "viewer",
        "=3",
        "admin=-1",
        "admin=5,oops",
    ] {
        assert!(RoleQuota::parse(bad).is_err(), "{bad} should be rejected");
    }
}

fn instant() -> impl FnOnce(tokio_util::sync::CancellationToken) -> Result<(), ()> + Send + 'static
{
    |_| Ok(())
}

#[tokio::test]
async fn full_pool_turns_callers_away_after_the_queue_wait_instead_of_hanging() {
    let mut engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 1,
        compute_job_quota: RoleQuota::parse("default=5").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    engine.queue_wait = std::time::Duration::from_millis(100);
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
    let hog = tokio::spawn(async move {
        e.run(1, "a".into(), "viewer".into(), block_until_cancelled(s, d))
            .await
    });
    wait_for(|| started.load(Ordering::SeqCst) == 1).await;

    let t0 = std::time::Instant::now();
    let err = engine
        .run(1, "b".into(), "viewer".into(), instant())
        .await
        .unwrap_err();
    assert_eq!(err, EngineError::CapacityFull);
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    // The turned-away caller released its user slot.
    wait_for(|| engine.user_limits.len() == 1).await;
    hog.abort();
}

#[test]
fn engine_failures_map_to_distinct_statuses() {
    for (error, status) in [
        (EngineError::QuotaExceeded, StatusCode::TOO_MANY_REQUESTS),
        (EngineError::CapacityFull, StatusCode::SERVICE_UNAVAILABLE),
        (EngineError::TimedOut, StatusCode::GATEWAY_TIMEOUT),
        (
            EngineError::WorkerPanicked,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            EngineError::TooCostly(300_001),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            AppError::from(error.clone()).into_response().status(),
            status,
            "{error}"
        );
    }
}

#[tokio::test]
async fn panicking_job_fails_only_its_own_request() {
    let engine = AstreaComputeEngine::new(&ServerConfig::from_env().unwrap());
    for estimated_ms in [1, 10_000] {
        let panicked = engine
            .run(estimated_ms, "u".into(), "viewer".into(), |_| {
                if true {
                    panic!("boom");
                }
                Ok::<(), ()>(())
            })
            .await;
        assert_eq!(panicked.err(), Some(EngineError::WorkerPanicked));

        // The process, the pool and the user's slot all survived.
        let next = engine
            .run(estimated_ms, "u".into(), "viewer".into(), |_| {
                Ok::<_, ()>(7)
            })
            .await;
        assert_eq!(next, Ok(Ok(7)));
    }
    wait_for(|| engine.user_limits.is_empty()).await;
}

#[tokio::test]
async fn slots_stay_taken_until_an_abandoned_job_really_stops() {
    let engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 1,
        ..ServerConfig::from_env().unwrap()
    });
    let (started, finish) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (e, s, f) = (engine.clone(), started.clone(), finish.clone());
    // Ignores its cancel token, as most propagation routines do.
    let caller = tokio::spawn(async move {
        e.run(1, "u".into(), "viewer".into(), move |_| {
            s.fetch_add(1, Ordering::SeqCst);
            while f.load(Ordering::SeqCst) == 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok::<_, ()>(())
        })
        .await
    });
    wait_for(|| started.load(Ordering::SeqCst) == 1).await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    assert_eq!(engine.express_limit.available_permits(), 0);
    let over = engine.run(1, "u".into(), "viewer".into(), instant()).await;
    assert_eq!(over.err(), Some(EngineError::QuotaExceeded));

    finish.store(1, Ordering::SeqCst);
    wait_for(|| engine.express_limit.available_permits() == 1).await;
    wait_for(|| engine.user_limits.is_empty()).await;
}

#[tokio::test]
async fn job_cancelled_while_queued_never_starts() {
    let engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 1,
        ..ServerConfig::from_env().unwrap()
    });
    // Occupy the only thread directly, so the job is admitted but cannot start.
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    engine.express_pool.spawn(move || {
        let _ = blocked.recv();
    });

    let ran = Arc::new(AtomicUsize::new(0));
    let (e, r) = (engine.clone(), ran.clone());
    let caller = tokio::spawn(async move {
        e.run(1, "u".into(), "viewer".into(), move |_| {
            r.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(())
        })
        .await
    });
    wait_for(|| engine.express_limit.available_permits() == 0).await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    release.send(()).unwrap();
    wait_for(|| engine.express_limit.available_permits() == 1).await;
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_user_cannot_hold_more_jobs_than_the_lane_has_slots() {
    // Role quota 5, but only one heavy slot.
    let engine = AstreaComputeEngine::new(&ServerConfig {
        heavy_cores: 1,
        compute_job_quota: RoleQuota::parse("default=5").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    let (started, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (e, s, d) = (engine.clone(), started.clone(), stopped.clone());
    let hog = tokio::spawn(async move {
        e.run(
            10_000,
            "u".into(),
            "viewer".into(),
            block_until_cancelled(s, d),
        )
        .await
    });
    wait_for(|| started.load(Ordering::SeqCst) == 1).await;

    let second_heavy = engine
        .run(10_000, "u".into(), "viewer".into(), instant())
        .await;
    assert_eq!(second_heavy.err(), Some(EngineError::QuotaExceeded));
    // The express lane is still open to the same user.
    assert!(engine
        .run(1, "u".into(), "viewer".into(), instant())
        .await
        .is_ok());
    hog.abort();
}

#[tokio::test]
async fn job_over_the_cost_limit_is_refused_before_it_runs() {
    let engine = AstreaComputeEngine::new(&ServerConfig::from_env().unwrap());
    let refused = engine
        .run(300_001, "u".into(), "viewer".into(), instant())
        .await;
    assert_eq!(refused.err(), Some(EngineError::TooCostly(300_001)));

    for days in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(
            matches!(
                AstreaComputeEngine::estimate_complexity(100, days, 60.0),
                Err(AppError::BadRequest(_))
            ),
            "{days} days"
        );
    }
}

#[tokio::test]
async fn concurrent_hammering_never_exceeds_the_quota_and_leaves_no_residue() {
    const QUOTA: usize = 2;
    let engine = AstreaComputeEngine::new(&ServerConfig {
        express_cores: 8,
        compute_job_quota: RoleQuota::parse("default=2").unwrap(),
        ..ServerConfig::from_env().unwrap()
    });
    let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (accepted, rejected) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut tasks = Vec::new();
    for i in 0..400 {
        let (e, run, pk) = (engine.clone(), running.clone(), peak.clone());
        let (acc, rej) = (accepted.clone(), rejected.clone());
        let user = format!("u{}", i % 3);
        tasks.push(tokio::spawn(async move {
            let res = e
                .run(1, user, "viewer".into(), move |_| -> Result<(), ()> {
                    let now = run.fetch_add(1, Ordering::SeqCst) + 1;
                    pk.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                    run.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await;
            match res {
                Ok(_) => acc.fetch_add(1, Ordering::SeqCst),
                Err(EngineError::QuotaExceeded) => rej.fetch_add(1, Ordering::SeqCst),
                Err(m) => panic!("unexpected engine error: {m}"),
            };
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    // 3 users x QUOTA is the most that can ever run at once.
    assert!(
        peak.load(Ordering::SeqCst) <= 3 * QUOTA,
        "peak {}",
        peak.load(Ordering::SeqCst)
    );
    assert!(accepted.load(Ordering::SeqCst) > 0 && rejected.load(Ordering::SeqCst) > 0);
    assert_eq!(
        accepted.load(Ordering::SeqCst) + rejected.load(Ordering::SeqCst),
        400
    );
    wait_for(|| engine.user_limits.is_empty()).await;
}

#[test]
fn quota_role_uses_the_same_aliases_as_role_level() {
    let claims = |role: &str| -> astrea_sda_api::auth::claims::Claims {
        serde_json::from_value(serde_json::json!({"sub": "u", "exp": 0, "iat": 0, "role": role}))
            .unwrap()
    };
    for (role, canonical) in [
        ("superuser", "admin"),
        ("Admin", "admin"),
        ("operator", "editor"),
        ("reader", "viewer"),
        ("custom-role", "custom-role"),
    ] {
        assert_eq!(claims(role).canonical_role(), canonical, "{role}");
    }
    let q = RoleQuota::parse("default=5,admin=50").unwrap();
    assert_eq!(q.for_role(&claims("superuser").canonical_role()), 50);
}

#[tokio::test]
async fn routed_handlers_return_4xx_on_invalid_inputs_not_500() {
    use astrea_sda_api::{create_router, repository::SatelliteRepository};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    use uuid::Uuid;

    let app = create_router(SatelliteRepository::new(None).await);

    // Login as admin
    let login_req = Request::builder()
        .method("POST")
        .uri("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"email": "admin@astrea.local", "password": "password123"})
                .to_string(),
        ))
        .unwrap();
    let res = app.clone().oneshot(login_req).await.unwrap();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let token = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let missing_id = Uuid::new_v4();
    let missing_id2 = Uuid::new_v4();

    // Endpoints routed through compute engine must return 404 on missing satellite, not 500:
    for uri in [
        format!("/v1/satellites/{missing_id}/state"),
        format!("/v1/satellites/{missing_id}/decay-risk"),
        format!("/v1/satellites/{missing_id}/illumination?lat=40&lon=-75"),
        format!("/v1/satellites/{missing_id}/doppler?center_freq_hz=437500000&lat=40&lon=-75"),
        format!("/v1/satellites/{missing_id}/relative-motion?target_id={missing_id2}"),
        format!("/v1/satellites/{missing_id}/next-visible?lat=40&lon=-75"),
    ] {
        let req = Request::builder()
            .method("GET")
            .uri(&uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status().as_u16(), 404, "URI: {uri}");
    }
}
