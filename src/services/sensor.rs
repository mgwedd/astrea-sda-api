use chrono::{DateTime, Duration, Utc};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::f64::consts::PI;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error::AppError;
use crate::models::{
    HorizonMaskPoint, Satellite, ScheduledSensorPass, SensorDefinition, SensorHandover,
    SensorScheduleResponse, TrackingRates,
};
use crate::services::astrodynamics::{
    best_visible_instant, calculate_local_sidereal_time, ecf_to_sez, ecf_to_sez_velocity,
    eci_to_ecf, eci_to_ecf_velocity, find_windows, grid_max, skipped,
};
use crate::services::ephemeris::{offset_secs, Ephemeris};

/// Terrain horizon profile, normalised and sorted by azimuth once.
pub struct HorizonMask(Vec<(f64, f64)>);

impl HorizonMask {
    /// Errors when a point is not finite.
    pub fn new(points: &[HorizonMaskPoint]) -> Result<Self, AppError> {
        if !points
            .iter()
            .all(|p| p.azimuth_deg.is_finite() && p.elevation_deg.is_finite())
        {
            return Err(AppError::BadRequest(
                "horizon mask points must be finite numbers".to_string(),
            ));
        }
        let mut sorted: Vec<(f64, f64)> = points
            .iter()
            .map(|p| (p.azimuth_deg.rem_euclid(360.0), p.elevation_deg))
            .collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        Ok(Self(sorted))
    }

    /// Minimum horizon elevation at an azimuth: piecewise linear with wrap-around at 360 degrees,
    /// 0 for an empty mask.
    pub fn elevation(&self, azimuth_deg: f64) -> f64 {
        let (Some(&(az_first, el_first)), Some(&(az_last, el_last))) =
            (self.0.first(), self.0.last())
        else {
            return 0.0;
        };
        let az = azimuth_deg.rem_euclid(360.0);

        // First point at or beyond `az`; the segment before it holds the azimuth
        let next = self.0.partition_point(|p| p.0 < az);
        let (from, to, dist) = if next == 0 || next == self.0.len() {
            let to = (az_first + 360.0, el_first);
            ((az_last, el_last), to, (az - az_last).rem_euclid(360.0))
        } else {
            let from = self.0[next - 1];
            (from, self.0[next], az - from.0)
        };
        let span = to.0 - from.0;
        if span < 1e-9 {
            return to.1;
        }
        from.1 + dist / span * (to.1 - from.1)
    }
}

/// Computes instantaneous range rate, azimuth angular tracking rate, and elevation
/// angular tracking rate from Topocentric SEZ position (km) and velocity (km/s).
///
/// At the exact zenith the azimuth rate of a moving target is unbounded and returned as infinity,
/// and the elevation rate is that of the target leaving the zenith. Errors at zero range.
pub fn calculate_tracking_rates(
    pos_sez: [f64; 3],
    vel_sez: [f64; 3],
) -> Result<TrackingRates, AppError> {
    let [s, e, z] = pos_sez;
    let [vs, ve, vz] = vel_sez;

    let range = (s * s + e * e + z * z).sqrt();
    if !range.is_finite() || range < 1e-6 {
        return Err(AppError::BadRequest(format!(
            "tracking rates are undefined at a range of {range} km from the sensor"
        )));
    }

    // Range rate: d(rho)/dt = (s*vs + e*ve + z*vz) / rho in km/s
    let range_rate_kms = (s * vs + e * ve + z * vz) / range;

    // Horizontal range: rho_h^2 = s^2 + e^2
    let rho_h_sq = s * s + e * e;
    let (az_rate, el_rate) = if rho_h_sq > 0.0 {
        (
            // d(atan2(e, -s))/dt = (-s*ve + e*vs) / rho_h^2 in rad/s
            (-s * ve + e * vs) / rho_h_sq,
            // d(asin(z / rho))/dt = (rho * vz - z * range_rate) / (rho * rho_h) in rad/s
            (range * vz - z * range_rate_kms) / (range * rho_h_sq.sqrt()),
        )
    } else {
        let v_h = vs.hypot(ve);
        let az_rate = if v_h > 0.0 { f64::INFINITY } else { 0.0 };
        (az_rate, -z.signum() * v_h / range)
    };

    Ok(TrackingRates {
        range_rate_kms,
        azimuth_rate_deg_s: az_rate * (180.0 / PI),
        elevation_rate_deg_s: el_rate * (180.0 / PI),
    })
}

/// Topocentric state bundle containing look angles, slant range, and tracking rates.
#[derive(Debug, Clone, PartialEq)]
pub struct TopocentricState {
    pub azimuth_deg: f64,
    pub elevation_deg: f64,
    pub range_km: f64,
    pub rates: TrackingRates,
}

