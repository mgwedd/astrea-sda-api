//! Checks of the refined math spec against independent oracles (closed-form geometry,
//! Vallado, and the sgp4 crate's own Brouwer recovery).
use astrea_sda_api::services::astrodynamics::*;
use chrono::{TimeZone, Utc};
use tokio_util::sync::CancellationToken;

const MU: f64 = 398_600.441_8;

#[test]
fn tt_minus_utc_is_69_184_seconds_and_ut1_equals_utc_without_eop() {
    let t = Utc.with_ymd_and_hms(2024, 3, 24, 0, 0, 0).unwrap();
    let dt_s = (julian_date_tt(t) - julian_date(t)) * 86_400.0;
    assert!((dt_s - 69.184).abs() < 1e-3, "{dt_s}");
    assert_eq!(julian_date_ut1(t), julian_date(t));
}

// Vallado Example 5-1: Sun at 2006-04-02 00:00 UT1 = [146186212, 28788976, 12481064] km (MOD).
#[test]
fn sun_direction_matches_vallado_example_5_1() {
    let t = Utc.with_ymd_and_hms(2006, 4, 2, 0, 0, 0).unwrap();
    let got = calculate_sun_position_eci(t);
    let exp = [146_186_212.0, 28_788_976.0, 12_481_064.0];
    let dot: f64 = got.iter().zip(exp).map(|(a, b)| a * b).sum();
    let n = |v: &[f64]| v.iter().map(|x| x * x).sum::<f64>().sqrt();
    let ang = (dot / (n(&got) * n(&exp)))
        .clamp(-1.0, 1.0)
        .acos()
        .to_degrees();
    assert!(ang < 0.02, "direction error {ang} deg");
}

#[test]
fn local_radius_matches_wgs84_closed_forms() {
    assert!((local_earth_radius_km(0.0) - 6378.137).abs() < 1e-6);
    assert!((local_earth_radius_km(90.0) - 6_356.752_314).abs() < 1e-3);
    assert!((local_earth_radius_km(-90.0) - 6_356.752_314).abs() < 1e-3);
    // Geodetic 45 deg: R = 6367.489 km (standard WGS-84 value)
    assert!((local_earth_radius_km(45.0) - 6367.489).abs() < 0.01);
}

// Independent oracle: R * acos(R / (R + h)) with WGS-84 radii evaluated outside the crate
// (equator a, geodetic 45 deg 6367.4895 km, pole b), h = 500 km.
#[test]
fn footprint_radius_uses_local_radius() {
    for (lat, expected) in [(0.0, 2446.9500), (45.0, 2444.7818), (90.0, 2442.5933)] {
        let got = calculate_footprint_radius(500.0, lat).unwrap();
        assert!(
            (got - expected).abs() < 1e-3,
            "lat {lat}: {got} vs {expected}"
        );
    }
}

#[test]
fn polar_cap_is_never_simple_even_at_the_pole() {
    // cos(90 deg) -> 0 would divide by ~0; the guard must return before it
    assert!(!footprint_ring_is_simple(90.0, 0.0, 100.0));
    assert!(!footprint_ring_is_simple(-90.0, 10.0, 2000.0));
    assert!(footprint_ring_is_simple(0.0, 0.0, 2000.0));
}

/// Appends the TLE modulo-10 checksum (digits count, '-' counts 1).
fn with_checksum(body: &str) -> String {
    let sum: u32 = body
        .chars()
        .map(|c| c.to_digit(10).unwrap_or(u32::from(c == '-')))
        .sum();
    format!("{body}{}", sum % 10)
}

#[test]
fn brouwer_sma_matches_sgp4_crate_recovery_and_differs_from_kepler() {
    let l1 = with_checksum("1 25544U 98067A   24084.00000000  .00016717  00000-0  10270-3 0  999");
    let l2 = with_checksum("2 25544  98.0000 208.9163 0006317  69.9862  25.2906 15.50000000    1");
    let e = sgp4::Elements::from_tle(None, l1.as_bytes(), l2.as_bytes()).unwrap();
    let got = brouwer_mean_semi_major_axis_km(&e);

    let g = &sgp4::WGS72;
    let n_o = e.mean_motion * 2.0 * std::f64::consts::PI / 1440.0;
    let orbit = sgp4::Orbit::from_kozai_elements(
        g,
        e.inclination.to_radians(),
        e.right_ascension.to_radians(),
        e.eccentricity,
        e.argument_of_perigee.to_radians(),
        e.mean_anomaly.to_radians(),
        n_o,
    )
    .unwrap();
    let oracle = (g.ke / orbit.mean_motion).powf(2.0 / 3.0) * g.ae;
    assert!((got - oracle).abs() < 0.05, "{got} vs {oracle}");

    let n = e.mean_motion * 2.0 * std::f64::consts::PI / 86_400.0;
    let kepler = (MU / (n * n)).cbrt();
    assert!(
        (got - kepler).abs() > 1.0,
        "Kepler differs by {}",
        got - kepler
    );
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    [v[0] / n, v[1] / n, v[2] / n]
}

