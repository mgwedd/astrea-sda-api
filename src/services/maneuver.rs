use crate::error::AppError;
use crate::models::{
    AnomalyDetectionResponse, AnomalyStatus, DetectedManeuver, ManeuverType, ManeuversResponse,
    OrbitalParameterResidual, Satellite, Tle, UndeterminedWindow,
};
use crate::services::astrodynamics::brouwer_mean_semi_major_axis_km;
use chrono::{DateTime, Utc};
use sgp4::Elements;

/// Below this many residuals, median/MAD statistics are not meaningful and no verdict is given.
pub const MIN_RESIDUALS_FOR_STATISTICS: usize = 5;

/// Most trailing segments whose rates make up the quiescent drift baseline.
const BASELINE_WINDOW: usize = 5;
/// Shortest segment a baseline rate is taken over, in days. Element sets hours apart differ mostly
/// by fit noise, and a rate divides that noise by the spacing.
const MIN_SEGMENT_DAYS: f64 = 0.5;
/// Fewer segments than this leaves the residual unset.
const MIN_BASELINE_SEGMENTS: usize = 3;

fn parse_tle(name: &str, tle: &Tle) -> Result<Elements, AppError> {
    crate::services::astrodynamics::parse_tle_elements_raw(name, &tle.line_one, &tle.line_two)
}

fn epoch(e: &Elements) -> DateTime<Utc> {
    DateTime::<Utc>::from_naive_utc_and_offset(e.datetime, Utc)
}

/// Mean elements of every TLE in `history`, oldest first (one per epoch). For each TLE after
/// the first, once the earlier TLEs supply three segments (see `baseline_segments`):
/// - SMA residual = a''(obs) - a_pred, where a'' is the Brouwer mean semi-major axis and
///   a_pred = a''_prev + median(trailing da/dt) * Δt. TLE ṅ and n̈ are fit artifacts and are
///   not used;
/// - inclination residual = Δi - median(trailing di/dt) * Δt.
///
/// Both residuals are `None` until that baseline exists.
pub fn tle_residuals(
    name: &str,
    history: &[Tle],
) -> Result<Vec<OrbitalParameterResidual>, AppError> {
    let mut elements = history
        .iter()
        .map(|t| parse_tle(name, t))
        .collect::<Result<Vec<_>, _>>()?;
    elements.sort_by_key(|e| e.datetime);
    elements.dedup_by_key(|e| e.datetime);

    let days: Vec<f64> = elements
        .iter()
        .map(|e| (e.datetime - elements[0].datetime).num_milliseconds() as f64 / 86_400_000.0)
        .collect();
    let mut out: Vec<OrbitalParameterResidual> = Vec::with_capacity(elements.len());
    for (k, e) in elements.iter().enumerate() {
        let a = brouwer_mean_semi_major_axis_km(e);
        let mut sma_residual = None;
        let mut inc_change = None;
        if let Some(p) = k.checked_sub(1) {
            let dt_days = days[k] - days[p];
            let segments = baseline_segments(&days[..k], dt_days);
            if segments.len() >= MIN_BASELINE_SEGMENTS {
                let drift = |value: &dyn Fn(usize) -> f64| {
                    let mut rates: Vec<f64> = segments
                        .iter()
                        .map(|&(i, j)| (value(j) - value(i)) / (days[j] - days[i]))
                        .collect();
                    rates.sort_by(f64::total_cmp);
                    median(&rates) * dt_days
                };
                sma_residual = Some(
                    a - out[p].mean_semi_major_axis_km - drift(&|i| out[i].mean_semi_major_axis_km),
                );
                inc_change = Some(
                    e.inclination - elements[p].inclination - drift(&|i| elements[i].inclination),
                );
            }
        }
        out.push(OrbitalParameterResidual {
            epoch: epoch(e),
            mean_semi_major_axis_km: a,
            inclination_deg: e.inclination,
            mean_motion_revday: e.mean_motion,
            eccentricity: e.eccentricity,
            bstar_drag: e.drag_term,
            semi_major_axis_residual_km: sma_residual,
            inclination_change_deg: inc_change,
            is_anomaly: false,
        });
    }
    Ok(out)
}

/// Adjoining index pairs `(from, to)` that the drift over the next `dt_days` is estimated from,
/// latest first. `days` holds the earlier epochs, ascending.
///
/// Each segment is at least half as long as `dt_days`, so noise in its rate is at most doubled when
/// the rate is carried across `dt_days`, and at least `MIN_SEGMENT_DAYS` long. With evenly spaced
/// epochs of a day or more the segments are the consecutive pairs.
fn baseline_segments(days: &[f64], dt_days: f64) -> Vec<(usize, usize)> {
    // A millisecond of slack for rounded epochs.
    let min_len = MIN_SEGMENT_DAYS.max(dt_days / 2.0) - 1e-8;
    let mut segments = Vec::with_capacity(BASELINE_WINDOW);
    let mut to = days.len() - 1;
    for from in (0..to).rev() {
        if days[to] - days[from] >= min_len {
            segments.push((from, to));
            if segments.len() == BASELINE_WINDOW {
                break;
            }
            to = from;
        }
    }
    segments
}