/// Evaluates Topocentric SEZ state, look angles, and rates at a given epoch using an Ephemeris.
pub fn topocentric_state_from_ephemeris(
    ephem: &Ephemeris,
    lat_deg: f64,
    lon_deg: f64,
    alt_km: f64,
    time: DateTime<Utc>,
) -> Result<TopocentricState, AppError> {
    let pred = ephem.propagate(time)?;
    let lst = calculate_local_sidereal_time(time, 0.0);
    let sat_ecf = eci_to_ecf(pred.position, lst);
    let sat_vel_ecf = eci_to_ecf_velocity(pred.position, pred.velocity, lst);

    let pos_sez = ecf_to_sez(sat_ecf, lat_deg, lon_deg, alt_km);
    let vel_sez = ecf_to_sez_velocity(sat_vel_ecf, lat_deg, lon_deg);

    let s = pos_sez[0];
    let e = pos_sez[1];
    let z = pos_sez[2];

    let range_km = (s * s + e * e + z * z).sqrt();
    let elevation_deg = (z / range_km).clamp(-1.0, 1.0).asin().to_degrees();
    let azimuth_deg = e.atan2(-s).to_degrees().rem_euclid(360.0);
    let rates = calculate_tracking_rates(pos_sez, vel_sez)?;

    Ok(TopocentricState {
        azimuth_deg,
        elevation_deg,
        range_km,
        rates,
    })
}

/// Largest angular rate reported; the azimuth rate is unbounded at the exact zenith, which JSON
/// cannot express.
const MAX_REPORTED_RATE_DEG_S: f64 = 1e6;

/// Passes found for one satellite and one sensor, and how far the search got.
pub struct SensorPassOutcome {
    pub passes: Vec<ScheduledSensorPass>,
    pub is_complete: bool,
    pub searched_until: DateTime<Utc>,
}

/// Finds all tracking passes for a single satellite over a specific ground sensor,
/// evaluating custom 360-degree horizon profiles, mount slewing rates, and optical constraints.
pub fn find_sensor_passes(
    satellite: &Satellite,
    sensor: &SensorDefinition,
    start_time: DateTime<Utc>,
    duration_days: f64,
    cancel: &CancellationToken,
) -> Result<SensorPassOutcome, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    find_sensor_passes_with(&ephem, satellite, sensor, start_time, duration_days, cancel)
}

