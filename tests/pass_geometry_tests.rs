//! Pass, sensor, transit and lighting results checked against closed-form geometry, or against
//! brute-force scans of independently tested look angles.
mod synthetic;

use astrea_sda_api::{
    error::AppError,
    models::{
        HorizonMaskPoint, LightingState, Satellite, ScheduledSensorPass, SensorDefinition,
        TransitTarget,
    },
    services::{astrodynamics::*, czml::passes_document, ephemeris::Ephemeris, sensor::*},
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use synthetic::synthetic_sat;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn epoch() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2021, 8, 27, 12, 0, 0).unwrap()
}

fn live() -> CancellationToken {
    CancellationToken::new()
}

fn leo() -> Satellite {
    synthetic_sat(1, [51.6, 40.0, 0.0005, 90.0, 10.0, 15.5])
}

fn unparseable() -> Satellite {
    let mut s = synthetic_sat(2, [51.6, 40.0, 0.0005, 90.0, 10.0, 15.5]);
    s.tle.line_two = "garbage".into();
    s
}

fn sensor(lat: f64, lon: f64) -> SensorDefinition {
    SensorDefinition {
        id: Some(Uuid::from_u128(7)),
        name: "S".into(),
        lat,
        lon,
        alt_m: 0.0,
        min_elevation_deg: Some(10.0),
        max_elevation_deg: None,
        max_azimuth_rate_deg_s: None,
        max_elevation_rate_deg_s: None,
        horizon_mask: None,
        optical_only: None,
    }
}

fn close(a: DateTime<Utc>, b: DateTime<Utc>, tol_ms: i64) -> bool {
    (a - b).num_milliseconds().abs() <= tol_ms
}

// Thresholds just under each pass peak leave windows of a few seconds that fall between the
// one-minute samples; a one-second scan is the reference.
#[test]
fn passes_shorter_than_the_grid_are_found() {
    let (sat, eph) = (leo(), Ephemeris::from_satellite(&leo()).unwrap());
    let (lat, lon) = (40.0, -75.0);
    let elevations: Vec<f64> = (0..=86_400)
        .map(|s| {
            let t = epoch() + Duration::seconds(s);
            calculate_look_angles_from_ephemeris(&eph, lat, lon, 0.0, t)
                .unwrap()
                .elevation
        })
        .collect();
    let peaks: Vec<f64> = elevations
        .windows(3)
        .filter(|w| w[1] > 0.0 && w[1] >= w[0] && w[1] > w[2])
        .map(|w| w[1])
        .collect();
    assert!(peaks.len() >= 4, "{peaks:?}");

    let mut short = 0;
    for peak in peaks {
        let threshold = peak * 0.999;
        let expected = elevations
            .windows(2)
            .filter(|w| w[0] < threshold && w[1] >= threshold)
            .count();
        let got = find_pass_schedule(&sat, lat, lon, 0.0, epoch(), threshold, 1, false, &live());
        let got = got.unwrap().passes;
        assert_eq!(got.len(), expected, "threshold {threshold}");
        short += got.iter().filter(|p| p.duration_seconds < 60.0).count();

        let mut s = sensor(lat, lon);
        s.min_elevation_deg = Some(threshold);
        let got = find_sensor_passes(&sat, &s, epoch(), 1.0, &live())
            .unwrap()
            .passes;
        assert_eq!(got.len(), expected, "sensor, threshold {threshold}");
    }
    assert!(short > 0);
}

