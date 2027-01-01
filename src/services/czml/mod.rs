//! CZML output for Cesium. `packet` holds the stateless builders; this module
//! composes them into documents from sampled trajectories.

mod packet;

use crate::error::AppError;
use crate::models::{
    GroundTrackPoint, LightingState, Satellite, SatellitePass, SceneLayer, SceneRequest,
};
use crate::services::astrodynamics::{
    calculate_local_sidereal_time, ecf_to_eci, find_conjunctions, get_satellite_lighting_state,
    is_same_catalogue_object, observer_geodetic_to_ecf,
};
use crate::services::ephemeris::{Ephemeris, Samples};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Largest sample spacing for which degree-5 Lagrange stays under ~1 m for
/// LEO and Molniya (measured, docs/CZML_VIEWER_LOG.md R1).
pub const MAX_STEP_SECS: usize = 120;

/// Maximum layers per composed scene.
pub const MAX_SCENE_LAYERS: usize = 20;
/// Maximum duration in hours for a composed scene.
pub const MAX_SCENE_DURATION_HOURS: f64 = 24.0;
/// Maximum samples per track in a scene.
pub const MAX_SAMPLES_PER_TRACK: usize = 2000;

/// Rejects sample spacing too coarse for the interpolation we declare.
pub fn check_step(step_seconds: usize) -> Result<(), AppError> {
    if step_seconds > MAX_STEP_SECS {
        return Err(AppError::BadRequest(format!(
            "step_seconds must be <= {MAX_STEP_SECS} for CZML output"
        )));
    }
    Ok(())
}

/// Validates scene parameters and caps before calculation.
pub fn check_scene_request(req: &SceneRequest) -> Result<(), AppError> {
    if req.layers.is_empty() {
        return Err(AppError::BadRequest(
            "Scene must contain at least 1 layer".into(),
        ));
    }
    if req.layers.len() > MAX_SCENE_LAYERS {
        return Err(AppError::BadRequest(format!(
            "Scene exceeds maximum of {MAX_SCENE_LAYERS} layers"
        )));
    }
    let duration_hours = req.duration_hours.unwrap_or(6.0);
    if !(duration_hours > 0.0 && duration_hours <= MAX_SCENE_DURATION_HOURS) {
        return Err(AppError::BadRequest(format!(
            "duration_hours must be between 0.0 and {MAX_SCENE_DURATION_HOURS}"
        )));
    }
    let step_seconds = req.step_seconds.unwrap_or(30);
    if step_seconds == 0 || step_seconds > MAX_STEP_SECS {
        return Err(AppError::BadRequest(format!(
            "step_seconds must be between 1 and {MAX_STEP_SECS} for CZML output"
        )));
    }
    // Both endpoints are sampled, as in `Ephemeris::check_range`.
    let samples = (duration_hours * 3600.0 / step_seconds as f64).floor() as usize + 1;
    if samples > MAX_SAMPLES_PER_TRACK {
        return Err(AppError::BadRequest(format!(
            "Samples per track ({samples}) exceeds maximum of {MAX_SAMPLES_PER_TRACK} (increase step_seconds or reduce duration)"
        )));
    }
    Ok(())
}

const TRACK_RGBA: [u8; 4] = [0, 255, 255, 255];

struct Track<'a> {
    id: String,
    name: &'a str,
    points: Vec<GroundTrackPoint>,
}

/// One document, one entity per non-empty track; clock spans all tracks.
fn tracks_document(title: &str, tracks: &[Track]) -> Value {
    let bounds = tracks
        .iter()
        .filter_map(|t| Some((t.points.first()?.timestamp, t.points.last()?.timestamp)));
    let (Some(start), Some(end)) = (bounds.clone().map(|b| b.0).min(), bounds.map(|b| b.1).max())
    else {
        return json!([]);
    };
    let mut doc = vec![packet::document(title, start, end)];
    for t in tracks.iter().filter(|t| !t.points.is_empty()) {
        let (first, last) = (
            t.points[0].timestamp,
            t.points[t.points.len() - 1].timestamp,
        );
        doc.push(json!({
            "id": t.id,
            "name": t.name,
            "availability": packet::availability(first, last),
            "position": packet::sampled_position(
                first,
                t.points.iter().map(|p| (p.timestamp, p.position_ecf_km)),
            ),
            "path": packet::path(TRACK_RGBA),
        }));
    }
    Value::Array(doc)
}

