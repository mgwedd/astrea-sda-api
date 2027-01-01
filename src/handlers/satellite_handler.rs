use crate::auth::{Claims, UserRole};
use crate::error::{AppError, ComputeErrors, RequestErrors};
use crate::handlers::validation::{
    catalogue_revision, elevation_threshold, format, in_range, label, positive, satellite_revision,
    timestamp, Observer,
};
use crate::models::{
    AnomalyDetectionRequest, AnomalyDetectionResponse, CollisionProbabilityRequest,
    CollisionProbabilityResponse, ConjunctionSearchResponse, CreateSatelliteDto,
    DecayWatchResponse, DopplerResponse, ElementTransformRequest, ElementTransformResponse,
    FrameTransformRequest, FrameTransformResponse, GroundTrackResponse, IlluminationResponse,
    ManeuverQueryParams, ManeuversResponse, NextVisiblePassResponse, OverheadResponse,
    PassScheduleResponse, RelativeMotionResponse, Satellite, SatelliteDecayRiskResponse,
    SatelliteStateResponse, SceneLayer, SceneQueryParams, SceneRequest, SceneResponse, Tle,
    TransitPredictionResponse, TransitQueryParams, TransitTarget, UpdateSatelliteDto,
};
use crate::pagination::{PaginatedResponse, PaginationQuery};
use crate::repository::SatelliteRepository;
use crate::services::compute::AstreaComputeEngine;
use crate::services::ephemeris::Ephemeris;
use crate::services::pipeline::{CelesTrakGroup, DiscoveryPipeline, SyncSettings};
use crate::services::{astrodynamics, czml, maneuver};