#[test]
fn visibility_covers_the_whole_pass_not_only_its_peak() {
    let sat = leo();
    let (lat, lon) = (40.0, -75.0);
    let observable = |t| {
        calculate_illumination(&sat, lat, lon, 0.0, t)
            .unwrap()
            .is_visibly_observable
    };
    let all = find_pass_schedule(&sat, lat, lon, 0.0, epoch(), 5.0, 14, false, &live()).unwrap();
    let mut missed_by_peak_check = 0;
    for p in &all.passes {
        let secs = (p.los_time - p.aos_time).num_seconds();
        let scan = (0..=secs)
            .filter(|s| observable(p.aos_time + Duration::seconds(*s)))
            .count();
        if scan == 0 {
            assert!(!p.is_visible, "{p:?}");
        } else if scan > 10 {
            assert!(p.is_visible, "{p:?}");
        }
        if let Some(t) = p.best_visible_time {
            assert!(observable(t) && t >= p.aos_time && t <= p.los_time);
        }
        missed_by_peak_check += usize::from(p.is_visible && !observable(p.tca_time));
    }
    assert!(missed_by_peak_check > 0);
}

// Directly overhead at height h with horizontal speed v, azimuth jumps (unbounded rate) and
// elevation falls at v / h. At horizontal offset d abeam, the azimuth rate is v / d.
#[test]
fn tracking_rates_at_and_near_the_zenith() {
    let zenith = calculate_tracking_rates([0.0, 0.0, 600.0], [7.5, 0.0, 0.0]).unwrap();
    assert!(zenith.azimuth_rate_deg_s.is_infinite());
    assert!((zenith.elevation_rate_deg_s + (7.5_f64 / 600.0).to_degrees()).abs() < 1e-12);

    let abeam = calculate_tracking_rates([0.0, 0.5, 600.0], [7.5, 0.0, 0.0]).unwrap();
    assert!((abeam.azimuth_rate_deg_s.abs() - 15.0_f64.to_degrees()).abs() < 1e-9);

    assert!(calculate_tracking_rates([0.0; 3], [7.5, 0.0, 0.0]).is_err());
}

// A sensor on the ground track: the azimuth peak lasts well under the 5 s sampling step. The
// reference differentiates the azimuth numerically on a 2 ms grid around the peak.
#[test]
fn near_zenith_azimuth_rate_peak_is_resolved_and_infeasible() {
    let sat = leo();
    let eph = Ephemeris::from_satellite(&sat).unwrap();
    let t0 = epoch() + Duration::milliseconds(1_233_300);
    let below = eph.at(t0).unwrap();
    let mut s = sensor(below.lat + 0.02, below.lon);
    s.max_azimuth_rate_deg_s = Some(20.0);

    let passes = find_sensor_passes(&sat, &s, epoch(), 0.1, &live())
        .unwrap()
        .passes;
    let p = passes
        .iter()
        .find(|p| p.aos_time < t0 && p.los_time > t0)
        .unwrap();
    let az = |ms: i64| {
        let t = p.tca_time + Duration::milliseconds(ms);
        calculate_look_angles_from_ephemeris(&eph, s.lat, s.lon, 0.0, t)
            .unwrap()
            .azimuth
    };
    let reference = (-1500..1500)
        .map(|k| {
            let d = (az(2 * k + 2) - az(2 * k)).rem_euclid(360.0);
            d.min(360.0 - d) / 0.002
        })
        .fold(0.0, f64::max);
    assert!(reference > 50.0, "{reference}");
    let err = (p.peak_azimuth_rate_deg_s / reference - 1.0).abs();
    assert!(err < 1e-3, "{} vs {reference}", p.peak_azimuth_rate_deg_s);
    assert!(!p.is_mount_feasible);
}

fn pass(sensor: u128, aos_s: i64, los_s: i64) -> ScheduledSensorPass {
    let t = |s| epoch() + Duration::seconds(s);
    ScheduledSensorPass {
        pass_id: 0,
        sensor_id: Uuid::from_u128(sensor),
        sensor_name: format!("S{sensor}"),
        satellite_id: Uuid::nil(),
        satellite_name: "SAT".into(),
        aos_time: t(aos_s),
        aos_azimuth_deg: 0.0,
        aos_elevation_deg: 0.0,
        tca_time: t((aos_s + los_s) / 2),
        tca_azimuth_deg: 0.0,
        max_elevation_deg: 0.0,
        tca_range_km: 0.0,
        tca_range_rate_kms: 0.0,
        tca_azimuth_rate_deg_s: 0.0,
        tca_elevation_rate_deg_s: 0.0,
        peak_azimuth_rate_deg_s: 0.0,
        peak_elevation_rate_deg_s: 0.0,
        is_mount_feasible: true,
        is_optical_visible: false,
        best_visible_time: None,
        los_time: t(los_s),
        los_azimuth_deg: 0.0,
        los_elevation_deg: 0.0,
        duration_seconds: (los_s - aos_s) as f64,
    }
}

