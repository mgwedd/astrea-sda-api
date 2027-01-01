pub mod auth;
pub mod cache;
pub mod config;
pub mod error;
pub mod handlers;
pub mod http;
pub mod models;
pub mod pagination;
mod redis_link;
pub mod repository;
pub mod services;
pub mod viewer;

use axum::{
    http::{header::CACHE_CONTROL, HeaderValue},
    response::Redirect,
    routing::{get, post},
    Router,
};
use config::ServerConfig;
use repository::SatelliteRepository;
use services::ratelimit::RateLimits;
use tower_http::set_header::SetResponseHeaderLayer;
use utoipa::{
    openapi::security::{Http, HttpAuthScheme, SecurityScheme},
    Modify, OpenApi,
};
use utoipa_swagger_ui::SwaggerUi;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearer_auth",
                SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
            );
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        http::health,
        http::ready,
        auth::signup_handler,
        auth::login_handler,
        auth::token_exchange_handler,
        auth::me_handler,
        handlers::satellite_handler::create_satellite,
        handlers::satellite_handler::list_satellites,
        handlers::satellite_handler::get_satellite,
        handlers::satellite_handler::update_satellite,
        handlers::satellite_handler::delete_satellite,
        handlers::satellite_handler::trigger_pipeline_sync,
        handlers::satellite_handler::get_overhead,
        handlers::satellite_handler::get_next_visible,
        handlers::satellite_handler::get_satellite_passes,
        handlers::satellite_handler::get_relative_motion,
        handlers::satellite_handler::get_satellite_state,
        handlers::satellite_handler::get_satellite_decay_risk,
        handlers::satellite_handler::get_decay_watch,
        handlers::satellite_handler::get_ground_track,
        handlers::satellite_handler::get_satellite_illumination,
        handlers::satellite_handler::get_satellite_doppler,
        handlers::satellite_handler::get_satellite_maneuvers,
        handlers::satellite_handler::detect_satellite_anomalies,
        handlers::satellite_handler::get_solar_transits,
        handlers::satellite_handler::get_lunar_transits,
        handlers::satellite_handler::search_conjunctions,
        handlers::satellite_handler::calculate_collision_probability,
        handlers::satellite_handler::transform_elements,
        handlers::satellite_handler::transform_frames,
        handlers::satellite_handler::create_scene,
        handlers::sensor_handler::schedule_sensor_network_handler,
        handlers::sensor_handler::evaluate_sensor_passes_handler,
    ),
    components(
        schemas(
            auth::UserRole,
            auth::Claims,
            auth::CnfClaim,
            auth::SignupRequest,
            auth::LoginRequest,
            auth::ClientAssertionRequest,
            auth::AuthResponse,
            auth::SignupPendingResponse,
            models::Satellite,
            models::Tle,
            models::CreateSatelliteDto,
            models::UpdateSatelliteDto,
            models::OverheadResponse,
            handlers::satellite_handler::NextVisiblePassResult,
            models::SatellitePass,
            models::PassScheduleResponse,
            models::RelativeMotionPoint,
            models::RelativeMotionResponse,
            models::KeplerianElements,
            models::SatelliteStateResponse,
            models::SatelliteDecayRiskResponse,
            models::DecayWatchResponse,
            models::CollisionProbabilityRequest,
            models::CollisionProbabilityResponse,
            models::GroundTrackResponse,
            models::GroundTrackPoint,
            models::GeoJsonFeature,
            models::GeoJsonGeometry,
            models::IlluminationResponse,
            models::LightingState,
            models::ObserverTwilightState,
            models::DopplerResponse,
            models::ManeuversResponse,
            models::DetectedManeuver,
            models::ManeuverType,
            models::AnomalyDetectionRequest,
            models::AnomalyDetectionResponse,
            models::AnomalyStatus,
            models::OrbitalParameterResidual,
            models::TransitPredictionResponse,
            models::TransitMatch,
            models::TransitTarget,
            models::ConjunctionSearchResponse,
            models::ConjunctionMatch,
            models::SkippedObject,
            models::SatelliteSummary,
            models::CoordinateFrame,
            models::CartesianState,
            models::ClassicalKeplerianElements,
            models::ModifiedEquinoctialElements,
            models::KeplerianInput,
            models::EquinoctialInput,
            models::ElementTransformRequest,
            models::ElementTransformResponse,
            models::GeodeticCoordinates,
            models::LookAnglesDetail,
            models::FrameTransformRequest,
            models::FrameTransformResponse,
            models::SceneRequest,
            models::SceneResponse,
            models::SceneLayer,
            models::SceneObserverLocation,
            models::HorizonMaskPoint,
            models::SensorDefinition,
            models::TrackingRates,
            models::ScheduledSensorPass,
            models::SensorHandover,
            models::SensorScheduleRequest,
            models::SingleSensorPassesRequest,
            models::SensorScheduleResponse,
            handlers::satellite_handler::PipelineSyncResponse,
            handlers::satellite_handler::PipelineGroupSyncDetail,
            pagination::PaginationMeta,
            pagination::PaginatedResponseSatellite,
            error::ErrorResponse,
            http::HealthStatus,
        )
    ),
    modifiers(&SecurityAddon),
    tags(
        (name = "Authentication", description = "JWT Token issuance endpoints"),
        (name = "Satellites", description = "Satellite catalog, telemetry, and individual satellite astrodynamics"),
        (name = "Astrodynamics", description = "Multi-satellite and celestial space domain awareness (SDA) calculations"),
        (name = "Sensors", description = "Ground station, optical telescope, and radar sensor network tracking schedules"),
        (name = "Pipelines", description = "CelesTrak automated discovery pipelines"),
        (name = "Operations", description = "Liveness and readiness probes")
    )
)]
pub struct ApiDoc;