/// Single-satellite trajectory document. Empty input yields an empty document.
pub fn trajectory_document(id: Uuid, name: &str, points: &[GroundTrackPoint]) -> Value {
    let track = Track {
        id: id.to_string(),
        name,
        points: points.to_vec(),
    };
    tracks_document(&format!("Trajectory for {name}"), &[track])
}

/// Sample spacing inside a pass; well under `MAX_STEP_SECS`.
const PASS_STEP_SECS: usize = 30;

/// Spacing for a pass of `span_secs`: 30 s, widened so that a multi-day pass (GEO, HEO) stays
/// inside `MAX_SAMPLES_PER_TRACK`. Only slow, distant objects stay up long enough to need it.
fn pass_step_secs(span_secs: i64) -> usize {
    // Two samples of headroom: the inclusive start and the exact end point.
    (span_secs.max(0) as usize)
        .div_ceil(MAX_SAMPLES_PER_TRACK - 2)
        .max(PASS_STEP_SECS)
}

/// Samples `[start, end]` every `step_secs`, always finishing exactly at `end`.
fn sample_through(
    eph: &Ephemeris,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step_secs: usize,
    cancel: &CancellationToken,
) -> Result<Samples, AppError> {
    let span = (end - start).num_seconds().max(1) as usize;
    let mut s = eph.sample(start, span, step_secs, cancel)?;
    // sample() floors span/step, so the last grid point can fall short of `end`.
    if s.points.last().is_some_and(|l| l.timestamp < end) {
        match eph.at(end) {
            Ok(last) => s.points.push(last),
            Err(_) => s.dropped += 1,
        }
    }
    Ok(s)
}

