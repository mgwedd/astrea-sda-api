//! Ephemeris guards. States come from the SGP4 verification set of Vallado et al., "Revisiting
//! Spacetrack Report #3" (AIAA 2006-6753), as shipped with the sgp4 crate; the rest is geometry.
mod common;

use astrea_sda_api::{
    error::AppError,
    models::{Satellite, Tle},
    services::{
        astrodynamics::{calculate_satellite_state, find_pass_schedule, generate_ground_track},
        ephemeris::{Ephemeris, MAX_TLE_AGE_DAYS},
    },
};
use chrono::{DateTime, Duration, Utc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn sat(l1: &str, l2: &str) -> Satellite {
    Satellite {
        id: Uuid::nil(),
        name: "T".into(),
        tle: Tle {
            line_one: l1.into(),
            line_two: l2.into(),
        },
        created_date: Utc::now(),
        last_modified_date: Utc::now(),
    }
}

fn teme_example() -> Satellite {
    sat(
        "1 00005U 58002B   00179.78495062  .00000023  00000-0  28098-4 0  4753",
        "2 00005  34.2682 348.7242 1859667 331.7664  19.3264 10.82419157413667",
    )
}

/// 16.5 rev/day gives a = 6518 km by Kepler's third law; with e = 0.05 perigee radius is 6192 km,
/// ~180 km inside the Earth, and apogee radius 6844 km. Mean anomaly 0 puts perigee at epoch.
fn subsurface_perigee() -> Satellite {
    common::synthetic_sat(90001, [51.6, 100.0, 0.05, 0.0, 0.0, 16.5])
}

#[test]
fn propagation_matches_vallado_verification_states() {
    let eph = Ephemeris::from_satellite(&teme_example()).unwrap();
    for (minutes, pos, vel) in [
        (
            0,
            [7022.46529266, -1400.08296755, 0.03995155],
            [1.893841015, 6.405893759, 4.534807250],
        ),
        (
            1440,
            [-938.55923943, -6268.18748831, -4294.02924751],
            [7.536105209, -0.427127707, 0.989878080],
        ),
    ] {
        let p = eph
            .propagate(eph.epoch() + Duration::minutes(minutes))
            .unwrap();
        for k in 0..3 {
            assert!((p.position[k] - pos[k]).abs() < 1e-5, "{minutes} min r{k}");
            assert!((p.velocity[k] - vel[k]).abs() < 1e-8, "{minutes} min v{k}");
        }
    }
}

#[test]
fn state_inside_the_earth_is_an_error() {
    let s = subsurface_perigee();
    let eph = Ephemeris::from_satellite(&s).unwrap();
    assert!(matches!(
        eph.propagate(eph.epoch()),
        Err(AppError::Sgp4Error(_))
    ));
    assert!(calculate_satellite_state(&s, eph.epoch()).is_err());
    // Half a revolution later the same object is at apogee, well above the surface.
    let half_rev = Duration::seconds((86_400.0_f64 / 16.5 / 2.0) as i64);
    assert!(eph.propagate(eph.epoch() + half_rev).is_ok());
}

#[test]
fn sampled_range_counts_failures_and_errors_when_nothing_is_left() {
    let eph = Ephemeris::from_satellite(&subsurface_perigee()).unwrap();
    let live = CancellationToken::new();
    let s = eph.range(eph.epoch(), 5236, 60, &live).unwrap();
    assert!(s.dropped > 0 && !s.points.is_empty());
    assert_eq!(s.dropped + s.points.len(), 5236 / 60 + 1);
    assert!(eph.range(eph.epoch(), 60, 60, &live).is_err());
}

#[test]
fn propagation_far_from_epoch_is_refused_both_ways() {
    let eph = Ephemeris::from_satellite(&teme_example()).unwrap();
    let limit = Duration::days(MAX_TLE_AGE_DAYS as i64);
    let s = Duration::seconds(1);
    assert!(eph.propagate(eph.epoch() + limit).is_ok());
    assert!(eph.propagate(eph.epoch() + limit + s).is_err());
    assert!(eph.propagate(eph.epoch() - limit - s).is_err());
}

#[test]
fn state_reports_tle_epoch_and_signed_age() {
    let s = teme_example();
    let epoch = Ephemeris::from_satellite(&s).unwrap().epoch();
    let after = calculate_satellite_state(&s, epoch + Duration::hours(36)).unwrap();
    assert_eq!(after.tle_epoch, epoch);
    assert!((after.tle_age_days - 1.5).abs() < 1e-9);
    let before = calculate_satellite_state(&s, epoch - Duration::hours(12)).unwrap();
    assert!((before.tle_age_days + 0.5).abs() < 1e-9);
}

#[test]
fn calendar_limits_are_errors_not_panics() {
    let s = teme_example();
    let live = CancellationToken::new();
    for t in [DateTime::<Utc>::MAX_UTC, DateTime::<Utc>::MIN_UTC] {
        assert!(calculate_satellite_state(&s, t).is_err());
        assert!(generate_ground_track(&s, t, 90, 60, true, true, &live).is_err());
        assert!(find_pass_schedule(&s, 0.0, 0.0, 0.0, t, 5.0, 1, false, &live).is_err());
    }
}