pub(crate) fn find_sensor_passes_with(
    ephem: &Ephemeris,
    satellite: &Satellite,
    sensor: &SensorDefinition,
    start_time: DateTime<Utc>,
    duration_days: f64,
    cancel: &CancellationToken,
) -> Result<SensorPassOutcome, AppError> {
    if !duration_days.is_finite() {
        return Err(AppError::BadRequest(
            "duration must be a finite number of days".to_string(),
        ));
    }
    let days = duration_days.clamp(0.1, 14.0);
    let end = offset_secs(start_time, days * 86_400.0)?;
    let alt_km = sensor.alt_m / 1000.0;
    let min_el = sensor.min_elevation_deg.unwrap_or(10.0).clamp(-10.0, 89.0);
    let mask = match sensor.horizon_mask.as_deref() {
        None | Some([]) => None,
        Some(points) => Some(HorizonMask::new(points)?),
    };

    let sensor_id = sensor.id.unwrap_or_else(Uuid::new_v4);

    let state = |t: DateTime<Utc>| {
        topocentric_state_from_ephemeris(ephem, sensor.lat, sensor.lon, alt_km, t)
    };
    let above_minimum = |t: DateTime<Utc>| Ok(state(t)?.elevation_deg - min_el);
    // Visibility margin: elevation - max(min_elevation, horizon_mask(azimuth))
    let margin = |t: DateTime<Utc>| {
        let st = state(t)?;
        let cutoff = mask
            .as_ref()
            .map_or(min_el, |m| min_el.max(m.elevation(st.azimuth_deg)));
        Ok(st.elevation_deg - cutoff)
    };
    let round = |x: f64, scale: f64| (x * scale).round() / scale;
    let reported_rate = |x: f64| {
        round(
            x.clamp(-MAX_REPORTED_RATE_DEG_S, MAX_REPORTED_RATE_DEG_S),
            1000.0,
        )
    };

    // The mask can only shorten the passes above the minimum elevation, but it can leave openings
    // far shorter than a minute, so those passes are searched again on a finer grid.
    let unmasked = find_windows(
        &above_minimum,
        start_time,
        end,
        Duration::minutes(1),
        cancel,
    )?;
    let mut cut = unmasked.cut;
    let mut windows = unmasked.windows;
    if mask.is_some() {
        let passes = std::mem::take(&mut windows);
        for (from, to) in passes {
            let open = find_windows(&margin, from, to, Duration::seconds(5), cancel)?;
            windows.extend(open.windows);
            if let Some(found) = open.cut {
                cut = Some(found);
                break;
            }
        }
    }

    let mut passes = Vec::new();
    for (aos_time, los_time) in windows {
        if cancel.is_cancelled() {
            return Err(crate::services::ephemeris::cancelled());
        }
        let elevation = |t| state(t).map(|s| s.elevation_deg);
        let tca_time = grid_max(elevation, aos_time, los_time, Duration::minutes(1))?;
        let (aos_state, tca_state, los_state) =
            (state(aos_time)?, state(tca_time)?, state(los_time)?);

        // Peak rates: best 5 s sample, refined, since a near-zenith azimuth peak lasts under a
        // second. The azimuth peak sits next to the elevation peak, so that is tried as well.
        let az_rate = |t| state(t).map(|s| s.rates.azimuth_rate_deg_s.abs());
        let el_rate = |t| state(t).map(|s| s.rates.elevation_rate_deg_s.abs());
        // Widened for passes over 4 h, which only slowly moving objects have.
        let step = Duration::seconds(5).max((los_time - aos_time) / 2880);
        let peak_az_rate = az_rate(grid_max(az_rate, aos_time, los_time, step)?)?
            .max(tca_state.rates.azimuth_rate_deg_s.abs());
        let peak_el_rate = el_rate(grid_max(el_rate, aos_time, los_time, step)?)?;

        let within = |value: f64, limit: Option<f64>| limit.is_none_or(|l| value <= l);
        let is_mount_feasible = within(tca_state.elevation_deg, sensor.max_elevation_deg)
            && within(peak_az_rate, sensor.max_azimuth_rate_deg_s)
            && within(peak_el_rate, sensor.max_elevation_rate_deg_s);

        let visible = best_visible_instant(
            ephem, sensor.lat, sensor.lon, alt_km, aos_time, tca_time, los_time,
        )?;
        if sensor.optical_only.unwrap_or(false) && visible.is_none() {
            continue;
        }

        let duration_sec = (los_time - aos_time).num_milliseconds() as f64 / 1000.0;
        passes.push(ScheduledSensorPass {
            pass_id: passes.len() + 1,
            sensor_id,
            sensor_name: sensor.name.clone(),
            satellite_id: satellite.id,
            satellite_name: satellite.name.clone(),
            aos_time,
            aos_azimuth_deg: round(aos_state.azimuth_deg, 100.0),
            aos_elevation_deg: round(aos_state.elevation_deg, 100.0),
            tca_time,
            tca_azimuth_deg: round(tca_state.azimuth_deg, 100.0),
            max_elevation_deg: round(tca_state.elevation_deg, 100.0),
            tca_range_km: round(tca_state.range_km, 10.0),
            tca_range_rate_kms: round(tca_state.rates.range_rate_kms, 1000.0),
            tca_azimuth_rate_deg_s: reported_rate(tca_state.rates.azimuth_rate_deg_s),
            tca_elevation_rate_deg_s: reported_rate(tca_state.rates.elevation_rate_deg_s),
            peak_azimuth_rate_deg_s: reported_rate(peak_az_rate),
            peak_elevation_rate_deg_s: reported_rate(peak_el_rate),
            is_mount_feasible,
            is_optical_visible: visible.is_some(),
            best_visible_time: visible,
            los_time,
            los_azimuth_deg: round(los_state.azimuth_deg, 100.0),
            los_elevation_deg: round(los_state.elevation_deg, 100.0),
            duration_seconds: round(duration_sec, 10.0),
        });
    }

    Ok(SensorPassOutcome {
        passes,
        is_complete: cut.is_none(),
        searched_until: cut.map_or(end, |(t, _)| t),
    })
}

/// Longest tracking gap still reported as a handover.
const MAX_HANDOVER_GAP_S: f64 = 3600.0;