/// One entity per pass, sampled over [AOS, LOS] (re-propagated; passes carry
/// events only). Also returns how many sample instants SGP4 could not produce.
/// Pass count and window follow the passes endpoint, not the scene caps.
pub fn passes_document(
    satellite: &Satellite,
    passes: &[SatellitePass],
    cancel: &CancellationToken,
) -> Result<(Value, usize), AppError> {
    let eph = Ephemeris::from_satellite(satellite)?;
    let mut dropped_total = 0;
    let tracks = passes
        .iter()
        .map(|p| {
            let step = pass_step_secs((p.los_time - p.aos_time).num_seconds());
            let Samples { points, dropped } =
                sample_through(&eph, p.aos_time, p.los_time, step, cancel)?;
            dropped_total += dropped;
            Ok(Track {
                id: format!("{}-pass-{}", satellite.id, p.pass_id),
                name: &satellite.name,
                points,
            })
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    let doc = tracks_document(&format!("Passes for {}", satellite.name), &tracks);
    Ok((doc, dropped_total))
}

/// Composes multiple scene layers into a single cohesive CZML document.
pub fn compose_scene(
    name: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step_seconds: usize,
    layers: &[SceneLayer],
    satellites: &HashMap<Uuid, Satellite>,
    cancel: &CancellationToken,
) -> Result<(Vec<Value>, usize), AppError> {
    Ephemeris::check_range((end - start).num_seconds().max(0) as usize, step_seconds)?;
    let mut doc = vec![packet::document(name, start, end)];
    let mut dropped_total = 0;

    for (layer_idx, layer) in layers.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(AppError::InternalServerError(
                "Computation cancelled".into(),
            ));
        }

        match layer {
            SceneLayer::Groundtrack {
                satellite_id,
                label,
                rgba,
            } => {
                let satellite = satellites.get(satellite_id).ok_or(AppError::NotFound)?;
                let eph = Ephemeris::from_satellite(satellite)?;
                let Samples { points, dropped } =
                    sample_through(&eph, start, end, step_seconds, cancel)?;
                dropped_total += dropped;
                if !points.is_empty() {
                    let (first, last) = (points[0].timestamp, points[points.len() - 1].timestamp);
                    let display_name = label.as_deref().unwrap_or(&satellite.name);
                    let color = rgba.unwrap_or(TRACK_RGBA);
                    doc.push(json!({
                        "id": format!("{satellite_id}-layer-{layer_idx}"),
                        "name": display_name,
                        "availability": packet::availability(first, last),
                        "position": packet::sampled_position(
                            first,
                            points.iter().map(|p| (p.timestamp, p.position_ecf_km)),
                        ),
                        "path": packet::path(color),
                    }));
                }
            }
            SceneLayer::Passes {
                satellite_id,
                observer,
                min_elevation,
                label,
            } => {
                let satellite = satellites.get(satellite_id).ok_or(AppError::NotFound)?;
                let eph = Ephemeris::from_satellite(satellite)?;
                let min_el = min_elevation.unwrap_or(10.0);
                let alt_m = observer.alt_m.unwrap_or(0.0);
                let days = ((end - start).num_seconds() as f64 / 86400.0)
                    .ceil()
                    .max(1.0) as usize;
                let sched = crate::services::astrodynamics::find_pass_schedule(
                    satellite,
                    observer.lat,
                    observer.lon,
                    alt_m,
                    start,
                    min_el,
                    days,
                    false,
                    cancel,
                )?;

                let observer_id = format!("{satellite_id}-layer-{layer_idx}-observer");
                let obs_ecf = observer_geodetic_to_ecf(observer.lat, observer.lon, alt_m / 1000.0);
                doc.push(json!({
                    "id": observer_id,
                    "name": "Observer",
                    "availability": packet::availability(start, end),
                    "position": packet::fixed_position(obs_ecf),
                    "point": packet::point(7.0, [255, 255, 255, 255]),
                }));

                if !sched.is_complete && sched.searched_until < end {
                    doc.push(json!({
                        "id": format!("{satellite_id}-layer-{layer_idx}-status"),
                        "name": format!(
                            "{} - Passes searched only until {}",
                            label.as_deref().unwrap_or(&satellite.name),
                            sched.searched_until.to_rfc3339_opts(SecondsFormat::Secs, true),
                        ),
                        "availability": packet::availability(start, end),
                    }));
                }

                for p in &sched.passes {
                    if p.los_time <= start || p.aos_time >= end {
                        continue;
                    }
                    let pass_start = p.aos_time.max(start);
                    let pass_end = p.los_time.min(end);
                    let step = pass_step_secs((pass_end - pass_start).num_seconds());
                    let Samples { points, dropped } =
                        sample_through(&eph, pass_start, pass_end, step, cancel)?;
                    dropped_total += dropped;
                    if !points.is_empty() {
                        let display_name = format!(
                            "{} - Pass {}",
                            label.as_deref().unwrap_or(&satellite.name),
                            p.pass_id
                        );
                        let pass_id =
                            format!("{satellite_id}-layer-{layer_idx}-pass-{}", p.pass_id);
                        doc.push(json!({
                            "id": pass_id,
                            "name": display_name,
                            "availability": packet::availability(pass_start, pass_end),
                            "position": packet::sampled_position(
                                pass_start,
                                points.iter().map(|pt| (pt.timestamp, pt.position_ecf_km)),
                            ),
                            "path": packet::path([255, 165, 0, 255]),
                        }));
                        doc.push(json!({
                            "id": format!("{pass_id}-los"),
                            "name": format!("{display_name} line of sight"),
                            "availability": packet::availability(pass_start, pass_end),
                            "polyline": packet::referenced_polyline(
                                &observer_id,
                                &pass_id,
                                [255, 165, 0, 180],
                                1.5,
                            ),
                        }));
                    }
                }
            }
            SceneLayer::Conjunction {
                primary_id,
                secondary_id,
                max_distance_km,
                label,
            } => {
                let primary = satellites.get(primary_id).ok_or(AppError::NotFound)?;
                let secondary = satellites.get(secondary_id).ok_or(AppError::NotFound)?;
                let max_dist = max_distance_km.unwrap_or(10.0);
                let duration_hours = ((end - start).num_seconds() as f64 / 3600.0)
                    .ceil()
                    .max(1.0) as i64;
                let base_label = label.as_deref().unwrap_or("Conjunction");
                let status = |text: String| {
                    json!({
                        "id": format!("{primary_id}-{secondary_id}-layer-{layer_idx}-status"),
                        "name": format!("{base_label} - {text}"),
                        "availability": packet::availability(start, end),
                    })
                };
                if is_same_catalogue_object(primary, secondary) {
                    doc.push(status(
                        "Not screened (both ids are the same object)".to_string(),
                    ));
                    continue;
                }
                let mut c_res = find_conjunctions(
                    &[primary.clone(), secondary.clone()],
                    start,
                    max_dist,
                    duration_hours,
                    1000,
                    cancel,
                )?;
                // Screening runs in whole hours; keep to the scene's own window.
                let screened = c_res.results.len();
                c_res.results.retain(|m| m.closest_approach_time <= end);
                let after_end = screened > c_res.results.len();
                if let Some(s) = c_res.skipped.first() {
                    return Err(AppError::Sgp4Error(format!(
                        "{} could not be screened: {}",
                        s.satellite_name, s.reason
                    )));
                }
                dropped_total += c_res.dropped_samples;

                let eph_p = Ephemeris::from_satellite(primary)?;
                let eph_s = Ephemeris::from_satellite(secondary)?;

                for (idx, m) in c_res.results.iter().enumerate() {
                    let p_p = eph_p.at(m.closest_approach_time)?;
                    let p_s = eph_s.at(m.closest_approach_time)?;
                    // Marker (point + label) at TCA
                    let when = if m.is_boundary { "Window edge" } else { "TCA" };
                    doc.push(json!({
                        "id": format!("{primary_id}-{secondary_id}-layer-{layer_idx}-tca-{idx}"),
                        "name": format!("{base_label} - {when} ({:.2} km)", m.min_distance_km),
                        "availability": packet::availability(start, end),
                        "position": packet::fixed_position(p_p.position_ecf_km),
                        "properties": {
                            "closestApproachTime": m.closest_approach_time,
                            "missDistanceKm": m.min_distance_km,
                            "isBoundary": m.is_boundary,
                        },
                        "point": packet::point(8.0, [255, 50, 50, 255]),
                        "label": packet::label(
                            &format!("{when}: {:.2} km @ {}", m.min_distance_km, m.closest_approach_time.format("%H:%M:%S")),
                            None,
                            [255, 200, 200, 255],
                        ),
                    }));

                    // Polyline link between primary and secondary at TCA
                    doc.push(json!({
                        "id": format!("{primary_id}-{secondary_id}-layer-{layer_idx}-link-{idx}"),
                        "name": format!("{base_label} - Miss Distance Vector ({:.2} km)", m.min_distance_km),
                        "availability": packet::availability(start, end),
                        "polyline": packet::polyline(&[p_p.position_ecf_km, p_s.position_ecf_km], [255, 255, 0, 255], 2.0),
                    }));

                    // Sphere through the secondary at TCA: a scale reference, not a keep-out zone.
                    // The floor only keeps the drawn radius above zero for docked objects.
                    let radius_km = m.min_distance_km.max(0.001);
                    doc.push(json!({
                        "id": format!("{primary_id}-{secondary_id}-layer-{layer_idx}-volume-{idx}"),
                        "name": format!("{base_label} - Miss Distance Sphere ({:.2} km)", m.min_distance_km),
                        "availability": packet::availability(start, end),
                        "position": packet::fixed_position(p_p.position_ecf_km),
                        "ellipsoid": packet::ellipsoid([radius_km, radius_km, radius_km], [255, 0, 0, 80], true, true),
                    }));
                }

                if !c_res.is_complete {
                    doc.push(status(format!(
                        "Incomplete screening ({} samples failed). This is a screening result from public elements, not a clearance.",
                        c_res.dropped_samples
                    )));
                } else if after_end && c_res.results.is_empty() {
                    doc.push(status(
                        "Closest approach is after the end of the scene. This is a screening result from public elements, not a clearance.".to_string(),
                    ));
                } else if c_res.is_truncated {
                    doc.push(status(format!(
                        "Showing {} of {} approaches. This is a screening result from public elements, not a clearance.",
                        c_res.results.len(),
                        c_res.conjunctions_found
                    )));
                } else if c_res.results.is_empty() {
                    doc.push(status(format!(
                        "No conjunction within {max_dist:.1} km predicted from TLEs. This is a screening result from public elements, not a clearance."
                    )));
                } else {
                    doc.push(status(
                        "This is a screening result from public elements, not a clearance."
                            .to_string(),
                    ));
                }
            }
            SceneLayer::Illumination {
                satellite_id,
                label,
            } => {
                let satellite = satellites.get(satellite_id).ok_or(AppError::NotFound)?;
                let eph = Ephemeris::from_satellite(satellite)?;
                let Samples { points, dropped } =
                    sample_through(&eph, start, end, step_seconds, cancel)?;
                dropped_total += dropped;

                if !points.is_empty() {
                    // Group continuous points by lighting state. A change between samples is
                    // bisected to about a second so the colour does not wait for the next sample.
                    let mut segments: Vec<(LightingState, Vec<GroundTrackPoint>)> = Vec::new();
                    for pt in points {
                        let state = lighting_at(&eph, pt.timestamp)?;
                        if let Some(last_seg) = segments.last_mut() {
                            if last_seg.0 == state {
                                last_seg.1.push(pt);
                                continue;
                            }
                            let Some(prev) = last_seg.1.last().cloned() else {
                                continue;
                            };
                            let boundary =
                                bisect_lighting(&eph, prev.timestamp, pt.timestamp, last_seg.0)?;
                            let boundary_pt = eph.at(boundary)?;
                            last_seg.1.push(boundary_pt.clone());
                            segments.push((state, vec![boundary_pt, pt]));
                            continue;
                        }
                        segments.push((state, vec![pt]));
                    }

                    for (seg_idx, (state, seg_pts)) in segments.into_iter().enumerate() {
                        if seg_pts.is_empty() {
                            continue;
                        }
                        let first = seg_pts[0].timestamp;
                        let last = seg_pts[seg_pts.len() - 1].timestamp;
                        let (state_name, color) = match state {
                            LightingState::FullSunlight => ("Full Sunlight", [255, 230, 0, 255]),
                            LightingState::Penumbra => ("Penumbra", [255, 140, 0, 255]),
                            LightingState::Umbra => ("Umbra (Shadow)", [70, 70, 180, 255]),
                        };
                        let display_name = format!(
                            "{} - {}",
                            label.as_deref().unwrap_or(&satellite.name),
                            state_name
                        );
                        doc.push(json!({
                            "id": format!("{satellite_id}-layer-{layer_idx}-illum-{seg_idx}"),
                            "name": display_name,
                            "availability": packet::availability(first, last),
                            "position": packet::sampled_position(
                                first,
                                seg_pts.iter().map(|p| (p.timestamp, p.position_ecf_km)),
                            ),
                            "path": packet::path(color),
                        }));
                    }
                }
            }
            SceneLayer::RelativeMotion {
                primary_id,
                target_id,
                label,
            } => {
                let primary = satellites.get(primary_id).ok_or(AppError::NotFound)?;
                let target = satellites.get(target_id).ok_or(AppError::NotFound)?;
                let duration_mins =
                    ((end - start).num_seconds() as f64 / 60.0).ceil().max(1.0) as usize;
                let rel_res = crate::services::astrodynamics::calculate_relative_motion(
                    primary,
                    target,
                    start,
                    duration_mins,
                    step_seconds,
                    cancel,
                )?;

                let eph_p = Ephemeris::from_satellite(primary)?;
                let eph_t = Ephemeris::from_satellite(target)?;
                let Samples {
                    points: primary_points,
                    dropped: dropped_primary,
                } = sample_through(&eph_p, start, end, step_seconds, cancel)?;
                let Samples {
                    points: target_points,
                    dropped: dropped_target,
                } = sample_through(&eph_t, start, end, step_seconds, cancel)?;
                // The relative-motion series uses the same propagator, so its drops are not added.
                dropped_total += dropped_primary + dropped_target;

                let display_name = label.as_deref().unwrap_or(&target.name);
                let primary_entity =
                    format!("{primary_id}-{target_id}-layer-{layer_idx}-rel-primary");
                let target_entity = format!("{primary_id}-{target_id}-layer-{layer_idx}-rel-track");
                if !primary_points.is_empty() {
                    let (first, last) = (
                        primary_points[0].timestamp,
                        primary_points[primary_points.len() - 1].timestamp,
                    );
                    doc.push(json!({
                        "id": primary_entity,
                        "name": format!("{} (Primary)", primary.name),
                        "availability": packet::availability(first, last),
                        "position": packet::sampled_position(
                            first,
                            primary_points.iter().map(|p| (p.timestamp, p.position_ecf_km)),
                        ),
                    }));
                }
                if !target_points.is_empty() {
                    let (first, last) = (
                        target_points[0].timestamp,
                        target_points[target_points.len() - 1].timestamp,
                    );
                    doc.push(json!({
                        "id": target_entity,
                        "name": format!("{} (Target Orbit)", display_name),
                        "availability": packet::availability(first, last),
                        "position": packet::sampled_position(
                            first,
                            target_points.iter().map(|p| (p.timestamp, p.position_ecf_km)),
                        ),
                        "path": packet::path([220, 50, 220, 255]),
                    }));
                }

                if !primary_points.is_empty() && !target_points.is_empty() {
                    doc.push(json!({
                        "id": format!("{primary_id}-{target_id}-layer-{layer_idx}-rel-link"),
                        "name": "Relative range",
                        "availability": packet::availability(start, end),
                        "polyline": packet::referenced_polyline(
                            &primary_entity,
                            &target_entity,
                            [255, 105, 180, 255],
                            2.0,
                        ),
                    }));

                    let samples = rel_res.trajectory.as_deref().unwrap_or(&[]);
                    let mut spans = Vec::new();
                    for pair in samples.windows(2) {
                        let (a, b) = (&pair[0], &pair[1]);
                        if b.timestamp <= a.timestamp {
                            continue;
                        }
                        spans.push((
                            a.timestamp,
                            b.timestamp,
                            format!(
                                "Range: {:.2} km | R: {:.2} km, T: {:.2} km, N: {:.2} km",
                                a.range_km, a.radial_km, a.in_track_km, a.cross_track_km
                            ),
                        ));
                    }
                    if let Some(last) = samples.last() {
                        if end > last.timestamp {
                            spans.push((
                                last.timestamp,
                                end,
                                format!(
                                    "Range: {:.2} km | R: {:.2} km, T: {:.2} km, N: {:.2} km",
                                    last.range_km,
                                    last.radial_km,
                                    last.in_track_km,
                                    last.cross_track_km
                                ),
                            ));
                        }
                    }
                    if spans.is_empty() {
                        spans.push((
                            start,
                            end,
                            format!(
                                "Range: {:.2} km | R: {:.2} km, T: {:.2} km, N: {:.2} km",
                                rel_res.relative_distance_km,
                                rel_res.radial_distance_km,
                                rel_res.in_track_distance_km,
                                rel_res.cross_track_distance_km
                            ),
                        ));
                    }
                    doc.push(json!({
                        "id": format!("{primary_id}-{target_id}-layer-{layer_idx}-rel-marker"),
                        "name": format!("{} - RTN State", display_name),
                        "availability": packet::availability(start, end),
                        "position": packet::referenced_position(&target_entity),
                        "point": packet::point(8.0, [255, 105, 180, 255]),
                        "label": packet::interval_label(&spans, None, [255, 192, 203, 255]),
                    }));
                }
            }
        }
    }

    Ok((doc, dropped_total))
}