#[test]
fn handover_overlap_is_the_intersection_of_the_passes() {
    // B is nested in A; C starts inside A after B has ended; D follows C after 100 s;
    // E comes more than an hour later.
    let passes = [
        pass(1, 0, 600),
        pass(2, 120, 300),
        pass(3, 500, 900),
        pass(1, 1000, 1100),
        pass(2, 5000, 5100),
    ];
    let got: Vec<_> = find_handovers(&passes)
        .iter()
        .map(|h| {
            let ids = (h.from_sensor_id.as_u128(), h.to_sensor_id.as_u128());
            (ids, h.overlap_seconds)
        })
        .collect();
    assert_eq!(got, [((1, 2), 180.0), ((1, 3), 100.0), ((3, 1), -100.0)]);
}

#[test]
fn one_bad_satellite_does_not_fail_the_schedule() {
    let sensors = [sensor(40.0, -75.0)];
    let mixed = schedule_sensor_network(&[unparseable(), leo()], &sensors, epoch(), 1.0, &live());
    let mixed = mixed.unwrap();
    assert!(mixed.total_passes > 0);
    assert_eq!(mixed.skipped.len(), 1);
    assert_eq!(mixed.skipped[0].satellite_id, unparseable().id);
    assert!(mixed.passes.iter().all(|p| p.satellite_id == leo().id));

    let none = schedule_sensor_network(&[unparseable()], &sensors, epoch(), 1.0, &live());
    assert!(matches!(none, Err(AppError::Sgp4Error(_))));
}

#[test]
fn non_finite_inputs_and_unrepresentable_times_are_errors() {
    let point = HorizonMaskPoint {
        azimuth_deg: f64::NAN,
        elevation_deg: 5.0,
    };
    assert!(HorizonMask::new(&[point]).is_err());
    assert!(find_sensor_passes(&leo(), &sensor(f64::NAN, 0.0), epoch(), 1.0, &live()).is_err());
    assert!(find_sensor_passes(&leo(), &sensor(0.0, 0.0), epoch(), f64::NAN, &live()).is_err());

    let end = DateTime::<Utc>::MAX_UTC;
    assert!(find_sensor_passes(&leo(), &sensor(0.0, 0.0), end, 1.0, &live()).is_err());
    assert!(find_next_visible_pass(
        &leo(),
        (0.0, 0.0, 0.0),
        end,
        5.0,
        60,
        &CancellationToken::new()
    )
    .is_err());
    assert!(find_next_visible_pass(
        &leo(),
        (0.0, 0.0, 0.0),
        epoch(),
        5.0,
        i64::MAX,
        &CancellationToken::new()
    )
    .is_err());
    let sun = TransitTarget::Sun;
    assert!(find_transits(
        sun,
        &[leo()],
        0.0,
        0.0,
        0.0,
        end,
        1,
        0.5,
        &CancellationToken::new()
    )
    .is_err());
    assert!(find_transits(
        sun,
        &[leo()],
        f64::NAN,
        0.0,
        0.0,
        epoch(),
        1,
        0.5,
        &CancellationToken::new()
    )
    .is_err());
    assert!(find_transits(
        sun,
        &[leo()],
        0.0,
        0.0,
        0.0,
        epoch(),
        1,
        f64::NAN,
        &CancellationToken::new()
    )
    .is_err());
}

