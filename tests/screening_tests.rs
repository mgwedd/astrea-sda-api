//! Conjunction geometry and completeness of catalogue scans. The oracle for miss distances is a
//! brute-force scan of the separation, independent of the screening grid, brackets and prefilter.
mod synthetic;

use astrea_sda_api::{
    error::AppError,
    models::{Satellite, SceneLayer, SceneObserverLocation},
    repository::{new_satellite, ElementSet, Provenance},
    services::{
        astrodynamics::{
            calculate_relative_motion, find_conjunctions, find_overhead_satellite, scan_decay_watch,
        },
        czml,
        ephemeris::Ephemeris,
    },
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use std::collections::HashMap;
use synthetic::synthetic_sat;
use tokio_util::sync::CancellationToken;

fn epoch() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2021, 8, 27, 12, 0, 0).unwrap()
}

fn separation(a: &Ephemeris, b: &Ephemeris, t: DateTime<Utc>) -> f64 {
    let (p, q) = (a.propagate(t).unwrap(), b.propagate(t).unwrap());
    (0..3)
        .map(|k| (p.position[k] - q.position[k]).powi(2))
        .sum::<f64>()
        .sqrt()
}

/// Interior local minima below `max_km`: a 1 s scan, then 1 ms around each. At 15 km/s the 1 ms
/// grid is at most 7.5 m off along track, i.e. below 0.3 m in a 0.1 km miss.
fn brute_force(
    a: &Satellite,
    b: &Satellite,
    start: DateTime<Utc>,
    hours: i64,
    max_km: f64,
) -> Vec<(DateTime<Utc>, f64)> {
    let (a, b) = (
        Ephemeris::from_satellite(a).unwrap(),
        Ephemeris::from_satellite(b).unwrap(),
    );
    let d: Vec<f64> = (0..=hours * 3600)
        .map(|s| separation(&a, &b, start + Duration::seconds(s)))
        .collect();
    (1..d.len() - 1)
        .filter(|&i| d[i] < d[i - 1] && d[i] <= d[i + 1])
        .map(|i| {
            (-1000..=1000)
                .map(|ms| {
                    let t = start + Duration::milliseconds(i as i64 * 1000 + ms);
                    (t, separation(&a, &b, t))
                })
                .min_by(|x, y| x.1.total_cmp(&y.1))
                .unwrap()
        })
        .filter(|(_, d)| *d <= max_km)
        .collect()
}