/// The whole application: probes, docs, viewer and the versioned API, wrapped in the
/// cross-cutting layers of [`http::harden`].
pub fn build_router(
    repo: SatelliteRepository,
    auth_state: auth::AuthState,
    limits: RateLimits,
    config: &ServerConfig,
) -> Result<Router, String> {
    let cert_policy = auth::client_cert_policy_layer(&auth_state.settings);
    let accounts = Some(auth_state.provider.clone());
    let auth_routes = auth::router_with_limits(auth_state, &limits);

    let api_routes = Router::new()
        .route(
            "/satellites",
            post(handlers::create_satellite).get(handlers::list_satellites),
        )
        .route(
            "/satellites/:id",
            get(handlers::get_satellite)
                .patch(handlers::update_satellite)
                .delete(handlers::delete_satellite),
        )
        .route("/satellites/overhead", get(handlers::get_overhead))
        .route("/satellites/decay-watch", get(handlers::get_decay_watch))
        .route("/conjunctions/search", get(handlers::search_conjunctions))
        .route(
            "/conjunctions/collision-probability",
            post(handlers::calculate_collision_probability),
        )
        .route(
            "/satellites/transforms/elements",
            post(handlers::transform_elements),
        )
        .route(
            "/satellites/transforms/frames",
            post(handlers::transform_frames),
        )
        .route(
            "/satellites/:id/next-visible",
            get(handlers::get_next_visible),
        )
        .route(
            "/satellites/:id/passes",
            get(handlers::get_satellite_passes),
        )
        .route(
            "/satellites/:id/relative-motion",
            get(handlers::get_relative_motion),
        )
        .route("/satellites/:id/state", get(handlers::get_satellite_state))
        .route(
            "/satellites/:id/decay-risk",
            get(handlers::get_satellite_decay_risk),
        )
        .route(
            "/satellites/:id/groundtrack",
            get(handlers::get_ground_track),
        )
        .route(
            "/satellites/:id/illumination",
            get(handlers::get_satellite_illumination),
        )
        .route(
            "/satellites/:id/doppler",
            get(handlers::get_satellite_doppler),
        )
        .route(
            "/satellites/:id/maneuvers",
            get(handlers::get_satellite_maneuvers),
        )
        .route(
            "/satellites/:id/detect-anomalies",
            post(handlers::detect_satellite_anomalies),
        )
        .route("/transits/solar", get(handlers::get_solar_transits))
        .route("/transits/lunar", get(handlers::get_lunar_transits))
        .route("/pipelines/sync", post(handlers::trigger_pipeline_sync))
        .route("/scenes", post(handlers::create_scene))
        .route(
            "/sensors/schedule",
            post(handlers::schedule_sensor_network_handler),
        )
        .route(
            "/sensors/passes",
            post(handlers::evaluate_sensor_passes_handler),
        )
        .with_state(repo.clone())
        .layer(axum::middleware::from_fn_with_state(
            limits.api,
            services::ratelimit::middleware::rate_limit_layer,
        ))
        // After the API budget, so credential requests are charged to their own budget only.
        .nest("/auth", auth_routes)
        .layer(cert_policy)
        // Results are computed per caller and per instant; no cache may keep them.
        .layer(SetResponseHeaderLayer::if_not_present(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ));

    let app = Router::new()
        .route("/", get(|| async { Redirect::temporary("/swagger-ui/") }))
        // One self-hosted documentation UI: nothing here is fetched from another origin.
        .route(
            "/docs",
            get(|| async { Redirect::temporary("/swagger-ui/") }),
        )
        .merge(SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", ApiDoc::openapi()))
        .merge(http::probes_with_accounts(repo, accounts))
        .merge(viewer::router(
            std::env::var("VIEWER_ASSETS_DIR")
                .ok()
                .map(std::path::PathBuf::from),
        ))
        .nest("/v1", api_routes.clone())
        .nest("/api/v1", api_routes);
    http::harden(app, config)
}

/// Test entry point: development accounts, no rate limits (tests drive the router without a
/// socket peer to key on), configuration from the environment.
pub fn create_router(repo: SatelliteRepository) -> Router {
    let config = ServerConfig::from_env().expect("invalid server configuration");
    build_router(
        repo,
        auth::AuthState::development(),
        RateLimits::disabled(),
        &config,
    )
    .expect("invalid router configuration")
}