/// Handovers between different sensors tracking the same satellite, by time.
///
/// Every pair of passes that overlap is a handover at the later AOS, with the time both sensors
/// see the satellite: min(LOS_A, LOS_B) - AOS_B. A pass that no earlier pass overlaps is paired
/// with the one that ended last before it, when that is another sensor's and at most an hour ago;
/// the gap is a negative overlap.
pub fn find_handovers(passes: &[ScheduledSensorPass]) -> Vec<SensorHandover> {
    let mut by_satellite: BTreeMap<Uuid, Vec<&ScheduledSensorPass>> = BTreeMap::new();
    for p in passes {
        by_satellite.entry(p.satellite_id).or_default().push(p);
    }

    let mut handovers = Vec::new();
    for sat_passes in by_satellite.values_mut() {
        sat_passes.sort_by_key(|p| p.aos_time);
        for (i, b) in sat_passes.iter().enumerate() {
            let mut record = |a: &ScheduledSensorPass, overlap_s: f64| {
                if a.sensor_id != b.sensor_id {
                    handovers.push(SensorHandover {
                        satellite_id: b.satellite_id,
                        satellite_name: b.satellite_name.clone(),
                        from_sensor_id: a.sensor_id,
                        from_sensor_name: a.sensor_name.clone(),
                        to_sensor_id: b.sensor_id,
                        to_sensor_name: b.sensor_name.clone(),
                        handover_time: b.aos_time,
                        overlap_seconds: (overlap_s * 10.0).round() / 10.0,
                    });
                }
            };
            let seconds = |d: Duration| d.num_milliseconds() as f64 / 1000.0;
            let earlier = &sat_passes[..i];
            let mut overlapped = false;
            for a in earlier.iter().filter(|a| a.los_time >= b.aos_time) {
                overlapped = true;
                record(a, seconds(a.los_time.min(b.los_time) - b.aos_time));
            }
            if !overlapped {
                let earlier_other = earlier
                    .iter()
                    .filter(|a| a.sensor_id != b.sensor_id)
                    .max_by_key(|a| a.los_time);
                if let Some(a) = earlier_other {
                    let gap = seconds(b.aos_time - a.los_time);
                    if (0.0..=MAX_HANDOVER_GAP_S).contains(&gap) {
                        record(a, -gap);
                    }
                }
            }
        }
    }
    handovers.sort_by_key(|h| h.handover_time);
    handovers
}

/// Multi-station sensor network scheduler generating unified pass schedules and inter-sensor
/// handovers. A satellite that cannot be propagated is listed in `skipped` and does not affect the
/// others; when that is all of them, the first failure is returned.
pub fn schedule_sensor_network(
    satellites: &[Satellite],
    sensors: &[SensorDefinition],
    start_time: DateTime<Utc>,
    duration_days: f64,
    cancel: &CancellationToken,
) -> Result<SensorScheduleResponse, AppError> {
    let mut normalized_sensors = sensors.to_vec();
    for s in &mut normalized_sensors {
        s.id.get_or_insert_with(Uuid::new_v4);
    }

    let days = if duration_days.is_finite() {
        duration_days.clamp(0.1, 14.0)
    } else {
        duration_days
    };
    let end_time = offset_secs(start_time, days * 86_400.0)?;

    let screened: Vec<Result<SensorPassOutcome, AppError>> = satellites
        .par_iter()
        .map(|sat| {
            if cancel.is_cancelled() {
                return Err(crate::services::ephemeris::cancelled());
            }
            let ephem = Ephemeris::from_satellite(sat)?;
            let mut passes = Vec::new();
            let mut is_complete = true;
            let mut searched_until = end_time;
            for sensor in &normalized_sensors {
                let outcome = find_sensor_passes_with(
                    &ephem,
                    sat,
                    sensor,
                    start_time,
                    duration_days,
                    cancel,
                )?;
                passes.extend(outcome.passes);
                if !outcome.is_complete {
                    is_complete = false;
                    searched_until = searched_until.min(outcome.searched_until);
                }
            }
            Ok(SensorPassOutcome {
                passes,
                is_complete,
                searched_until,
            })
        })
        .collect();

    let mut all_passes = Vec::new();
    let mut skipped_satellites = Vec::new();
    let mut first_error = None;
    let mut is_complete = true;
    let mut searched_until = end_time;
    for (sat, outcome) in satellites.iter().zip(screened) {
        match outcome {
            Ok(outcome) => {
                all_passes.extend(outcome.passes);
                if !outcome.is_complete {
                    is_complete = false;
                    searched_until = searched_until.min(outcome.searched_until);
                }
            }
            Err(e @ AppError::Sgp4Error(_)) => {
                skipped_satellites.push(skipped(sat, &e));
                first_error.get_or_insert(e);
                is_complete = false;
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(e) = first_error.filter(|_| skipped_satellites.len() == satellites.len()) {
        return Err(e);
    }

    all_passes.sort_by_key(|a| a.aos_time);
    for (idx, p) in all_passes.iter_mut().enumerate() {
        p.pass_id = idx + 1;
    }

    Ok(SensorScheduleResponse {
        start: start_time,
        end: end_time,
        is_complete,
        searched_until,
        total_passes: all_passes.len(),
        handovers: find_handovers(&all_passes),
        passes: all_passes,
        skipped: skipped_satellites,
    })
}