/// Engine cost estimates, empirically validated across LEO, SSO, MEO, GEO, Molniya/HEO, and Deep Space (Issue #74):
/// 0.31-0.66 µs/sample (SAMPLE_COST_MS = 0.001 ms provides 1.5-3.0x margin);
/// 1.2-3.0 ms/day of pass search (PASS_DAY_COST_MS = 3 ms covers multi-day Molniya/HEO pass refinements).
const SAMPLE_COST_MS: f64 = 0.001;
const PASS_DAY_COST_MS: u64 = 3;
/// Widest catalogue-wide conjunction screen: every pair inside it is returned and cached.
const MAX_SEARCH_DISTANCE_KM: f64 = 100.0;
/// Widest miss distance for a scene's single-pair conjunction layer.
const MAX_SCENE_DISTANCE_KM: f64 = 10_000.0;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct OverheadQueryParams {
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters
    pub alt: Option<f64>,
    /// UTC timestamp for calculation epoch (defaults to current time if omitted)
    pub time: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct NextVisibleQueryParams {
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters
    pub alt: Option<f64>,
    /// Minimum elevation angle threshold in degrees (default: 5.0 deg)
    pub threshold_deg: Option<f64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct PassScheduleQueryParams {
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters (default: 0.0 m)
    pub alt: Option<f64>,
    /// Minimum elevation angle threshold in degrees (default: 5.0 deg)
    pub threshold_deg: Option<f64>,
    /// Forecast schedule window in days (default: 3 days, max: 14)
    pub duration_days: Option<usize>,
    /// Filter for only visually observable passes in twilight/darkness (default: false)
    pub visible_only: Option<bool>,
    /// UTC timestamp to start pass schedule forecast from (defaults to current time if omitted)
    pub start_time: Option<DateTime<Utc>>,
    /// Output format: 'json' (default) or 'czml' (adds a `czml` document with one entity per pass)
    pub format: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct RelativeMotionQueryParams {
    /// Target / secondary satellite unique UUID identifier
    pub target_id: Uuid,
    /// UTC timestamp for calculation epoch (defaults to current time if omitted)
    pub time: Option<DateTime<Utc>>,
    /// Relative motion trajectory duration in minutes (default: 0, max: 1440)
    pub duration_minutes: Option<usize>,
    /// Step sampling interval in seconds (default: 60 secs, min: 5, max: 300)
    pub step_seconds: Option<usize>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct StateVectorQueryParams {
    /// UTC timestamp for calculation epoch (defaults to current time if omitted)
    pub epoch: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct DecayWatchQueryParams {
    /// Maximum perigee altitude threshold in km to flag re-entry hazard (default: 300.0 km)
    pub max_perigee_km: Option<f64>,
    /// Maximum number of decaying objects to return (default: 50, max: 500)
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct GroundTrackQueryParams {
    /// Trajectory projection duration in minutes (default: 90 mins, max: 1440)
    pub duration_minutes: Option<usize>,
    /// Step sampling interval in seconds (default: 30 secs, min: 1, max: 300)
    pub step_seconds: Option<usize>,
    /// Output format: 'geojson' (default), 'json', 'czml' or 'all' (geojson + czml)
    pub format: Option<String>,
    /// UTC timestamp to start projection from (defaults to current time if omitted)
    pub start_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct PipelineSyncQueryParams {
    /// CelesTrak satellite group name to synchronize. Options: 'curated' (default: stations, visual, last-30-days), 'all', 'stations', 'visual', 'starlink', 'weather', 'last-30-days', 'active', or a comma-separated list (e.g. 'stations,visual').
    pub group: Option<String>,
    /// Maximum allowed data age in hours before triggering a CelesTrak query (default: `PIPELINE_MAX_AGE_HOURS`, 6 unless configured). If existing data was synced within this period, CelesTrak requests are skipped to prevent spamming.
    pub max_age_hours: Option<f64>,
    /// Force an immediate fetch from CelesTrak, bypassing freshness checks.
    pub force: Option<bool>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PipelineGroupSyncDetail {
    /// Group identifier that was synchronized
    pub group: String,
    /// Number of satellites upserted for this specific group (0 if skipped because data was already fresh)
    pub synced_count: usize,
    /// Number of feed records refused by validation; the reasons are in the server log
    pub rejected_count: usize,
    /// `synced` (fetched), `fresh` (within maxAgeHours), `busy` (another sync holds the group) or `failed`
    pub status: String,
    /// UTC timestamp when this group was last synchronized from CelesTrak
    pub last_synced_at: Option<DateTime<Utc>>,
    /// Current age of the data in hours at query time
    pub age_hours: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PipelineSyncResponse {
    /// Requested group name or descriptive summary
    pub group: String,
    /// Total number of satellites newly updated across all groups
    pub synced_count: usize,
    /// Informative status summary message
    pub message: String,
    /// Detailed per-group synchronization counts and freshness status
    pub groups: Option<Vec<PipelineGroupSyncDetail>>,
    /// Available CelesTrak groups supported by the API
    pub available_groups: Option<Vec<String>>,
    /// Maximum age limit applied in hours
    pub max_age_hours: Option<f64>,
    /// Whether force mode was enabled to bypass freshness checks
    pub force: Option<bool>,
}

/// The next visible pass; the pass fields are null when there is none in the next 24 hours.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NextVisiblePassResult {
    pub satellite_id: Uuid,
    pub satellite_name: String,
    pub pass_time: Option<DateTime<Utc>>,
    /// Highest instant of the pass at which the satellite is optically visible.
    pub best_visible_time: Option<DateTime<Utc>>,
    pub elevation_deg: Option<f64>,
    pub azimuth_deg: Option<f64>,
    pub range_km: Option<f64>,
}

impl NextVisiblePassResult {
    fn new(satellite: &Satellite, pass: Option<NextVisiblePassResponse>) -> Self {
        Self {
            satellite_id: satellite.id,
            satellite_name: satellite.name.clone(),
            pass_time: pass.as_ref().map(|p| p.pass_time),
            best_visible_time: pass.as_ref().map(|p| p.best_visible_time),
            elevation_deg: pass.as_ref().map(|p| p.elevation_deg),
            azimuth_deg: pass.as_ref().map(|p| p.azimuth_deg),
            range_km: pass.as_ref().map(|p| p.range_km),
        }
    }
}

/// Returns the cached result for `cache_key`, or runs `job` on the compute engine and caches it.
///
/// Callers with the same key share one computation, which counts against the quota of the first.
/// When that quota is exhausted, only the first caller is refused; the others try again.
async fn cached_compute<T, F>(
    repo: &SatelliteRepository,
    claims: &Claims,
    cache_key: &str,
    est_cost_ms: u64,
    job: F,
) -> Result<T, AppError>
where
    T: Serialize + DeserializeOwned + Send + 'static,
    F: FnOnce(CancellationToken) -> Result<T, AppError> + Send + 'static,
{
    let mut job = Some(job);
    loop {
        let result = repo
            .cache
            .get_or_compute(cache_key, || async {
                // Taken at most once: a round that gets here is the last.
                let job = job
                    .take()
                    .ok_or_else(|| AppError::InternalServerError("job already ran".into()))?;
                repo.compute
                    .run(
                        est_cost_ms,
                        claims.sub.clone(),
                        claims.canonical_role(),
                        job,
                    )
                    .await?
            })
            .await;
        match result {
            Err(AppError::TooManyRequests(_)) if job.is_some() => continue,
            result => return result,
        }
    }
}

/// Create Satellite
///
/// Creates a new satellite record from Two-Line Element (TLE) set data. Protected by JWT auth (requires 'editor' or 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/satellites",
    operation_id = "createSatellite",
    request_body = CreateSatelliteDto,
    responses(
        (status = 201, description = "Satellite created successfully", body = Satellite),
        (status = 400, description = "Invalid request payload", body = ErrorResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 403, description = "Forbidden - Insufficient role permissions", body = ErrorResponse)
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn create_satellite(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Json(dto): Json<CreateSatelliteDto>,
) -> Result<(StatusCode, Json<Satellite>), AppError> {
    claims.require_role(UserRole::Editor)?;
    tracing::info!("Satellite creation requested by JWT user: {}", claims.sub);
    let satellite = repo.create_satellite(dto).await?;
    Ok((StatusCode::CREATED, Json(satellite)))
}

/// List Satellites
///
/// Retrieves a paginated list of satellites using base64 checkpoint cursors. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites",
    operation_id = "listSatellites",
    params(PaginationQuery),
    responses(
        (status = 200, description = "Paginated list of satellites", body = PaginatedResponseSatellite),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        RequestErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn list_satellites(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(pagination): Query<PaginationQuery>,
) -> Result<Json<PaginatedResponse<Satellite>>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let paginated_res = repo.list_satellites_paginated(pagination).await?;
    Ok(Json(paginated_res))
}

/// Get Satellite by ID
///
/// Retrieves details for a specific satellite by its unique UUID. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}",
    operation_id = "getSatellite",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier")
    ),
    responses(
        (status = 200, description = "Satellite found", body = Satellite),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        RequestErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
) -> Result<Json<Satellite>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let satellite = repo.get_satellite_by_id(id).await?;
    Ok(Json(satellite))
}

/// Update Satellite
///
/// Updates a satellite's name or TLE orbital parameters. Protected by JWT auth (requires 'editor' or 'admin' role).
#[utoipa::path(
    patch,
    path = "/v1/satellites/{id}",
    operation_id = "updateSatellite",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier")
    ),
    request_body = UpdateSatelliteDto,
    responses(
        (status = 200, description = "Satellite updated successfully", body = Satellite),
        (status = 400, description = "Invalid element set, or one that does not belong to this satellite", body = ErrorResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 403, description = "Forbidden - Insufficient role permissions", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse)
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn update_satellite(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Json(dto): Json<UpdateSatelliteDto>,
) -> Result<Json<Satellite>, AppError> {
    claims.require_role(UserRole::Editor)?;
    tracing::info!("Satellite update requested by JWT user: {}", claims.sub);
    let satellite = repo.update_satellite_by_id(id, dto).await?;
    Ok(Json(satellite))
}

/// Delete Satellite
///
/// Deletes a satellite record by its unique UUID. Protected by JWT auth (requires 'admin' role).
#[utoipa::path(
    delete,
    path = "/v1/satellites/{id}",
    operation_id = "deleteSatellite",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier")
    ),
    responses(
        (status = 204, description = "Satellite deleted successfully"),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        RequestErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn delete_satellite(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    claims.require_role(UserRole::Admin)?;
    tracing::info!("Satellite deletion requested by JWT admin: {}", claims.sub);
    repo.delete_satellite_by_id(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

enum SyncFailure {
    Storage,
    Upstream,
    Internal,
}

/// Feed failures are the discovery service. `storage:` is the catalogue. Anything else is this process.
fn classify_sync_failure(detail: &str) -> SyncFailure {
    let detail = detail.to_ascii_lowercase();
    if detail.starts_with("storage:") {
        SyncFailure::Storage
    } else if detail.starts_with("feed ") {
        SyncFailure::Upstream
    } else {
        SyncFailure::Internal
    }
}

/// Trigger CelesTrak Pipeline Sync
///
/// Triggers automated CelesTrak discovery pipeline synchronization for a specific satellite group. Protected by JWT auth (requires 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/pipelines/sync",
    operation_id = "triggerPipelineSync",
    params(PipelineSyncQueryParams),
    responses(
        (status = 200, description = "Pipeline sync completed successfully", body = PipelineSyncResponse),
        (status = 400, description = "Bad Request - Invalid or unknown satellite group", body = ErrorResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 403, description = "Forbidden - Insufficient role permissions", body = ErrorResponse),
        (status = 500, description = "Pipeline sync execution failed", body = ErrorResponse),
        (status = 502, description = "Every requested group failed at the discovery feed", body = ErrorResponse),
        (status = 503, description = "Catalogue storage failed and no group was synchronised", body = ErrorResponse)
    ),
    security(("bearer_auth" = [])),
    tag = "Pipelines"
)]
pub async fn trigger_pipeline_sync(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<PipelineSyncQueryParams>,
) -> Result<Json<PipelineSyncResponse>, AppError> {
    claims.require_role(UserRole::Admin)?;
    tracing::info!("Pipeline sync triggered by JWT user: {}", claims.sub);

    let raw_input = params.group.as_deref().unwrap_or("curated");
    let requested_groups = CelesTrakGroup::parse_groups(raw_input).map_err(AppError::BadRequest)?;

    let force = params.force.unwrap_or(false);
    let max_age_hours = match params.max_age_hours {
        Some(hours) => in_range("max_age_hours", hours, 0.0..=8760.0)?,
        None => {
            SyncSettings::from_env()
                .map_err(AppError::InternalServerError)?
                .max_age_hours
        }
    };

    let mut group_details = Vec::with_capacity(requested_groups.len());
    let mut total_synced = 0usize;
    let mut freshly_synced_count = 0usize;
    let mut skipped_fresh_count = 0usize;
    let mut busy_count = 0usize;
    let mut failed_storage = 0usize;
    let mut failed_upstream = 0usize;
    let mut failed_internal = 0usize;
    let mut failure_log = Vec::new();

    for group in requested_groups {
        let group_name = group.as_str().to_string();
        match DiscoveryPipeline::sync_group_with_freshness(&repo, group, max_age_hours, force).await
        {
            Ok(res) => {
                total_synced += res.synced_count;
                match res.status.as_str() {
                    "synced" => freshly_synced_count += 1,
                    "busy" => busy_count += 1,
                    _ => skipped_fresh_count += 1,
                }
                group_details.push(PipelineGroupSyncDetail {
                    group: res.group,
                    synced_count: res.synced_count,
                    rejected_count: res.rejected_count,
                    status: res.status,
                    last_synced_at: res.last_synced_at,
                    age_hours: res.age_hours,
                });
            }
            Err(detail) => {
                tracing::error!(group = %group_name, %detail, "pipeline group sync failed");
                let kind = classify_sync_failure(&detail);
                match kind {
                    SyncFailure::Storage => failed_storage += 1,
                    SyncFailure::Upstream => failed_upstream += 1,
                    SyncFailure::Internal => failed_internal += 1,
                }
                failure_log.push(format!("{group_name}: {detail}"));
                group_details.push(PipelineGroupSyncDetail {
                    group: group_name,
                    synced_count: 0,
                    rejected_count: 0,
                    status: "failed".to_string(),
                    last_synced_at: None,
                    age_hours: None,
                });
            }
        }
    }

    let succeeded = freshly_synced_count + skipped_fresh_count;
    if succeeded == 0 && (failed_storage + failed_upstream + failed_internal) > 0 {
        let detail = failure_log.join("; ");
        if failed_storage > 0 {
            tracing::error!(%detail, "pipeline sync stopped on catalogue storage");
            return Err(AppError::ServiceUnavailable(
                "Catalogue storage is unavailable".to_string(),
            ));
        }
        if failed_upstream > 0 && failed_internal == 0 {
            return Err(AppError::BadGateway(detail));
        }
        return Err(AppError::InternalServerError(detail));
    }

    let group_label = if raw_input.trim().is_empty() {
        "curated".to_string()
    } else {
        raw_input.trim().to_string()
    };

    let available_groups = CelesTrakGroup::all_names()
        .into_iter()
        .map(|s| s.to_string())
        .collect();

    let failed_count = failed_storage + failed_upstream + failed_internal;
    let message = if failed_count > 0 && freshly_synced_count == 0 && skipped_fresh_count == 0 {
        format!(
            "{busy_count} groups are already being synchronised; {failed_count} groups failed. See the server log."
        )
    } else if failed_count > 0 {
        format!(
            "Synced {total_synced} satellites across {freshly_synced_count} groups; {skipped_fresh_count} were already fresh, {busy_count} were busy, and {failed_count} failed."
        )
    } else if busy_count > 0 && freshly_synced_count == 0 && skipped_fresh_count == 0 {
        format!("Another sync already holds every requested group ({group_label}).")
    } else if skipped_fresh_count > 0 && freshly_synced_count == 0 {
        format!(
            "All requested groups ({}) are up-to-date (within {:.1}h max age limit). CelesTrak requests were skipped to prevent spam. Pass ?force=true to override.",
            group_label, max_age_hours
        )
    } else if skipped_fresh_count > 0 {
        format!(
            "Synced {} satellites across {} groups; {} groups were already fresh within {:.1}h limit.",
            total_synced, freshly_synced_count, skipped_fresh_count, max_age_hours
        )
    } else if group_details.len() == 1 {
        format!(
            "Successfully synced {} satellites for group '{}' (max age: {:.1}h)",
            total_synced, group_details[0].group, max_age_hours
        )
    } else {
        let names: Vec<&str> = group_details.iter().map(|g| g.group.as_str()).collect();
        format!(
            "Successfully synced {} satellites across {} groups ({})",
            total_synced,
            group_details.len(),
            names.join(", ")
        )
    };

    Ok(Json(PipelineSyncResponse {
        group: group_label,
        synced_count: total_synced,
        message,
        groups: Some(group_details),
        available_groups: Some(available_groups),
        max_age_hours: Some(max_age_hours),
        force: Some(force),
    }))
}

/// Get Overhead Satellite
///
/// Computes the satellite closest to overhead (highest elevation) across all tracked satellites using parallel Rayon propagation. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/overhead",
    operation_id = "getOverheadSatellite",
    params(OverheadQueryParams),
    responses(
        (status = 200, description = "Satellite closest to overhead; `satellite` is null when nothing evaluated is above the horizon", body = OverheadResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_overhead(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<OverheadQueryParams>,
) -> Result<Json<OverheadResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let time = timestamp("time", params.time)?;
    let satellites = repo.list_satellites().await?;

    let cache_key = format!(
        "overhead:{}:{}:{}",
        catalogue_revision(&satellites),
        observer.cache_key(),
        time.timestamp_millis()
    );
    let est_cost_ms = ((satellites.len() as f64 * SAMPLE_COST_MS).ceil() as u64).max(1);

    let res = cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |_cancel| {
        astrodynamics::find_overhead_satellite(
            &satellites,
            observer.lat,
            observer.lon,
            observer.alt_m,
            time,
        )
    })
    .await?;
    Ok(Json(res))
}

/// Get Next Visible Pass
///
/// Calculates the next visible pass for a specific satellite above elevation threshold. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/next-visible",
    operation_id = "getNextVisiblePass",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        NextVisibleQueryParams
    ),
    responses(
        (status = 200, description = "Next visible pass; null pass fields when there is none in the next 24 hours", body = NextVisiblePassResult),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_next_visible(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<NextVisibleQueryParams>,
) -> Result<Json<NextVisiblePassResult>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let threshold = elevation_threshold("threshold_deg", params.threshold_deg.unwrap_or(5.0))?;
    let satellite = repo.get_satellite_by_id(id).await?;
    let start_time = timestamp("time", None)?;

    let cache_key = format!(
        "next_visible:{}:{:016x}:{}:{}:{}",
        id,
        satellite_revision(&satellite),
        observer.cache_key(),
        threshold,
        start_time.timestamp()
    );

    let res = cached_compute(
        &repo,
        &claims,
        &cache_key,
        PASS_DAY_COST_MS,
        move |cancel| {
            let pass = match astrodynamics::find_next_visible_pass(
                &satellite,
                (observer.lat, observer.lon, observer.alt_m),
                start_time,
                threshold,
                1440,
                &cancel,
            ) {
                Ok(pass) => Some(pass),
                // The satellite is in hand, so this can only mean "no pass in the window".
                Err(AppError::NotFound) => None,
                Err(e) => return Err(e),
            };
            Ok(NextVisiblePassResult::new(&satellite, pass))
        },
    )
    .await?;
    Ok(Json(res))
}

/// Get Satellite 3D Ground Track & Trajectory
///
/// Computes 3D ECF coordinates, geodetic position, orbital period, footprint radius, and GeoJSON ground track line. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/groundtrack",
    operation_id = "getGroundTrack",
    params(
        ("id" = Uuid, Path, description = "Satellite UUID"),
        GroundTrackQueryParams,
    ),
    responses(
        (status = 200, description = "3D Ground Track and GeoJSON trajectory", body = GroundTrackResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_ground_track(
    claims: Claims,
    Path(id): Path<Uuid>,
    Query(params): Query<GroundTrackQueryParams>,
    State(repo): State<SatelliteRepository>,
) -> Result<Json<GroundTrackResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let start_time = timestamp("start_time", params.start_time)?;
    let duration_minutes = in_range(
        "duration_minutes",
        params.duration_minutes.unwrap_or(90),
        1..=1440,
    )?;
    let step_seconds = in_range("step_seconds", params.step_seconds.unwrap_or(30), 1..=300)?;
    let format = format(
        params.format.as_deref(),
        &["geojson", "json", "czml", "all"],
    )?;
    let include_geojson = matches!(format, "geojson" | "all");
    let include_czml = matches!(format, "czml" | "all");
    let samples = Ephemeris::check_range(duration_minutes * 60, step_seconds)?;
    if include_czml {
        czml::check_step(step_seconds)?;
    }
    let satellite = repo.get_satellite_by_id(id).await?;

    let cache_key = format!(
        "groundtrack:{}:{:016x}:{}:{}:{}:{}",
        id,
        satellite_revision(&satellite),
        duration_minutes,
        step_seconds,
        format,
        start_time.timestamp_millis()
    );
    let est_cost_ms = ((samples as f64 * SAMPLE_COST_MS).ceil() as u64).max(1);

    let res = cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |cancel| {
        astrodynamics::generate_ground_track(
            &satellite,
            start_time,
            duration_minutes,
            step_seconds,
            include_geojson,
            include_czml,
            &cancel,
        )
    })
    .await?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct IlluminationQueryParams {
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters (default: 0.0 m)
    pub alt: Option<f64>,
    /// UTC timestamp for calculation epoch (defaults to current time if omitted)
    pub time: Option<DateTime<Utc>>,
}

/// Get Satellite Illumination
///
/// Computes solar shadow geometry (FullSunlight, Penumbra, Umbra), observer twilight state, and observable status. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/illumination",
    operation_id = "getSatelliteIllumination",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        IlluminationQueryParams
    ),
    responses(
        (status = 200, description = "Satellite illumination status computed successfully", body = IlluminationResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_illumination(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<IlluminationQueryParams>,
) -> Result<Json<IlluminationResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let time = timestamp("time", params.time)?;
    let satellite = repo.get_satellite_by_id(id).await?;

    let cache_key = format!(
        "illumination:{}:{:016x}:{}:{}",
        id,
        satellite_revision(&satellite),
        observer.cache_key(),
        time.timestamp_millis()
    );

    let res = cached_compute(&repo, &claims, &cache_key, 1, move |_cancel| {
        astrodynamics::calculate_illumination(
            &satellite,
            observer.lat,
            observer.lon,
            observer.alt_m,
            time,
        )
    })
    .await?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct ConjunctionSearchQueryParams {
    /// Maximum threshold distance in km between satellites to trigger a conjunction match (default: 10.0 km, max: 100)
    pub max_distance_km: Option<f64>,
    /// Forecast window forward in hours (default: 24 hrs, min: 1, max: 72)
    pub duration_hours: Option<i64>,
    /// Maximum number of closest approaches to return (default 100, max 1000)
    pub limit: Option<usize>,
}

/// Search Conjunctions & Satellite Collision Radar
///
/// Evaluates close-approach orbital conjunctions across all active satellites using Rayon parallel execution. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/conjunctions/search",
    operation_id = "searchConjunctions",
    params(ConjunctionSearchQueryParams),
    responses(
        (status = 200, description = "Conjunction radar search completed successfully", body = ConjunctionSearchResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn search_conjunctions(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<ConjunctionSearchQueryParams>,
) -> Result<Json<ConjunctionSearchResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let max_distance_km = positive("max_distance_km", params.max_distance_km.unwrap_or(10.0))?;
    in_range(
        "max_distance_km",
        max_distance_km,
        0.0..=MAX_SEARCH_DISTANCE_KM,
    )?;
    let duration_hours = in_range(
        "duration_hours",
        params.duration_hours.unwrap_or(24),
        1..=72,
    )?;
    let limit = in_range("limit", params.limit.unwrap_or(100), 1..=1000)?;
    let satellites = repo.list_satellites().await?;
    let start_time = timestamp("time", None)?;

    let cache_key = format!(
        "conjunctions:{}:{}:{}:{}:{}",
        catalogue_revision(&satellites),
        max_distance_km,
        duration_hours,
        limit,
        start_time.timestamp()
    );
    let est_cost_ms = AstreaComputeEngine::estimate_complexity(
        satellites.len(),
        duration_hours as f64 / 24.0,
        60.0,
    )?
    .max(1);

    let res = cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |cancel| {
        astrodynamics::find_conjunctions(
            &satellites,
            start_time,
            max_distance_km,
            duration_hours,
            limit,
            &cancel,
        )
    })
    .await?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct DopplerQueryParams {
    /// Nominal satellite transmitter frequency in Hertz (e.g. 437500000 for 437.5 MHz UHF)
    pub center_freq_hz: f64,
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters (default: 0)
    pub alt: Option<f64>,
    /// UTC timestamp for calculation epoch (defaults to current time if omitted)
    pub time: Option<DateTime<Utc>>,
    /// Use the relativistic Doppler equation with gravitational shift (default: false, classical first-order)
    pub relativistic: Option<bool>,
}

/// Get Satellite RF Doppler Shift
///
/// Computes range rate (km/s), Doppler frequency shift (Hz), and corrected transmitter frequency for ground station tracking. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/doppler",
    operation_id = "getSatelliteDoppler",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        DopplerQueryParams
    ),
    responses(
        (status = 200, description = "Doppler shift computed successfully", body = DopplerResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_doppler(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<DopplerQueryParams>,
) -> Result<Json<DopplerResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let center_freq_hz = positive("center_freq_hz", params.center_freq_hz)?;
    let time = timestamp("time", params.time)?;
    let relativistic = params.relativistic.unwrap_or(false);
    let satellite = repo.get_satellite_by_id(id).await?;

    // Exact inputs: Doppler varies by tens of Hz per second, so no rounding or time bucketing
    let cache_key = format!(
        "doppler:{}:{:016x}:{}:{}:{}:{}",
        id,
        satellite_revision(&satellite),
        center_freq_hz,
        observer.cache_key(),
        time.timestamp_millis(),
        relativistic
    );

    let res = cached_compute(&repo, &claims, &cache_key, 1, move |_cancel| {
        astrodynamics::calculate_doppler_shift(
            &satellite,
            center_freq_hz,
            observer.lat,
            observer.lon,
            observer.alt_m,
            time,
            relativistic,
        )
    })
    .await?;
    Ok(Json(res))
}

/// Stored element sets of a satellite. One epoch says nothing about maneuvers, so fewer than two
/// is an error rather than a report of none.
async fn maneuver_history(repo: &SatelliteRepository, id: Uuid) -> Result<Vec<Tle>, AppError> {
    let history = repo.list_tle_history(id).await?;
    if history.len() < 2 {
        return Err(AppError::Sgp4Error(format!(
            "Maneuver analysis needs element sets from at least two epochs; {} stored for this satellite",
            history.len()
        )));
    }
    Ok(history)
}

/// Reconstruct Satellite Orbital Maneuvers
///
/// Reports element discontinuities between stored TLEs. A window is a maneuver only after three earlier intervals of at least half a day supply a drift baseline; earlier threshold crossings are listed as undetermined. Delta-V and fuel are not computed. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/maneuvers",
    operation_id = "getSatelliteManeuvers",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        ManeuverQueryParams
    ),
    responses(
        (status = 200, description = "Orbital maneuvers reconstructed successfully", body = ManeuversResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        (status = 422, description = "Fewer than two element set epochs are stored", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_maneuvers(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<ManeuverQueryParams>,
) -> Result<Json<ManeuversResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let satellite = repo.get_satellite_by_id(id).await?;
    let min_sma = positive("minSmaChangeKm", params.min_sma_change_km.unwrap_or(0.1))?;
    let min_inc = positive(
        "minInclinationChangeDeg",
        params.min_inclination_change_deg.unwrap_or(0.005),
    )?;
    let start_time = params
        .start_time
        .map(|t| timestamp("startTime", Some(t)))
        .transpose()?;
    let end_time = params
        .end_time
        .map(|t| timestamp("endTime", Some(t)))
        .transpose()?;
    let history = maneuver_history(&repo, id).await?;

    let res = repo
        .compute
        .run(
            1,
            claims.sub.clone(),
            claims.canonical_role(),
            move |_cancel| {
                maneuver::reconstruct_maneuvers(
                    &satellite, &history, start_time, end_time, min_sma, min_inc,
                )
            },
        )
        .await??;
    Ok(Json(res))
}

/// Detect Satellite Trajectory Anomalies
///
/// Performs statistical residual analysis across TLE epoch parameters to identify non-natural trajectory anomalies. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/satellites/{id}/detect-anomalies",
    operation_id = "detectSatelliteAnomalies",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier")
    ),
    request_body = Option<AnomalyDetectionRequest>,
    responses(
        (status = 200, description = "Anomaly detection report generated successfully", body = AnomalyDetectionResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        (status = 422, description = "Fewer than two element set epochs are stored", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn detect_satellite_anomalies(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    body: Option<Json<AnomalyDetectionRequest>>,
) -> Result<Json<AnomalyDetectionResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let satellite = repo.get_satellite_by_id(id).await?;
    let (sigma, sma, inc) = match body {
        Some(Json(req)) => (
            req.threshold_sigma.unwrap_or(3.0),
            req.min_sma_change_km.unwrap_or(0.1),
            req.min_inclination_change_deg.unwrap_or(0.005),
        ),
        None => (3.0, 0.1, 0.005),
    };
    let sigma = positive("thresholdSigma", sigma)?;
    let sma = positive("minSmaChangeKm", sma)?;
    let inc = positive("minInclinationChangeDeg", inc)?;
    let history = maneuver_history(&repo, id).await?;

    let res = repo
        .compute
        .run(
            1,
            claims.sub.clone(),
            claims.canonical_role(),
            move |_cancel| maneuver::detect_anomalies(&satellite, &history, sigma, sma, inc),
        )
        .await??;
    Ok(Json(res))
}

/// Shared body of the solar and lunar transit routes.
async fn predict_transits(
    target: TransitTarget,
    claims: Claims,
    repo: SatelliteRepository,
    params: TransitQueryParams,
) -> Result<Json<TransitPredictionResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let days = in_range("durationDays", params.duration_days.unwrap_or(7), 1..=30)?;
    let max_sep = in_range(
        "maxAngularSeparationDeg",
        params.max_angular_separation_deg.unwrap_or(0.5),
        0.0..=180.0,
    )?;
    let satellites = repo.list_satellites().await?;
    let start_time = timestamp("time", None)?;
    // About 1.6 ms per satellite-day (release, one core). Estimates that cannot finish inside
    // the job cap are refused by the engine.
    const TRANSIT_MS_PER_SATELLITE_DAY: f64 = 1.6;
    let est_cost_ms =
        ((satellites.len() as f64) * (days as f64) * TRANSIT_MS_PER_SATELLITE_DAY).ceil() as u64;

    let res = repo
        .compute
        .run(
            est_cost_ms.max(1),
            claims.sub.clone(),
            claims.canonical_role(),
            move |cancel| {
                astrodynamics::find_transits(
                    target,
                    &satellites,
                    observer.lat,
                    observer.lon,
                    observer.alt_m,
                    start_time,
                    days,
                    max_sep,
                    &cancel,
                )
            },
        )
        .await??;
    Ok(Json(res))
}

/// Predict Solar Satellite Transits
///
/// Predicts satellite silhouettes crossing in front of the Solar disk for a ground station observer. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/transits/solar",
    operation_id = "getSolarTransits",
    params(TransitQueryParams),
    responses(
        (status = 200, description = "Solar transit predictions generated successfully", body = TransitPredictionResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn get_solar_transits(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<TransitQueryParams>,
) -> Result<Json<TransitPredictionResponse>, AppError> {
    predict_transits(TransitTarget::Sun, claims, repo, params).await
}

/// Predict Lunar Satellite Transits
///
/// Predicts satellite silhouettes crossing in front of the Lunar disk for a ground station observer. The lunar position is a truncated series good to about 10 arcseconds, so confirm a crossing near the edge of the disk with a full ephemeris. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/transits/lunar",
    operation_id = "getLunarTransits",
    params(TransitQueryParams),
    responses(
        (status = 200, description = "Lunar transit predictions generated successfully", body = TransitPredictionResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn get_lunar_transits(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<TransitQueryParams>,
) -> Result<Json<TransitPredictionResponse>, AppError> {
    predict_transits(TransitTarget::Moon, claims, repo, params).await
}

/// Schedule Ground Station Satellite Passes
///
/// Computes multi-day pass prediction schedule (AOS, TCA, LOS, elevation, azimuth, duration, optical visibility). Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/passes",
    operation_id = "getSatellitePasses",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        PassScheduleQueryParams
    ),
    responses(
        (status = 200, description = "Satellite pass schedule computed successfully", body = PassScheduleResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_passes(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<PassScheduleQueryParams>,
) -> Result<Json<PassScheduleResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let observer = Observer::new(params.lat, params.lon, params.alt)?;
    let start_time = timestamp("start_time", params.start_time)?;
    let threshold = elevation_threshold("threshold_deg", params.threshold_deg.unwrap_or(5.0))?;
    let days = in_range("duration_days", params.duration_days.unwrap_or(3), 1..=14)?;
    let visible_only = params.visible_only.unwrap_or(false);
    let include_czml = format(params.format.as_deref(), &["json", "czml"])? == "czml";
    let satellite = repo.get_satellite_by_id(id).await?;

    let cache_key = format!(
        "passes:{}:{:016x}:{}:{}:{}:{}:{}:{}",
        id,
        satellite_revision(&satellite),
        observer.cache_key(),
        threshold,
        days,
        visible_only,
        include_czml,
        start_time.timestamp_millis()
    );
    let est_cost_ms = PASS_DAY_COST_MS * days as u64;

    let res = cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |cancel| {
        let mut res = astrodynamics::find_pass_schedule(
            &satellite,
            observer.lat,
            observer.lon,
            observer.alt_m,
            start_time,
            threshold,
            days,
            visible_only,
            &cancel,
        )?;
        if include_czml {
            let (doc, dropped) = czml::passes_document(&satellite, &res.passes, &cancel)?;
            res.czml = Some(doc);
            res.czml_dropped_samples = Some(dropped);
        }
        Ok(res)
    })
    .await?;
    Ok(Json(res))
}

/// Compute Satellite Relative Motion & RPO
///
/// Computes relative position, velocity vectors, range rate, and RPO regime in the Local-Vertical Local-Horizontal (LVLH / Hill's) frame between two satellites. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/relative-motion",
    operation_id = "getRelativeMotion",
    params(
        ("id" = Uuid, Path, description = "Primary satellite unique UUID identifier"),
        RelativeMotionQueryParams
    ),
    responses(
        (status = 200, description = "Relative motion and RPO computed successfully", body = RelativeMotionResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_relative_motion(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<RelativeMotionQueryParams>,
) -> Result<Json<RelativeMotionResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let epoch = timestamp("time", params.time)?;
    let dur_mins = in_range(
        "duration_minutes",
        params.duration_minutes.unwrap_or(0),
        0..=1440,
    )?;
    let step_secs = in_range("step_seconds", params.step_seconds.unwrap_or(60), 5..=300)?;
    let primary = repo.get_satellite_by_id(id).await?;
    let target = repo.get_satellite_by_id(params.target_id).await?;

    let cache_key = format!(
        "relmotion:{}:{:016x}:{}:{:016x}:{}:{}:{}",
        id,
        satellite_revision(&primary),
        params.target_id,
        satellite_revision(&target),
        dur_mins,
        step_secs,
        epoch.timestamp_millis()
    );
    let samples = dur_mins * 60 / step_secs + 1;
    let est_cost_ms = ((samples as f64 * SAMPLE_COST_MS * 2.0).ceil() as u64).max(1);

    let res = cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |cancel| {
        astrodynamics::calculate_relative_motion(
            &primary, &target, epoch, dur_mins, step_secs, &cancel,
        )
    })
    .await?;
    Ok(Json(res))
}

/// Get Instantaneous State Vector & Keplerian Elements
///
/// Computes ECI (TEME), ECEF, Geodetic state vectors and osculating Keplerian orbital elements at an exact epoch. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/state",
    operation_id = "getSatelliteState",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier"),
        StateVectorQueryParams
    ),
    responses(
        (status = 200, description = "Satellite state vector computed successfully", body = SatelliteStateResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_state(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
    Query(params): Query<StateVectorQueryParams>,
) -> Result<Json<SatelliteStateResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let epoch = timestamp("epoch", params.epoch)?;
    let satellite = repo.get_satellite_by_id(id).await?;

    let cache_key = format!(
        "state:{}:{:016x}:{}",
        id,
        satellite_revision(&satellite),
        epoch.timestamp_millis()
    );

    let res = cached_compute(&repo, &claims, &cache_key, 1, move |_cancel| {
        astrodynamics::calculate_satellite_state(&satellite, epoch)
    })
    .await?;
    Ok(Json(res))
}

/// Get Satellite Atmospheric Drag & Decay Risk
///
/// Evaluates perigee/apogee altitude above the WGS-84 ellipsoid, the re-entry regime and a risk score from perigee altitude alone. No lifetime is estimated because a TLE carries no ballistic coefficient. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/{id}/decay-risk",
    operation_id = "getSatelliteDecayRisk",
    params(
        ("id" = Uuid, Path, description = "Satellite unique UUID identifier")
    ),
    responses(
        (status = 200, description = "Satellite orbital decay risk assessed successfully", body = SatelliteDecayRiskResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "Satellite not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Satellites"
)]
pub async fn get_satellite_decay_risk(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Path(id): Path<Uuid>,
) -> Result<Json<SatelliteDecayRiskResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let satellite = repo.get_satellite_by_id(id).await?;

    let cache_key = format!("decay_risk:{}:{:016x}", id, satellite_revision(&satellite));

    let res = cached_compute(&repo, &claims, &cache_key, 1, move |_cancel| {
        astrodynamics::calculate_decay_risk(&satellite)
    })
    .await?;
    Ok(Json(res))
}

/// Atmospheric Drag & Orbital Decay Re-Entry Watch
///
/// Scans the satellite catalog for debris and satellites experiencing severe atmospheric drag or nearing uncontrolled atmospheric re-entry. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    get,
    path = "/v1/satellites/decay-watch",
    operation_id = "getDecayWatch",
    params(DecayWatchQueryParams),
    responses(
        (status = 200, description = "Decay watch scan completed successfully", body = DecayWatchResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn get_decay_watch(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Query(params): Query<DecayWatchQueryParams>,
) -> Result<Json<DecayWatchResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let max_perigee = in_range(
        "max_perigee_km",
        params.max_perigee_km.unwrap_or(300.0),
        0.0..=100_000.0,
    )?;
    let limit = in_range("limit", params.limit.unwrap_or(50), 1..=500)?;
    let satellites = repo.list_satellites().await?;

    let time_bucket = Utc::now().timestamp() / 60;
    let cache_key = format!(
        "decay_watch:{}:{}:{}:{}",
        catalogue_revision(&satellites),
        max_perigee,
        limit,
        time_bucket
    );
    // About 0.002 ms per satellite; 0.01 keeps a full catalogue on the express lane.
    let est_cost_ms = ((satellites.len() as f64) * 0.01).ceil() as u64;

    let res = cached_compute(
        &repo,
        &claims,
        &cache_key,
        est_cost_ms.max(1),
        move |cancel| astrodynamics::scan_decay_watch(&satellites, max_perigee, limit, &cancel),
    )
    .await?;
    Ok(Json(res))
}

/// Calculate Conjunction Collision Probability (Pc)
///
/// Computes 2D encounter-plane collision probability (Pc) using Foster's algorithm given miss distance, relative velocity, hard-body radius, and combined position covariance uncertainty. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/conjunctions/collision-probability",
    operation_id = "calculateCollisionProbability",
    request_body = CollisionProbabilityRequest,
    responses(
        (status = 200, description = "Collision probability computed successfully", body = CollisionProbabilityResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn calculate_collision_probability(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Json(req): Json<CollisionProbabilityRequest>,
) -> Result<Json<CollisionProbabilityResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    // Bounds are far beyond any real encounter; they keep the integrand finite.
    let miss_km = in_range("missDistanceKm", req.miss_distance_km, 0.0..=1e6)?;
    let velocity_kms = in_range("relativeVelocityKms", req.relative_velocity_kms, 0.0..=1e3)?;
    let hbr_m = in_range(
        "hardBodyRadiusM",
        req.hard_body_radius_m.unwrap_or(10.0),
        1e-3..=1e6,
    )?;
    let sigma_1_m = in_range("sigma1M", req.sigma_1_m, 1e-3..=1e9)?;
    let sigma_2_m = in_range("sigma2M", req.sigma_2_m, 1e-3..=1e9)?;
    if sigma_1_m < sigma_2_m {
        return Err(AppError::BadRequest(
            "sigma1M must be greater than or equal to sigma2M".into(),
        ));
    }
    if sigma_1_m != sigma_2_m && req.miss_angle_deg.is_none() {
        return Err(AppError::BadRequest(
            "missAngleDeg is required when sigma1M and sigma2M differ".into(),
        ));
    }
    let miss_angle_deg = in_range(
        "missAngleDeg",
        req.miss_angle_deg.unwrap_or(0.0),
        -360.0..=360.0,
    )?;

    let res = repo
        .compute
        .run(
            1,
            claims.sub.clone(),
            claims.canonical_role(),
            move |_cancel| {
                astrodynamics::calculate_foster_collision_probability(
                    miss_km,
                    velocity_kms,
                    hbr_m,
                    sigma_1_m,
                    sigma_2_m,
                    miss_angle_deg,
                )
            },
        )
        .await??;
    Ok(Json(res))
}

/// Transform Orbital Elements (Cartesian, Keplerian, Modified Equinoctial)
///
/// Converts between Cartesian state vectors, Classical Keplerian elements, and singularity-free Modified Equinoctial elements (p, f, g, h, k, L). Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/satellites/transforms/elements",
    operation_id = "transformOrbitalElements",
    request_body = ElementTransformRequest,
    responses(
        (status = 200, description = "Orbital elements transformed successfully across all representations", body = ElementTransformResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        RequestErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn transform_elements(
    claims: Claims,
    Json(req): Json<ElementTransformRequest>,
) -> Result<Json<ElementTransformResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let res = astrodynamics::transform_orbital_elements(&req)?;
    Ok(Json(res))
}

/// Transform Coordinate Frames (ECI, ECEF, Topocentric SEZ / NED)
///
/// Converts position and velocity state vectors across ECI (TEME), ECEF (WGS-84), and Topocentric Horizon frames (SEZ, NED) with Greenwich Mean Sidereal Time rotation, kinematic velocity transport, Bowring geodetics, and look angle slant range/range rates. Protected by JWT auth (requires 'viewer', 'editor', or 'admin' role).
#[utoipa::path(
    post,
    path = "/v1/satellites/transforms/frames",
    operation_id = "transformCoordinateFrames",
    request_body = FrameTransformRequest,
    responses(
        (status = 200, description = "State vectors transformed successfully across coordinate frames", body = FrameTransformResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        RequestErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn transform_frames(
    claims: Claims,
    Json(req): Json<FrameTransformRequest>,
) -> Result<Json<FrameTransformResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    timestamp("epoch", Some(req.epoch))?;
    // The service decides whether an observer is needed; whatever is given must be valid.
    Observer::new(
        req.observer_lat_deg.unwrap_or(0.0),
        req.observer_lon_deg.unwrap_or(0.0),
        req.observer_alt_m,
    )?;
    let res = astrodynamics::transform_coordinate_frame(&req)?;
    Ok(Json(res))
}

fn check_scene_layer(layer: &SceneLayer) -> Result<(), AppError> {
    let layer_label = match layer {
        SceneLayer::Groundtrack { label, .. }
        | SceneLayer::Illumination { label, .. }
        | SceneLayer::RelativeMotion { label, .. } => label,
        SceneLayer::Passes {
            observer,
            min_elevation,
            label,
            ..
        } => {
            Observer::new(observer.lat, observer.lon, observer.alt_m)?;
            if let Some(min_elevation) = min_elevation {
                elevation_threshold("minElevation", *min_elevation)?;
            }
            label
        }
        SceneLayer::Conjunction {
            max_distance_km,
            label,
            ..
        } => {
            if let Some(max_distance_km) = max_distance_km {
                positive("maxDistanceKm", *max_distance_km)?;
                in_range(
                    "maxDistanceKm",
                    *max_distance_km,
                    0.0..=MAX_SCENE_DISTANCE_KM,
                )?;
            }
            label
        }
    };
    layer_label
        .as_deref()
        .map_or(Ok(()), |l| label("scene layer label", l))
}

/// Create Composed 3D/4D Scene
///
/// Composes ground tracks, illumination, passes, conjunctions and relative motion into one CZML document with a shared clock.
#[utoipa::path(
    post,
    path = "/v1/scenes",
    operation_id = "createScene",
    request_body = SceneRequest,
    params(
        SceneQueryParams
    ),
    responses(
        (status = 200, description = "Composed 3D/4D CZML scene generated successfully", body = SceneResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        (status = 404, description = "One or more satellites in the scene layers not found", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Astrodynamics"
)]
pub async fn create_scene(
    State(repo): State<SatelliteRepository>,
    claims: Claims,
    Query(query): Query<SceneQueryParams>,
    Json(body): Json<SceneRequest>,
) -> Result<axum::response::Response, AppError> {
    claims.require_role(UserRole::Viewer)?;
    let format = format(query.format.as_deref(), &["json", "czml"])?;
    czml::check_scene_request(&body)?;
    for layer in &body.layers {
        check_scene_layer(layer)?;
    }

    let start = timestamp("start", body.start)?;
    let duration_hours = body.duration_hours.unwrap_or(6.0);
    let step_seconds = body.step_seconds.unwrap_or(30);
    let duration_ms = (duration_hours * 3600.0 * 1000.0) as i64;
    let end = start + chrono::Duration::milliseconds(duration_ms);
    // The engine's own check, which also counts the sample at the end of the range.
    let span_secs = (end - start).num_seconds().max(1) as usize;
    Ephemeris::check_range(span_secs, step_seconds)?;

    // Fetch all unique satellites needed by the layers
    let mut sat_ids: Vec<Uuid> = body
        .layers
        .iter()
        .flat_map(|l| match l {
            SceneLayer::Groundtrack { satellite_id, .. } => vec![*satellite_id],
            SceneLayer::Passes { satellite_id, .. } => vec![*satellite_id],
            SceneLayer::Conjunction {
                primary_id,
                secondary_id,
                ..
            } => vec![*primary_id, *secondary_id],
            SceneLayer::Illumination { satellite_id, .. } => vec![*satellite_id],
            SceneLayer::RelativeMotion {
                primary_id,
                target_id,
                ..
            } => vec![*primary_id, *target_id],
        })
        .collect();
    sat_ids.sort();
    sat_ids.dedup();

    let mut sats_map = std::collections::HashMap::new();
    let mut sat_cache_keys = Vec::new();
    for id in sat_ids {
        let sat = repo.get_satellite_by_id(id).await?;
        sat_cache_keys.push(format!("{}:{:016x}", id, satellite_revision(&sat)));
        sats_map.insert(id, sat);
    }

    // Estimate compute complexity
    let mut est_cost_ms: u64 = 0;
    for layer in &body.layers {
        match layer {
            SceneLayer::Groundtrack { .. } => {
                let samples = (duration_hours * 3600.0 / step_seconds as f64).ceil();
                est_cost_ms += (samples * SAMPLE_COST_MS).ceil() as u64;
            }
            SceneLayer::Passes { .. } => {
                let days = ((end - start).num_seconds() as f64 / 86400.0)
                    .ceil()
                    .max(1.0) as u64;
                est_cost_ms += days * PASS_DAY_COST_MS;
            }
            SceneLayer::Conjunction { .. } => {
                let duration_days = (duration_hours / 24.0).max(1.0 / 24.0);
                est_cost_ms += AstreaComputeEngine::estimate_complexity(2, duration_days, 60.0)?;
            }
            SceneLayer::Illumination { .. } => {
                let samples = (duration_hours * 3600.0 / step_seconds as f64).ceil();
                est_cost_ms += (samples * SAMPLE_COST_MS).ceil() as u64;
            }
            SceneLayer::RelativeMotion { .. } => {
                let samples = (duration_hours * 3600.0 / step_seconds as f64).ceil();
                est_cost_ms += (samples * SAMPLE_COST_MS * 2.0).ceil() as u64;
            }
        }
    }
    let est_cost_ms = est_cost_ms.max(1);

    let cache_key = format!(
        "scene:{}:{}:{}:{}:{}",
        start.timestamp_millis(),
        duration_hours,
        step_seconds,
        sat_cache_keys.join(","),
        serde_json::to_string(&body.layers).unwrap_or_default()
    );

    let layers = body.layers.clone();

    let res: (Vec<serde_json::Value>, usize) =
        cached_compute(&repo, &claims, &cache_key, est_cost_ms, move |cancel| {
            czml::compose_scene(
                "Astrea Composed Scene",
                start,
                end,
                step_seconds,
                &layers,
                &sats_map,
                &cancel,
            )
        })
        .await?;

    if format == "czml" {
        let mut response = axum::Json(res.0).into_response();
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/vnd.cesium+json"),
        );
        if let Ok(value) = axum::http::HeaderValue::from_str(&res.1.to_string()) {
            response.headers_mut().insert(
                axum::http::HeaderName::from_static("x-dropped-samples"),
                value,
            );
        }
        Ok(response)
    } else {
        Ok(axum::Json(SceneResponse {
            czml: res.0,
            dropped_samples: res.1,
            layer_count: body.layers.len(),
            start,
            end,
        })
        .into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    fn viewer(sub: &str) -> Claims {
        serde_json::from_value(serde_json::json!({
            "sub": sub, "exp": 0, "iat": 0, "role": "viewer"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn another_callers_exhausted_quota_does_not_refuse_this_one() {
        let repo = SatelliteRepository::new(None).await;
        let (started, release) = (Notify::new(), Notify::new());
        let claims = viewer("second");

        let first = repo.cache.get_or_compute::<u32, _, _>("k", || async {
            started.notify_one();
            release.notified().await;
            Err(AppError::TooManyRequests("User quota exceeded".into()))
        });
        let second = async {
            started.notified().await;
            cached_compute(&repo, &claims, "k", 1, |_| Ok(7_u32)).await
        };
        let releaser = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            release.notify_one();
        };
        let (first, second, ()) = tokio::join!(first, second, releaser);

        assert!(matches!(first, Err(AppError::TooManyRequests(_))));
        assert_eq!(second.unwrap(), 7);
    }
}