fn lighting_at(eph: &Ephemeris, t: DateTime<Utc>) -> Result<LightingState, AppError> {
    let pt = eph.at(t)?;
    let lst = calculate_local_sidereal_time(t, 0.0);
    get_satellite_lighting_state(ecf_to_eci(pt.position_ecf_km, lst), t)
}

/// First instant of a new lighting state, to about one second.
fn bisect_lighting(
    eph: &Ephemeris,
    mut lo: DateTime<Utc>,
    mut hi: DateTime<Utc>,
    old: LightingState,
) -> Result<DateTime<Utc>, AppError> {
    while (hi - lo).num_milliseconds() > 1000 {
        let mid = lo + (hi - lo) / 2;
        if lighting_at(eph, mid)? == old {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn position_states_frame_and_interpolation_explicitly() {
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let samples = (0..9).map(|i| (t + chrono::Duration::seconds(30 * i), [7000.0, 0.0, 0.0]));
        let pos = packet::sampled_position(t, samples);
        assert_eq!(pos["referenceFrame"], "FIXED");
        assert_eq!(pos["interpolationAlgorithm"], "LAGRANGE");
        assert_eq!(pos["interpolationDegree"], 5);
        assert_eq!(pos["cartesian"][1], 7_000_000.0);
        assert_eq!(pos["cartesian"].as_array().unwrap().len(), 36);
    }

    #[test]
    fn degree_never_exceeds_sample_count() {
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let at = |n: i64| {
            let s = (0..n).map(|i| (t + chrono::Duration::seconds(30 * i), [7000.0, 0.0, 0.0]));
            packet::sampled_position(t, s)
        };
        assert_eq!(at(9)["interpolationDegree"], 5);
        assert_eq!(at(6)["interpolationDegree"], 5);
        assert_eq!(at(4)["interpolationDegree"], 3);
        assert_eq!(at(2)["interpolationDegree"], 1);
        // A single sample is a constant: no interpolation properties at all.
        assert!(at(1).get("interpolationAlgorithm").is_none());
        assert!(at(1).get("interpolationDegree").is_none());
    }

    #[test]
    fn empty_input_is_empty_document() {
        assert_eq!(trajectory_document(Uuid::nil(), "x", &[]), json!([]));
    }

    #[test]
    fn each_pass_is_an_entity_ending_at_los() {
        use crate::services::astrodynamics::find_pass_schedule;
        let sat = Satellite {
            id: Uuid::nil(),
            name: "ISS".into(),
            tle: crate::models::Tle {
                line_one: "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996"
                    .into(),
                line_two: "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012"
                    .into(),
            },
            created_date: Utc::now(),
            last_modified_date: Utc::now(),
            ..Default::default()
        };
        let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();
        let live = CancellationToken::new();
        let sched = find_pass_schedule(&sat, 40.0, -75.0, 0.0, t0, 5.0, 1, false, &live).unwrap();
        assert!(!sched.passes.is_empty());
        let (doc, dropped) = passes_document(&sat, &sched.passes, &live).unwrap();
        assert_eq!(dropped, 0);
        let doc = doc.as_array().unwrap();
        assert_eq!(doc.len(), sched.passes.len() + 1);
        let pass = &sched.passes[0];
        let cart = doc[1]["position"]["cartesian"].as_array().unwrap();
        let last_dt = cart[cart.len() - 4].as_f64().unwrap();
        let span = (pass.los_time - pass.aos_time).num_milliseconds() as f64 / 1000.0;
        assert!((last_dt - span).abs() < 1e-6);
    }
}