#[test]
fn circular_inclined_orbit_reports_argument_of_latitude_as_true_anomaly() {
    let (i, raan, u) = (51.6f64.to_radians(), 40f64.to_radians(), 70f64.to_radians());
    let r = 6778.0;
    let pos = [
        r * (raan.cos() * u.cos() - raan.sin() * u.sin() * i.cos()),
        r * (raan.sin() * u.cos() + raan.cos() * u.sin() * i.cos()),
        r * u.sin() * i.sin(),
    ];
    let v = (MU / r).sqrt();
    let vel = [
        v * (-raan.cos() * u.sin() - raan.sin() * u.cos() * i.cos()),
        v * (-raan.sin() * u.sin() + raan.cos() * u.cos() * i.cos()),
        v * u.cos() * i.sin(),
    ];
    let el = osculating_elements(pos, vel);
    assert_eq!(el.arg_of_perigee_deg, 0.0);
    assert!(
        (el.true_anomaly_deg - 70.0).abs() < 1e-6,
        "{}",
        el.true_anomaly_deg
    );
    assert!((el.raan_deg - 40.0).abs() < 1e-6);
    assert!((el.mean_anomaly_deg - 70.0).abs() < 1e-4);
}

#[test]
fn circular_equatorial_orbit_reports_true_longitude() {
    let r = 42_164.0;
    let l = 123f64.to_radians();
    let v = (MU / r).sqrt();
    let pos = [r * l.cos(), r * l.sin(), 0.0];
    let vel = [-v * l.sin(), v * l.cos(), 0.0];
    let el = osculating_elements(pos, vel);
    assert_eq!((el.raan_deg, el.arg_of_perigee_deg), (0.0, 0.0));
    assert!(
        (el.true_anomaly_deg - 123.0).abs() < 1e-6,
        "{}",
        el.true_anomaly_deg
    );

    // retrograde: motion reversed, angle measured against rotation sense
    let el = osculating_elements(pos, [v * l.sin(), -v * l.cos(), 0.0]);
    assert!(
        (el.true_anomaly_deg - 237.0).abs() < 1e-6,
        "{}",
        el.true_anomaly_deg
    );
    let _ = unit(pos);
}

#[test]
fn equatorial_elliptical_orbit_reports_longitude_of_periapsis() {
    // periapsis at longitude 200 deg, satellite at periapsis (nu = 0)
    let (a, e) = (20_000.0f64, 0.3f64);
    let rp = a * (1.0 - e);
    let vp = (MU * (1.0 + e) / rp).sqrt();
    let w = 200f64.to_radians();
    let pos = [rp * w.cos(), rp * w.sin(), 0.0];
    let vel = [-vp * w.sin(), vp * w.cos(), 0.0];
    let el = osculating_elements(pos, vel);
    assert_eq!(el.raan_deg, 0.0);
    assert!(
        (el.arg_of_perigee_deg - 200.0).abs() < 1e-6,
        "{}",
        el.arg_of_perigee_deg
    );
    assert!(el.true_anomaly_deg < 1e-4 || el.true_anomaly_deg > 360.0 - 1e-4);
}

// Oracle: purely radial motion with no gravitational term reduces to sqrt((1-b)/(1+b)).
#[test]
fn relativistic_doppler_reduces_to_radial_closed_form() {
    let c = 299_792.458;
    let (f0, v) = (8.4e9, 7.6);
    for rr in [v, -v] {
        let got = relativistic_received_freq_hz(f0, rr, v, 0.0, 7000.0, 7000.0);
        let b = rr / c;
        let exact = f0 * ((1.0 - b) / (1.0 + b)).sqrt();
        assert!((got - exact).abs() < 1e-6, "{got} vs {exact}");
    }
}

// The gravitational blue shift for LEO is ~4e-11 (spec 8.2).
#[test]
fn gravitational_shift_is_about_4e_minus_11_for_leo() {
    let f0 = 1.0e10;
    let with = relativistic_received_freq_hz(f0, 0.0, 0.0, 0.0, 6378.137, 6778.0);
    let rel = with / f0 - 1.0;
    assert!((rel - 4.1e-11).abs() < 0.3e-11, "{rel}");
}

// Time dilation uses inertial speeds of both ends: sqrt((1 - bs^2) / (1 - bo^2)).
#[test]
fn relativistic_doppler_uses_inertial_speeds_of_transmitter_and_receiver() {
    let c = 299_792.458;
    let (f0, vs, vo) = (1.0e10, 7.6, 0.4651);
    let got = relativistic_received_freq_hz(f0, 0.0, vs, vo, 7000.0, 7000.0);
    let exact = f0 * ((1.0 - (vs / c).powi(2)) / (1.0 - (vo / c).powi(2))).sqrt();
    assert!((got - exact).abs() < 1e-6, "{got} vs {exact}");
}

