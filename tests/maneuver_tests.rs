use astrea_sda_api::{
    models::{AnomalyStatus, ManeuverType, Satellite, Tle},
    services::maneuver::{detect_anomalies, reconstruct_maneuvers},
};
use uuid::Uuid;

fn sat(name: &str, line1: &str, line2: &str) -> Satellite {
    Satellite {
        id: Uuid::new_v4(),
        name: name.to_string(),
        tle: Tle {
            line_one: line1.to_string(),
            line_two: line2.to_string(),
        },
        created_date: chrono::Utc::now(),
        last_modified_date: chrono::Utc::now(),
        ..Default::default()
    }
}

#[test]
fn test_single_tle_returns_zero_maneuvers_and_insufficient_data() {
    let s = sat(
        "ATLAS CENTAUR 2",
        "00694U 63047A   21239.66170074  .00000250  00000-0  20987-4 0  9994",
        "00694  30.3579   8.5616 0584817  14.9507 346.7615 14.02868132898397",
    );
    let history = [s.tle.clone()];

    let res = reconstruct_maneuvers(&s, &history, None, None, 0.1, 0.005).unwrap();
    assert_eq!(res.total_maneuvers_detected, 0);

    let anom = detect_anomalies(&s, &history, 3.0, 0.1, 0.005).unwrap();
    assert_eq!(anom.status, AnomalyStatus::InsufficientData);
}

#[test]
fn test_maneuver_reconstruction_with_synthetic_tle_pair() {
    let s = sat(
        "ATLAS CENTAUR 2",
        "00694U 63047A   21239.66170074  .00000250  00000-0  20987-4 0  9994",
        "00694  30.3579   8.5616 0584817  14.9507 346.7615 14.02868132898397",
    );
    let tle2 = Tle {
        line_one: "00694U 63047A   21240.66170074  .00000250  00000-0  20987-4 0  9996".to_string(),
        line_two: "00694  30.3579   8.5616 0584817  14.9507 346.7615 14.00000000898397".to_string(),
    };
    let history = [s.tle.clone(), tle2];

    let res = reconstruct_maneuvers(&s, &history, None, None, 0.1, 0.005).unwrap();
    assert_eq!(res.tle_epochs_analyzed, 2);
    assert_eq!(res.total_maneuvers_detected, 0);
    assert_eq!(res.undetermined_windows.len(), 1);
    assert!(res.undetermined_windows[0].semi_major_axis_change_km > 0.0);
}

fn checksum(body: &str) -> String {
    let sum: u32 = body
        .chars()
        .map(|c| c.to_digit(10).unwrap_or(u32::from(c == '-')))
        .sum();
    format!("{body}{}", sum % 10)
}

fn tle_at(day: f64, mean_motion: f64) -> Tle {
    Tle {
        line_one: checksum(&format!(
            "1 00694U 63047A   {day:.8}  .00000250  00000-0  20987-4 0  999"
        )),
        line_two: checksum(&format!(
            "2 00694  30.3579   8.5616 0584817  14.9507 346.7615 {mean_motion:11.8}89839"
        )),
    }
}

// A steady drag decay (~0.3 km/day) is the quiescent baseline and must not be flagged once the
// trailing-median drift is known; only the later step (a ~3 km raise) is a maneuver.
#[test]
fn steady_decay_is_baseline_and_only_the_step_is_flagged() {
    let s = sat(
        "ATLAS CENTAUR 2",
        &tle_at(21239.5, 14.0).line_one,
        &tle_at(21239.5, 14.0).line_two,
    );
    let mut history = Vec::new();
    for k in 0..6 {
        history.push(tle_at(21239.5 + k as f64, 14.0 + 0.001 * k as f64));
    }
    // raise: mean motion drops by 0.01 rev/day relative to the trend
    history.push(tle_at(21245.5, 14.0 + 0.006 - 0.01));

    let res = reconstruct_maneuvers(&s, &history, None, None, 0.5, 0.005).unwrap();
    assert_eq!(res.total_maneuvers_detected, 1, "{:?}", res.maneuvers);
    assert_eq!(
        res.maneuvers[0].maneuver_type,
        ManeuverType::SemiMajorAxisIncrease
    );
}

