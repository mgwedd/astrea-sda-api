//! Collision probability against closed forms only: centred circular Gaussian
//! Pc = 1 - exp(-R^2 / 2 sigma^2), the Rician disk integral, and 1D Gaussian strips.
use astrea_sda_api::services::astrodynamics::calculate_foster_collision_probability as pc;

fn close(got: f64, want: f64, rel: f64) {
    assert!((got - want).abs() <= rel * want, "{got} vs {want}");
}

/// Offset circular Gaussian: P = sum over j of Poisson(j; d^2/2s^2) * P[Gamma(j+1) < R^2/2s^2]
/// (noncentral chi-square with 2 degrees of freedom).
fn rician(r: f64, s: f64, d: f64) -> f64 {
    let (lambda, x) = (d * d / (2.0 * s * s), r * r / (2.0 * s * s));
    let (mut weight, mut term, mut tail, mut sum) = ((-lambda).exp(), (-x).exp(), 0.0, 0.0);
    for j in 0..400 {
        tail += term;
        sum += weight * (1.0 - tail);
        weight *= lambda / f64::from(j + 1);
        term *= x / f64::from(j + 1);
    }
    sum
}

#[test]
fn centred_circular_gaussian_at_every_scale() {
    // sigma from 0.1 mm to 1 km around R = 10 m; the thin end used to return 2.4e-5.
    for sigma in [1e-4, 1e-2, 1.0, 5.0, 10.0, 100.0, 1000.0] {
        let r = pc(0.0, 7.0, 10.0, sigma, sigma, 0.0).unwrap();
        let exact = -(-(100.0_f64) / (2.0 * sigma * sigma)).exp_m1();
        close(r.collision_probability, exact, 1e-8);
    }
}

#[test]
fn offset_circular_gaussian_matches_rician() {
    for (r, s, d) in [(10.0, 20.0, 30.0), (10.0, 5.0, 12.0), (50.0, 20.0, 45.0)] {
        for angle in [0.0, 37.0, 90.0] {
            let got = pc(d / 1000.0, 7.0, r, s, s, angle).unwrap();
            close(got.collision_probability, rician(r, s, d), 1e-7);
        }
    }
}

#[test]
fn covariance_thin_in_one_axis_is_a_gaussian_strip() {
    // sigma_2 -> 0 with the miss along axis 1: Pc -> Phi((R-d)/s1) - Phi((-R-d)/s1). At d = 0 and
    // R = sigma_1 that is the one-sigma probability, 0.682689492.
    let r = pc(0.0, 7.0, 10.0, 10.0, 1e-4, 0.0).unwrap();
    close(r.collision_probability, 0.682_689_492, 1e-6);
    let r = pc(0.0, 7.0, 10.0, 1e-4, 10.0, 0.0).unwrap();
    close(r.collision_probability, 0.682_689_492, 1e-6);
}

#[test]
fn invalid_inputs_are_errors() {
    let nan = f64::NAN;
    let inf = f64::INFINITY;
    for a in [
        [nan, 7.0, 10.0, 50.0, 50.0, 0.0],
        [inf, 7.0, 10.0, 50.0, 50.0, 0.0],
        [-1.0, 7.0, 10.0, 50.0, 50.0, 0.0],
        [0.1, nan, 10.0, 50.0, 50.0, 0.0],
        [0.1, 0.0, 10.0, 50.0, 50.0, 0.0],
        [0.1, 7.0, 0.0, 50.0, 50.0, 0.0],
        [0.1, 7.0, nan, 50.0, 50.0, 0.0],
        [0.1, 7.0, 10.0, 0.0, 50.0, 0.0],
        [0.1, 7.0, 10.0, 50.0, inf, 0.0],
        [0.1, 7.0, 10.0, 50.0, 50.0, nan],
    ] {
        assert!(pc(a[0], a[1], a[2], a[3], a[4], a[5]).is_err(), "{a:?}");
    }
}

#[test]
fn hard_body_radius_is_not_floored() {
    let r = pc(0.0, 7.0, 0.01, 1.0, 1.0, 0.0).unwrap();
    assert_eq!(r.hard_body_radius_m, 0.01);
    close(r.collision_probability, -(-(1e-4_f64) / 2.0).exp_m1(), 1e-8);
}

#[test]
fn diluted_covariance_reports_the_maximum_and_is_not_safe() {
    // Isotropic, R << d: Pc(sigma) = R^2/(2 sigma^2) exp(-d^2/2 sigma^2) peaks at
    // sigma = d/sqrt(2) with Pc_max = R^2/(e d^2) = 3.68e-3 for R = 10 m, d = 100 m.
    let r = pc(0.1, 7.0, 10.0, 100_000.0, 100_000.0, 0.0).unwrap();
    assert!(r.collision_probability < 1e-7);
    assert!(r.is_diluted);
    close(
        r.max_collision_probability.unwrap(),
        1.0 / (100.0 * std::f64::consts::E),
        1e-2,
    );
    assert!(r.risk_category.starts_with("Indeterminate"));

    // Either side of the peak at sigma = 70.7 m.
    assert!(pc(0.1, 7.0, 1.0, 80.0, 80.0, 0.0).unwrap().is_diluted);
    let robust = pc(0.1, 7.0, 1.0, 60.0, 60.0, 0.0).unwrap();
    assert!(!robust.is_diluted && robust.max_collision_probability.is_none());
}

#[test]
fn slow_encounter_is_flagged() {
    // 3 sigma of 1 km at 1 m/s takes 3000 s, half an orbit; at 10 km/s it takes 0.3 s.
    let slow = pc(20.0, 0.001, 10.0, 1000.0, 1000.0, 0.0).unwrap();
    assert!(!slow.short_encounter_valid);
    assert!(slow.risk_category.starts_with("Indeterminate"));
    let fast = pc(20.0, 10.0, 10.0, 1000.0, 1000.0, 0.0).unwrap();
    assert!(fast.short_encounter_valid);
    assert!(fast.risk_category.starts_with("Negligible"));
}