fn assert_matches_brute_force(
    a: Satellite,
    b: Satellite,
    start: DateTime<Utc>,
    hours: i64,
    max_km: f64,
) -> usize {
    let want = brute_force(&a, &b, start, hours, max_km);
    let res = find_conjunctions(
        &[a, b],
        start,
        max_km,
        hours,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(res.is_complete);
    let mut got: Vec<_> = res
        .results
        .iter()
        .map(|m| (m.closest_approach_time, m.min_distance_km))
        .collect();
    got.sort();
    assert_eq!(got.len(), want.len(), "{got:?}\n{want:?}");
    for (g, w) in got.iter().zip(&want) {
        assert!((g.1 - w.1).abs() < 1e-3, "miss {} vs {}", g.1, w.1);
        assert!((g.0 - w.0).num_milliseconds().abs() <= 2, "{} {}", g.0, w.0);
    }
    want.len()
}

trait SortByTime {
    fn sort(&mut self);
}
impl SortByTime for Vec<(DateTime<Utc>, f64)> {
    fn sort(&mut self) {
        self.sort_by_key(|x| x.0);
    }
}

#[test]
fn head_on_passes_are_all_found_with_metre_accuracy() {
    // One orbital plane flown in opposite directions: two meetings per orbit at ~15 km/s.
    let a = synthetic_sat(90001, [60.0, 100.0, 0.0001, 0.0, 0.0, 15.5]);
    let b = synthetic_sat(90002, [120.0, 280.0, 0.0001, 0.0, 90.0, 15.5]);
    let start = epoch() + Duration::seconds(17);
    let res = find_conjunctions(
        &[a.clone(), b.clone()],
        start,
        50.0,
        3,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(res.results[0].relative_velocity_kms > 15.0);
    assert!(assert_matches_brute_force(a, b, start, 3, 50.0) >= 3);
}

#[test]
fn eccentric_and_circular_orbits_match_brute_force() {
    // The radial shells overlap only near the eccentric orbit's perigee.
    let a = synthetic_sat(90001, [51.6, 100.0, 0.2, 30.0, 0.0, 11.0]);
    let b = synthetic_sat(90002, [97.0, 20.0, 0.001, 0.0, 0.0, 15.0]);
    assert!(assert_matches_brute_force(a, b, epoch(), 48, 2000.0) > 0);
}

#[test]
fn iss_and_tiangong_match_brute_force() {
    let sat = |l1: &str, l2: &str| {
        let elements = ElementSet::parse(l1, l2).expect("a published element set");
        new_satellite("published".into(), elements, &Provenance::now("test"))
    };
    let iss = sat(
        "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996",
        "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012",
    );
    let tiangong = sat(
        "1 48274U 21035A   24083.91428787  .00021345  00000+0  22143-3 0  9998",
        "2 48274  41.4728 112.5843 0004928  64.2185 295.9537 15.60271542164426",
    );
    let t = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();
    assert_eq!(
        assert_matches_brute_force(iss.clone(), tiangong.clone(), t, 6, 5000.0),
        0
    );
    assert!(assert_matches_brute_force(iss, tiangong, t, 6, 14_000.0) > 0);
}

#[test]
fn separated_shells_are_complete_and_empty() {
    let leo = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let geo = synthetic_sat(90002, [0.1, 0.0, 0.0001, 0.0, 0.0, 1.0027]);
    let res = find_conjunctions(
        &[leo, geo],
        epoch(),
        100.0,
        72,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(res.is_complete && res.results.is_empty());
}

#[test]
fn non_finite_threshold_is_an_error() {
    for bad in [f64::NAN, f64::INFINITY, -1.0] {
        assert!(
            find_conjunctions(&[], epoch(), bad, 1, usize::MAX, &CancellationToken::new()).is_err()
        );
    }
}

fn unparseable() -> Satellite {
    let mut s = synthetic_sat(90007, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    s.tle.line_two = "2 garbage".into();
    s
}

/// Parses, but its perigee radius is a tenth of its semi-major axis: inside the Earth.
fn sub_surface() -> Satellite {
    synthetic_sat(90008, [51.6, 0.0, 0.9, 0.0, 0.0, 15.5])
}

#[test]
fn conjunction_search_lists_objects_it_could_not_screen() {
    let good = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let bad = unparseable();
    let res = find_conjunctions(
        &[good.clone(), bad.clone()],
        epoch(),
        10.0,
        1,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(!res.is_complete);
    assert_eq!(res.skipped.len(), 1);
    assert_eq!(res.skipped[0].satellite_id, bad.id);
    assert!(!res.skipped[0].reason.is_empty());

    // Beyond the TLE age limit nothing can be propagated.
    let late = epoch() + Duration::days(400);
    let res = find_conjunctions(
        &[good],
        late,
        10.0,
        1,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!((res.is_complete, res.skipped.len()), (false, 1));
}

#[test]
fn conjunction_search_counts_dropped_samples() {
    // The age limit falls 30 min into the hour: 60 s samples 31..=60 fail for both objects.
    let a = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let b = synthetic_sat(90002, [51.6, 0.0, 0.001, 0.0, 180.0, 15.5]);
    let start = epoch() + Duration::days(365) - Duration::minutes(30);
    let res = find_conjunctions(
        &[a, b],
        start,
        10.0,
        1,
        usize::MAX,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(!res.is_complete && res.skipped.is_empty());
    assert_eq!(res.dropped_samples, 60);
}

#[test]
fn overhead_reports_skipped_objects_and_fails_when_none_was_evaluated() {
    let good = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let p = Ephemeris::from_satellite(&good)
        .unwrap()
        .at(epoch())
        .unwrap();
    let cat = [good.clone(), unparseable(), sub_surface()];
    let r = find_overhead_satellite(&cat, p.lat, p.lon, 0.0, epoch()).unwrap();
    assert_eq!((r.satellite.unwrap().id, r.skipped.len()), (good.id, 2));
    assert!(matches!(
        find_overhead_satellite(&cat[1..], p.lat, p.lon, 0.0, epoch()),
        Err(AppError::Sgp4Error(_))
    ));
}

#[test]
fn decay_watch_reports_skipped_and_counts_before_truncation() {
    // 16.2 rev/day is a ~200 km orbit.
    let mut cat: Vec<_> = (0..5)
        .map(|i| synthetic_sat(90010 + i, [51.6, 0.0, 0.001, 0.0, 0.0, 16.2]))
        .collect();
    cat.push(unparseable());
    let r = scan_decay_watch(&cat, 300.0, 2, &CancellationToken::new()).unwrap();
    assert_eq!(r.objects.len(), 2);
    assert_eq!(r.decaying_satellites_found, 5);
    assert_eq!((r.scanned_satellites_count, r.skipped.len()), (6, 1));
}

#[test]
fn relative_motion_counts_dropped_samples() {
    let a = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let b = synthetic_sat(90002, [51.6, 0.0, 0.001, 0.0, 1.0, 15.5]);
    let start = epoch() + Duration::days(365) - Duration::minutes(30);
    let r = calculate_relative_motion(&a, &b, start, 60, 60, &CancellationToken::new()).unwrap();
    assert_eq!(r.dropped_samples, 30);
    assert_eq!(r.trajectory.unwrap().len(), 31);
}

fn conjunction_scene(a: &Satellite, b: &Satellite, start: DateTime<Utc>) -> (String, usize) {
    let sats = HashMap::from([(a.id, a.clone()), (b.id, b.clone())]);
    let layer = SceneLayer::Conjunction {
        primary_id: a.id,
        secondary_id: b.id,
        max_distance_km: Some(10.0),
        label: None,
    };
    let (doc, dropped) = czml::compose_scene(
        "s",
        start,
        start + Duration::hours(1),
        60,
        &[layer],
        &sats,
        &CancellationToken::new(),
    )
    .unwrap();
    (serde_json::to_string(&doc).unwrap(), dropped)
}

#[test]
fn conjunction_layer_never_claims_safety_it_did_not_establish() {
    let a = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let b = synthetic_sat(90002, [51.6, 0.0, 0.001, 0.0, 180.0, 15.5]);

    let (doc, _) = conjunction_scene(&a, &a, epoch());
    assert!(doc.contains("same object") && !doc.contains("Safe"));

    let start = epoch() + Duration::days(365) - Duration::minutes(30);
    let (doc, dropped) = conjunction_scene(&a, &b, start);
    assert!(doc.contains("Incomplete screening") && !doc.contains("Safe"));
    assert!(!doc.contains("No conjunction"));
    assert_eq!(dropped, 60);

    let (doc, _) = conjunction_scene(&a, &b, epoch());
    assert!(doc.contains("No conjunction within 10.0 km"));
}

#[test]
fn pass_layer_says_when_the_search_stopped_early() {
    let sat = synthetic_sat(90001, [51.6, 0.0, 0.001, 0.0, 0.0, 15.5]);
    let scene = |start: DateTime<Utc>| {
        let layer = SceneLayer::Passes {
            satellite_id: sat.id,
            observer: SceneObserverLocation {
                lat: 40.0,
                lon: -75.0,
                alt_m: None,
            },
            min_elevation: None,
            label: None,
        };
        let sats = HashMap::from([(sat.id, sat.clone())]);
        let end = start + Duration::hours(1);
        let cancel = CancellationToken::new();
        let (doc, _) = czml::compose_scene("s", start, end, 60, &[layer], &sats, &cancel).unwrap();
        serde_json::to_string(&doc).unwrap()
    };
    // Propagation of this orbit fails from day 365, halfway through the scene.
    let doc = scene(epoch() + Duration::days(365) - Duration::minutes(30));
    assert!(doc.contains("Passes searched only until"), "{doc}");
    assert!(!scene(epoch()).contains("searched only until"));
}