/// Candidate maneuvers: consecutive-TLE windows whose detrended SMA residual or inclination
/// residual exceeds the thresholds. Windows that meet a threshold before a drift baseline
/// exists are returned separately and are not counted as maneuvers. Only windows ending
/// inside [start, end] are reported.
pub fn reconstruct_maneuvers(
    satellite: &Satellite,
    history: &[Tle],
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
    min_sma_change_km: f64,
    min_inc_change_deg: f64,
) -> Result<ManeuversResponse, AppError> {
    let residuals = tle_residuals(&satellite.name, history)?;

    let mut maneuvers = Vec::new();
    let mut undetermined_windows = Vec::new();
    for w in residuals.windows(2) {
        if start_time.is_some_and(|s| w[1].epoch < s) || end_time.is_some_and(|e| w[1].epoch > e) {
            continue;
        }
        let da_raw = w[1].mean_semi_major_axis_km - w[0].mean_semi_major_axis_km;
        let di_raw = w[1].inclination_deg - w[0].inclination_deg;
        let (Some(da), Some(di)) = (
            w[1].semi_major_axis_residual_km,
            w[1].inclination_change_deg,
        ) else {
            if da_raw.abs() >= min_sma_change_km || di_raw.abs() >= min_inc_change_deg {
                undetermined_windows.push(UndeterminedWindow {
                    window_start: w[0].epoch,
                    window_end: w[1].epoch,
                    semi_major_axis_change_km: da_raw,
                    inclination_change_deg: di_raw,
                });
            }
            continue;
        };
        let sma_flag = da.abs() >= min_sma_change_km;
        let inc_flag = di.abs() >= min_inc_change_deg;
        let maneuver_type = match (sma_flag, inc_flag) {
            (true, true) => ManeuverType::Combined,
            (true, false) if da > 0.0 => ManeuverType::SemiMajorAxisIncrease,
            (true, false) => ManeuverType::SemiMajorAxisDecrease,
            (false, true) => ManeuverType::InclinationChange,
            (false, false) => continue,
        };
        maneuvers.push(DetectedManeuver {
            window_start: w[0].epoch,
            window_end: w[1].epoch,
            semi_major_axis_residual_km: da,
            inclination_change_deg: di,
            maneuver_type,
        });
    }

    Ok(ManeuversResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        tle_epochs_analyzed: residuals.len(),
        total_maneuvers_detected: maneuvers.len(),
        maneuvers,
        undetermined_windows,
    })
}

fn median(sorted: &[f64]) -> f64 {
    let m = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[m - 1] + sorted[m]) / 2.0
    } else {
        sorted[m]
    }
}

/// Robust z-scores |x - median| / (1.4826 · MAD). A zero MAD gives 0 for values equal to
/// the median and +inf otherwise.
fn robust_z_scores(xs: &[f64]) -> Vec<f64> {
    let mut sorted = xs.to_vec();
    sorted.sort_by(f64::total_cmp);
    let med = median(&sorted);
    let mut dev: Vec<f64> = xs.iter().map(|x| (x - med).abs()).collect();
    dev.sort_by(f64::total_cmp);
    let scale = 1.4826 * median(&dev);
    xs.iter()
        .map(|x| {
            let d = (x - med).abs();
            if d == 0.0 {
                0.0
            } else {
                d / scale
            }
        })
        .collect()
}

/// Flags residuals that are both outliers against this object's own residual history
/// (robust z-score >= threshold_sigma) and larger than the absolute thresholds.
pub fn detect_anomalies(
    satellite: &Satellite,
    history: &[Tle],
    threshold_sigma: f64,
    min_sma_change_km: f64,
    min_inc_change_deg: f64,
) -> Result<AnomalyDetectionResponse, AppError> {
    let mut residuals = tle_residuals(&satellite.name, history)?;
    // Index into `residuals` with both of its values; entries without a baseline are absent.
    let scored: Vec<(usize, f64, f64)> = residuals
        .iter()
        .enumerate()
        .filter_map(|(i, r)| Some((i, r.semi_major_axis_residual_km?, r.inclination_change_deg?)))
        .collect();

    if scored.len() < MIN_RESIDUALS_FOR_STATISTICS {
        return Ok(AnomalyDetectionResponse {
            satellite_id: satellite.id,
            satellite_name: satellite.name.clone(),
            status: AnomalyStatus::InsufficientData,
            anomalies_detected: 0,
            residual_history: residuals,
        });
    }

    let z_sma = robust_z_scores(&scored.iter().map(|s| s.1).collect::<Vec<_>>());
    let z_inc = robust_z_scores(&scored.iter().map(|s| s.2).collect::<Vec<_>>());
    for ((i, da, di), (z_sma, z_inc)) in scored.into_iter().zip(z_sma.into_iter().zip(z_inc)) {
        residuals[i].is_anomaly = (da.abs() >= min_sma_change_km && z_sma >= threshold_sigma)
            || (di.abs() >= min_inc_change_deg && z_inc >= threshold_sigma);
    }
    let anomalies_detected = residuals.iter().filter(|r| r.is_anomaly).count();

    Ok(AnomalyDetectionResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        status: if anomalies_detected > 0 {
            AnomalyStatus::AnomalyDetected
        } else {
            AnomalyStatus::Nominal
        },
        anomalies_detected,
        residual_history: residuals,
    })
}