#[test]
fn mean_obliquity_at_j2000_is_the_spec_value() {
    assert!((mean_obliquity_rad(0.0).to_degrees() - 23.439).abs() < 1e-12);
}

/// Angle between two vectors in arcseconds, and the difference of their lengths.
fn compare(got: [f64; 3], truth: [f64; 3]) -> (f64, f64) {
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = [
        got[1] * truth[2] - got[2] * truth[1],
        got[2] * truth[0] - got[0] * truth[2],
        got[0] * truth[1] - got[1] * truth[0],
    ];
    let angle = dot(cross, cross).sqrt().atan2(dot(got, truth));
    (
        angle.to_degrees() * 3600.0,
        (dot(got, got).sqrt() - dot(truth, truth).sqrt()).abs(),
    )
}

// Truth: JPL DE421 geometric geocentric positions in TEME, km, from Skyfield 1.49.
#[test]
fn moon_and_sun_match_the_jpl_ephemeris() {
    let utc = |y, mo, d, h, mi| Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap();
    for (t, moon, sun) in [
        (
            utc(2024, 3, 24, 0, 0),
            [-399_569.1, 59_173.0, 43_407.9],
            [148_803_668.9, 9_182_234.3, 3_979_563.8],
        ),
        (
            utc(2024, 10, 2, 12, 0),
            [-403_693.4, -43_596.6, -18_945.8],
            [-147_537_592.9, -23_357_126.4, -10_125_463.0],
        ),
        (
            utc(2025, 6, 11, 6, 0),
            [-70_792.2, -345_897.3, -187_848.9],
            [24_841_808.8, 137_475_673.4, 59_599_534.2],
        ),
        (
            utc(2026, 1, 3, 18, 0),
            [-111_664.3, 306_114.4, 160_562.8],
            [34_027_251.5, -131_302_469.5, -56_922_637.1],
        ),
        (
            utc(2026, 8, 12, 17, 45),
            [-281_550.3, 213_623.5, 98_809.4],
            [-116_192_784.5, 89_321_309.1, 38_721_254.9],
        ),
    ] {
        let (arcsec, km) = compare(calculate_lunar_position_eci(t), moon);
        assert!(
            arcsec < 20.0 && km < 50.0,
            "Moon at {t}: {arcsec}\", {km} km"
        );
        let (arcsec, km) = compare(calculate_sun_position_eci(t), sun);
        assert!(
            arcsec < 40.0 && km < 50_000.0,
            "Sun at {t}: {arcsec}\", {km} km"
        );
    }
}

// A polar orbit with w = 90 deg has its perigee over the pole, so the reference radius is b.
#[test]
fn apsis_altitudes_use_local_radius() {
    let (hp, ha) = apsis_altitudes_km(7000.0, 0.01, 90.0, 90.0);
    assert!((hp - (7000.0 * 0.99 - 6_356.752_314)).abs() < 1e-3, "{hp}");
    assert!((ha - (7000.0 * 1.01 - 6_356.752_314)).abs() < 1e-3, "{ha}");
    // Equatorial orbit: apsides on the equator, radius a
    let (hp, _) = apsis_altitudes_km(7000.0, 0.01, 0.0, 45.0);
    assert!((hp - (7000.0 * 0.99 - 6378.137)).abs() < 1e-9);
}

// Transit edges and centre are computed, not synthesized: ordered, consistent, and not the old
// fixed +/-1 s window.
#[test]
fn transit_times_are_refined_from_the_geometry() {
    use astrea_sda_api::models::{Satellite, Tle, TransitTarget};
    let sat = Satellite {
        id: uuid::Uuid::new_v4(),
        name: "ISS".into(),
        tle: Tle {
            line_one: "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996"
                .into(),
            line_two: "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012"
                .into(),
        },
        created_date: Utc::now(),
        last_modified_date: Utc::now(),
        ..Default::default()
    };
    let start = Utc.with_ymd_and_hms(2024, 3, 24, 0, 0, 0).unwrap();
    let res = find_transits(
        TransitTarget::Sun,
        &[sat],
        30.0,
        -97.0,
        100.0,
        start,
        7,
        60.0,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(res.transits_found > 0);
    for m in &res.results {
        assert!(m.transit_start_utc <= m.transit_center_utc);
        assert!(m.transit_center_utc <= m.transit_end_utc);
        let span = (m.transit_end_utc - m.transit_start_utc).num_milliseconds() as f64 / 1000.0;
        assert!((m.transit_duration_seconds - span).abs() < 1e-9);
        assert!(m.min_angular_separation_deg <= 60.0);
    }
    assert!(res.results.iter().any(|m| m.transit_duration_seconds > 2.0));
}