#[test]
fn look_angles_at_zero_range_and_straight_up() {
    let site = observer_geodetic_to_ecf(35.0, 20.0, 0.0);
    assert!(ecf_to_look_angles(35.0, 20.0, 0.0, site).is_err());
    // Rounding can push the sine above 1 for a target at the zenith
    for i in 0..2000 {
        let (lat, lon) = (-90.0 + 0.09 * i as f64, -180.0 + 0.18 * i as f64);
        let up = observer_geodetic_to_ecf(lat, lon, 500.0);
        let look = ecf_to_look_angles(lat, lon, 0.0, up).unwrap();
        assert!((look.elevation - 90.0).abs() < 1e-3, "{}", look.elevation);
    }
}

#[test]
fn lighting_follows_shadow_geometry_and_rejects_impossible_positions() {
    let sun = calculate_sun_position_eci(epoch());
    let d = sun.iter().map(|c| c * c).sum::<f64>().sqrt();
    let along = |r: f64| [sun[0] / d * r, sun[1] / d * r, sun[2] / d * r];
    let state = |p| get_satellite_lighting_state(p, epoch());
    assert_eq!(state(along(7000.0)).unwrap(), LightingState::FullSunlight);
    assert_eq!(state(along(-7000.0)).unwrap(), LightingState::Umbra);
    // The umbra cone ends about R_E d / (R_sun - R_E) = 1.38 million km behind the Earth. Beyond
    // it, on the axis, the Earth covers only part of the Sun.
    assert_eq!(state(along(-1.6e6)).unwrap(), LightingState::Penumbra);

    assert!(state([0.0; 3]).is_err());
    assert!(state(along(6000.0)).is_err());
    assert!(state([f64::NAN, 0.0, 7000.0]).is_err());
}

#[test]
fn footprint_has_no_default_and_geojson_follows_rfc_7946() {
    assert!(calculate_footprint_radius(-1.0, 0.0).is_err());
    assert!(calculate_footprint_radius(f64::NAN, 0.0).is_err());
    assert!(calculate_footprint_radius(f64::INFINITY, 0.0).is_err());

    let start = epoch() + Duration::minutes(3);
    let gt = generate_ground_track(&leo(), start, 10, 60, true, false, &live()).unwrap();
    let line = gt.geojson.unwrap().geometry.coordinates;
    let alt_m = line[0][2].as_f64().unwrap();
    assert!((alt_m - gt.trajectory[0].alt_km * 1000.0).abs() < 1e-6);

    let ring = gt.footprint_polygon.unwrap().geometry.coordinates;
    let xy: Vec<(f64, f64)> = ring[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p[0].as_f64().unwrap(), p[1].as_f64().unwrap()))
        .collect();
    assert_eq!(xy.len(), 37);
    let doubled_area: f64 = xy
        .windows(2)
        .map(|w| w[0].0 * w[1].1 - w[1].0 * w[0].1)
        .sum();
    assert!(
        doubled_area > 0.0,
        "exterior ring must be counter-clockwise"
    );
}

/// Point where the line from the Sun through the satellite reaches the ellipsoid, when it does.
fn shadow_point(sat: [f64; 3], sun: [f64; 3]) -> Option<(f64, f64)> {
    let (a, b) = (6378.137_f64, 6_356.752_314_245_f64);
    let scale = [1.0 / a, 1.0 / a, 1.0 / b];
    let d: Vec<f64> = (0..3).map(|i| sat[i] - sun[i]).collect();
    let norm = d.iter().map(|x| x * x).sum::<f64>().sqrt();
    let d: Vec<f64> = d.iter().map(|x| x / norm).collect();
    let (mut qa, mut qb, mut qc) = (0.0, 0.0, -1.0);
    for i in 0..3 {
        let (p, v) = (sat[i] * scale[i], d[i] * scale[i]);
        qa += v * v;
        qb += p * v;
        qc += p * p;
    }
    let disc = qb * qb - qa * qc;
    let s = (-qb - disc.max(0.0).sqrt()) / qa;
    (disc > 0.0 && s > 0.0).then(|| {
        let (lat, lon, _) =
            ecf_to_geodetic([sat[0] + s * d[0], sat[1] + s * d[1], sat[2] + s * d[2]]);
        (lat, lon)
    })
}