/// Mean motion of a circular orbit `offset_km` above the one of 14 rev/day (Kepler's third law;
/// offsets of a few kilometres shift the Brouwer mean axis by the same amount).
fn raised(offset_km: f64) -> f64 {
    let a = (398_600.8_f64 * (86_400.0 / (14.0 * std::f64::consts::TAU)).powi(2)).cbrt();
    14.0 * (a / (a + offset_km)).powf(1.5)
}

/// Days since 21239 and semi-major axis offsets: element sets every 0.1 to 0.4 days with a few
/// three-day gaps, drifting down 50 m/day, with fit noise of up to `noise_km` either way.
fn irregular_history(seed: u64, noise_km: f64) -> Vec<(f64, f64)> {
    let mut state = seed;
    let mut unit = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as f64 / (1_u64 << 31) as f64
    };
    let mut day = 0.0;
    (0..60)
        .map(|k| {
            day += if k % 15 == 14 {
                3.0
            } else {
                0.1 + 0.3 * unit()
            };
            (day, -0.05 * day + noise_km * (2.0 * unit() - 1.0))
        })
        .collect()
}

fn satellite_with(history: &[(f64, f64)]) -> (Satellite, Vec<Tle>) {
    let tles: Vec<Tle> = history
        .iter()
        .map(|&(day, offset_km)| tle_at(21239.0 + day, raised(offset_km)))
        .collect();
    (
        sat("ATLAS CENTAUR 2", &tles[0].line_one, &tles[0].line_two),
        tles,
    )
}

#[test]
fn fit_noise_between_closely_spaced_epochs_is_not_a_maneuver() {
    for seed in 1..=25 {
        let (s, tles) = satellite_with(&irregular_history(seed, 0.02));
        let res = reconstruct_maneuvers(&s, &tles, None, None, 0.1, 0.005).unwrap();
        assert_eq!(
            res.total_maneuvers_detected, 0,
            "{seed}: {:?}",
            res.maneuvers
        );
    }
}

#[test]
fn a_raise_among_closely_spaced_noisy_epochs_is_found_once() {
    for seed in 1..=25 {
        let mut history = irregular_history(seed, 0.02);
        for (_, offset_km) in &mut history[40..] {
            *offset_km += 1.0;
        }
        let (s, tles) = satellite_with(&history);
        let res = reconstruct_maneuvers(&s, &tles, None, None, 0.1, 0.005).unwrap();
        assert_eq!(
            res.total_maneuvers_detected, 1,
            "{seed}: {:?}",
            res.maneuvers
        );
        let found = &res.maneuvers[0];
        assert!((found.semi_major_axis_residual_km - 1.0).abs() < 0.1);
        let start = chrono::NaiveDate::from_ymd_opt(2021, 8, 27).unwrap();
        let midnight = start.and_hms_opt(0, 0, 0).unwrap().and_utc();
        let day = (found.window_end - midnight).num_seconds() as f64 / 86_400.0;
        assert!(
            (day - history[40].0).abs() < 1e-3,
            "{day} {}",
            history[40].0
        );
    }
}

#[test]
fn the_anomaly_is_reported_at_the_epoch_of_the_raise() {
    let history: Vec<(f64, f64)> = (0..14)
        .map(|k| {
            (
                f64::from(k),
                if k >= 9 { 2.0 } else { 0.0 } - 0.05 * f64::from(k),
            )
        })
        .collect();
    let (s, tles) = satellite_with(&history);
    let res = detect_anomalies(&s, &tles, 3.0, 0.1, 0.005).unwrap();
    assert_eq!(res.status, AnomalyStatus::AnomalyDetected);
    let flagged: Vec<usize> = (0..14)
        .filter(|&k| res.residual_history[k].is_anomaly)
        .collect();
    assert_eq!(flagged, [9]);
}
