use axum::{extract::State, Json};
use std::collections::HashSet;

use crate::auth::{Claims, UserRole};
use crate::error::{AppError, ComputeErrors};
use crate::handlers::validation::{
    elevation_threshold, in_range, label, positive, timestamp, Observer,
};
use crate::models::{
    SensorDefinition, SensorScheduleRequest, SensorScheduleResponse, SingleSensorPassesRequest,
};
use crate::repository::SatelliteRepository;
use crate::services::ephemeris::offset_secs;
use crate::services::sensor::{find_sensor_passes, schedule_sensor_network};

/// Upper bounds on the processor time of one satellite-sensor pair per day. Molniya orbits set
/// them (10 ms, and 21 ms with a 360-point horizon mask); low orbits need about 1 ms.
const PAIR_DAY_COST_MS: u64 = 12;
const MASKED_PAIR_DAY_COST_MS: u64 = 22;

fn pair_day_cost_ms(sensor: &SensorDefinition) -> u64 {
    if sensor.horizon_mask.is_some() {
        MASKED_PAIR_DAY_COST_MS
    } else {
        PAIR_DAY_COST_MS
    }
}

fn validate_sensor(sensor: &SensorDefinition) -> Result<(), AppError> {
    if sensor.name.trim().is_empty() {
        return Err(AppError::BadRequest(
            "Sensor name cannot be empty".to_string(),
        ));
    }
    label("Sensor name", &sensor.name)?;
    check_sensor_geometry(sensor).map_err(|e| match e {
        AppError::BadRequest(msg) => {
            AppError::BadRequest(format!("Sensor '{}': {msg}", sensor.name))
        }
        other => other,
    })
}

fn check_sensor_geometry(sensor: &SensorDefinition) -> Result<(), AppError> {
    Observer::new(sensor.lat, sensor.lon, Some(sensor.alt_m))?;
    if let Some(mask) = &sensor.horizon_mask {
        if mask.len() > 360 {
            return Err(AppError::BadRequest(
                "horizon mask cannot exceed 360 points".to_string(),
            ));
        }
        for (idx, p) in mask.iter().enumerate() {
            in_range(
                &format!("mask point {idx} azimuth"),
                p.azimuth_deg,
                0.0..=360.0,
            )?;
            in_range(
                &format!("mask point {idx} elevation"),
                p.elevation_deg,
                -10.0..=90.0,
            )?;
        }
    }
    if let Some(max_el) = sensor.max_elevation_deg {
        in_range("maxElevationDeg", max_el, 0.0..=90.0)?;
    }
    if let Some(min_el) = sensor.min_elevation_deg {
        elevation_threshold("minElevationDeg", min_el)?;
    }
    if let Some(rate) = sensor.max_azimuth_rate_deg_s {
        positive("maxAzimuthRateDegS", rate)?;
    }
    if let Some(rate) = sensor.max_elevation_rate_deg_s {
        positive("maxElevationRateDegS", rate)?;
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/v1/sensors/schedule",
    operation_id = "scheduleSensorNetwork",
    request_body = SensorScheduleRequest,
    responses(
        (status = 200, description = "Sensor network tracking pass schedule and handovers", body = SensorScheduleResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Sensors"
)]
pub async fn schedule_sensor_network_handler(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Json(req): Json<SensorScheduleRequest>,
) -> Result<Json<SensorScheduleResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;

    if req.sensors.is_empty() {
        return Err(AppError::BadRequest(
            "At least one sensor must be provided in schedule request".to_string(),
        ));
    }
    if req.sensors.len() > 10 {
        return Err(AppError::BadRequest(
            "Maximum 10 sensors allowed per schedule request".to_string(),
        ));
    }
    if req.satellite_ids.is_empty() {
        return Err(AppError::BadRequest(
            "At least one satellite ID must be provided in schedule request".to_string(),
        ));
    }
    if req.satellite_ids.len() > 20 {
        return Err(AppError::BadRequest(
            "Maximum 20 satellites allowed per schedule request".to_string(),
        ));
    }

    let duration_days = in_range("durationDays", req.duration_days.unwrap_or(3.0), 0.1..=14.0)?;
    let start_time = timestamp("start", req.start)?;

    for sensor in &req.sensors {
        validate_sensor(sensor)?;
    }

    let mut sensor_ids = HashSet::new();
    if let Some(id) = req
        .sensors
        .iter()
        .filter_map(|s| s.id)
        .find(|id| !sensor_ids.insert(*id))
    {
        return Err(AppError::BadRequest(format!("Duplicate sensor id {id}")));
    }

    // A repeated satellite id would only repeat its passes.
    let mut seen = HashSet::new();
    let mut satellites = Vec::with_capacity(req.satellite_ids.len());
    for id in req.satellite_ids.iter().filter(|id| seen.insert(**id)) {
        let sat = repo.get_satellite_by_id(*id).await?;
        satellites.push(sat);
    }

    let days_ceil = duration_days.ceil() as u64;
    let sensors_day_cost_ms: u64 = req.sensors.iter().map(pair_day_cost_ms).sum();
    let est_cost_ms = satellites.len() as u64 * days_ceil * sensors_day_cost_ms;

    let engine = repo.compute.clone();
    let (user_id, role) = (claims.sub.clone(), claims.canonical_role());

    let sensors = req.sensors;
    let res = engine
        .run(est_cost_ms, user_id, role, move |cancel| {
            schedule_sensor_network(&satellites, &sensors, start_time, duration_days, &cancel)
        })
        .await??;

    Ok(Json(res))
}

#[utoipa::path(
    post,
    path = "/v1/sensors/passes",
    operation_id = "evaluateSensorPasses",
    request_body = SingleSensorPassesRequest,
    responses(
        (status = 200, description = "Satellite tracking passes over the sensor", body = SensorScheduleResponse),
        (status = 401, description = "Unauthorized - Missing or invalid JWT token", body = ErrorResponse),
        ComputeErrors
    ),
    security(("bearer_auth" = [])),
    tag = "Sensors"
)]
pub async fn evaluate_sensor_passes_handler(
    claims: Claims,
    State(repo): State<SatelliteRepository>,
    Json(req): Json<SingleSensorPassesRequest>,
) -> Result<Json<SensorScheduleResponse>, AppError> {
    claims.require_role(UserRole::Viewer)?;
    validate_sensor(&req.sensor)?;

    let duration_days = in_range("durationDays", req.duration_days.unwrap_or(3.0), 0.1..=14.0)?;
    let start_time = timestamp("start", req.start)?;

    let satellite = repo.get_satellite_by_id(req.satellite_id).await?;
    let days_ceil = duration_days.ceil() as u64;
    let est_cost_ms = days_ceil * pair_day_cost_ms(&req.sensor);

    let engine = repo.compute.clone();
    let (user_id, role) = (claims.sub.clone(), claims.canonical_role());

    let sensor = req.sensor;
    let outcome = engine
        .run(est_cost_ms, user_id, role, move |cancel| {
            find_sensor_passes(&satellite, &sensor, start_time, duration_days, &cancel)
        })
        .await??;

    let end_time = offset_secs(start_time, duration_days * 86_400.0)?;

    Ok(Json(SensorScheduleResponse {
        start: start_time,
        end: end_time,
        is_complete: outcome.is_complete,
        searched_until: outcome.searched_until,
        total_passes: outcome.passes.len(),
        passes: outcome.passes,
        handovers: Vec::new(),
        skipped: Vec::new(),
    }))
}