// The observer stands where the satellite's shadow falls at an instant halfway between two
// samples, so the satellite crosses the centre of the Sun's disc then, for about a second.
#[test]
fn solar_transit_between_samples_is_found() {
    let sat = leo();
    let eph = Ephemeris::from_satellite(&sat).unwrap();
    let mut checked = 0;
    for m in 0..90 {
        let t = epoch() + Duration::minutes(m) + Duration::seconds(30);
        let lst = calculate_local_sidereal_time(t, 0.0);
        let sun = eci_to_ecf(calculate_sun_position_eci(t), lst);
        let Some((lat, lon)) = shadow_point(eph.at(t).unwrap().position_ecf_km, sun) else {
            continue;
        };
        if ecf_to_look_angles(lat, lon, 0.0, sun).unwrap().elevation < 20.0 {
            continue;
        }
        let sun_target = TransitTarget::Sun;
        let res = find_transits(
            sun_target,
            &[leo()],
            lat,
            lon,
            0.0,
            epoch(),
            1,
            0.5,
            &CancellationToken::new(),
        )
        .unwrap();
        let hit = res
            .results
            .iter()
            .find(|r| close(r.transit_center_utc, t, 50))
            .unwrap_or_else(|| panic!("no transit at {t}: {:?}", res.results));
        assert!(hit.min_angular_separation_deg <= 0.005, "{hit:?}");
        assert!(hit.transit_duration_seconds < 10.0);
        // Apparent solar radius is 0.262 (aphelion) to 0.271 (perihelion) degrees
        assert!((0.262..0.272).contains(&hit.target_angular_radius_deg));
        assert_eq!(hit.crosses_disc, Some(true));
        checked += 1;
    }
    assert!(checked >= 5, "{checked}");
}

#[test]
fn transits_report_what_was_not_screened_and_the_lunar_limitation() {
    let sats = [leo(), unparseable()];
    let run = |target, start| {
        find_transits(
            target,
            &sats,
            40.0,
            -75.0,
            0.0,
            start,
            1,
            0.5,
            &CancellationToken::new(),
        )
    };
    let sun = run(TransitTarget::Sun, epoch()).unwrap();
    assert_eq!(sun.skipped.len(), 1);
    assert_eq!(sun.skipped[0].satellite_id, unparseable().id);
    assert_eq!(sun.dropped_samples, 0);
    assert!(sun.accuracy_limitation.is_none());

    // The propagation limit falls inside this window, so only the later samples are lost
    let near_limit = epoch() + Duration::days(364) + Duration::hours(12);
    let partial = run(TransitTarget::Sun, near_limit).unwrap();
    assert!(partial.dropped_samples > 0);

    let moon = run(TransitTarget::Moon, epoch()).unwrap();
    assert!(moon.accuracy_limitation.is_some());
    assert!(moon.results.iter().all(|r| r.crosses_disc.is_some()));
}

#[test]
fn multi_day_pass_fits_the_czml_sample_cap() {
    let geo = synthetic_sat(3, [0.05, 0.0, 0.0002, 0.0, 0.0, 1.002_737_91]);
    let below = Ephemeris::from_satellite(&geo)
        .unwrap()
        .at(epoch())
        .unwrap();
    let (lat, lon) = (0.0, below.lon);
    let sched = find_pass_schedule(&geo, lat, lon, 0.0, epoch(), 10.0, 3, false, &live()).unwrap();
    assert_eq!(sched.passes.len(), 1);
    assert_eq!(sched.passes[0].duration_seconds, 3.0 * 86_400.0);
    let (doc, dropped) = passes_document(&geo, &sched.passes, &live()).unwrap();
    assert_eq!(dropped, 0);
    let samples = doc[1]["position"]["cartesian"].as_array().unwrap();
    assert!(samples.len() / 4 <= 2000);
    let last = samples[samples.len() - 4].as_f64().unwrap();
    assert!((last - 3.0 * 86_400.0).abs() < 1e-6);
}
