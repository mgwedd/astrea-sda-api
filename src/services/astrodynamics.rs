use crate::error::AppError;
use crate::models::{
    CartesianState, ClassicalKeplerianElements, CollisionProbabilityResponse, ConjunctionMatch,
    ConjunctionSearchResponse, CoordinateFrame, DecayWatchResponse, DopplerResponse,
    ElementTransformRequest, ElementTransformResponse, FrameTransformRequest,
    FrameTransformResponse, GeoJsonFeature, GeoJsonGeometry, GeodeticCoordinates,
    GroundTrackResponse, IlluminationResponse, KeplerianElements, LightingState, LookAnglesDetail,
    ModifiedEquinoctialElements, NextVisiblePassResponse, ObserverTwilightState, OverheadResponse,
    PassScheduleResponse, RelativeMotionPoint, RelativeMotionResponse, Satellite,
    SatelliteDecayRiskResponse, SatellitePass, SatelliteStateResponse, SatelliteSummary,
    SkippedObject, TransitMatch, TransitPredictionResponse, TransitTarget,
};
use crate::services::czml;
use crate::services::ephemeris::{offset_secs, offset_time, Ephemeris, Samples};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use sgp4::Elements;
use std::cell::{Cell, RefCell};
use tokio_util::sync::CancellationToken;

pub struct LookAngles {
    pub azimuth: f64,
    pub elevation: f64,
    pub range_km: f64,
}

/// Normalizes a TLE line: ensures correct line number prefix ('1' or '2') and 69-char width
pub fn normalize_tle_line(line: &str, expected_line_num: char) -> String {
    let mut trimmed = line.trim().to_string();
    if !trimmed.starts_with(expected_line_num) {
        trimmed = format!("{} {}", expected_line_num, trimmed);
    }
    if trimmed.len() < 69 {
        format!("{:<69}", trimmed)
    } else {
        trimmed
    }
}

/// Leading characters of an Alpha-5 catalogue number: A stands for 10, Z for 33; I and O are unused.
const ALPHA5: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";

/// Highest catalogue number the five TLE columns can hold, in Alpha-5 form.
pub const MAX_TLE_CATALOG_NUMBER: u64 = 339_999;

/// The five TLE columns for a catalogue number: digits up to 99999, then Alpha-5 (100057 is
/// `A0057`). `None` when the number does not fit.
pub fn format_catalog_number(number: u64) -> Option<String> {
    if number <= 99_999 {
        return Some(format!("{number:05}"));
    }
    let lead = usize::try_from(number / 10_000 - 10).ok()?;
    let letter = char::from(*ALPHA5.get(lead)?);
    Some(format!("{letter}{:04}", number % 10_000))
}

/// Replaces the letter of an Alpha-5 catalogue number with 0 and returns the value it stood for.
/// Letters count as 0 in the checksum, so the line's checksum still holds.
fn take_alpha5(line: &mut String) -> u64 {
    let letter = line.as_bytes().get(2).copied();
    let Some(lead) = ALPHA5.iter().position(|&l| Some(l) == letter) else {
        return 0;
    };
    line.replace_range(2..3, "0");
    (lead as u64 + 10) * 10_000
}

/// Parses satellite TLE into SGP4 `Elements`.
pub fn parse_satellite_elements(satellite: &Satellite) -> Result<Elements, AppError> {
    parse_tle_elements_raw(
        &satellite.name,
        &satellite.tle.line_one,
        &satellite.tle.line_two,
    )
}

/// Parses raw TLE lines with normalization into SGP4 `Elements`. The `sgp4` crate reads only
/// numeric catalogue numbers, so Alpha-5 is resolved here.
pub fn parse_tle_elements_raw(
    name: &str,
    line_one: &str,
    line_two: &str,
) -> Result<Elements, AppError> {
    let mut line1 = normalize_tle_line(line_one, '1');
    let mut line2 = normalize_tle_line(line_two, '2');
    let alpha5 = take_alpha5(&mut line1);
    if take_alpha5(&mut line2) != alpha5 {
        return Err(AppError::Sgp4Error(
            "Failed to parse TLE: the lines have different catalogue numbers".to_string(),
        ));
    }
    let mut elements =
        Elements::from_tle(Some(name.to_string()), line1.as_bytes(), line2.as_bytes())
            .map_err(|e| AppError::Sgp4Error(format!("Failed to parse TLE: {:?}", e)))?;
    elements.norad_id += alpha5;
    Ok(elements)
}

/// Julian Date (UTC) from the Unix epoch, including sub-second precision
pub fn julian_date(time: DateTime<Utc>) -> f64 {
    time.timestamp_millis() as f64 / 86_400_000.0 + 2_440_587.5
}

/// TAI-UTC in seconds (valid since 2017-01-01, no leap second scheduled)
pub const DELTA_AT_S: f64 = 37.0;
/// TT-TAI in seconds (exact)
pub const TT_MINUS_TAI_S: f64 = 32.184;
/// UT1-UTC in seconds. Taken as 0 (|DUT1| < 0.9 s, <= 0.0038 deg GMST error, ~0.4 km); no IERS feed.
pub const DUT1_S: f64 = 0.0;

/// Julian Date (TT) for ephemeris evaluation: JD_UTC + (dAT + 32.184 s)/86400
pub fn julian_date_tt(time: DateTime<Utc>) -> f64 {
    julian_date(time) + (DELTA_AT_S + TT_MINUS_TAI_S) / 86_400.0
}

/// Julian Date (UT1) for Earth rotation: JD_UTC + DUT1/86400
pub fn julian_date_ut1(time: DateTime<Utc>) -> f64 {
    julian_date(time) + DUT1_S / 86_400.0
}

/// Computes Local Sidereal Time (Greenwich Mean Sidereal Time + East Longitude) in radians
pub fn calculate_local_sidereal_time(time: DateTime<Utc>, lon_deg: f64) -> f64 {
    let d = julian_date_ut1(time) - 2451545.0;
    // GMST in degrees, IAU 1982 (Vallado eq. 3-47) including the T^2 and T^3 terms: dropping
    // them costs ~0.09 arcsec (~3 m) in 2026 and grows quadratically.
    let t = d / 36_525.0;
    let gmst_deg = (280.46061837 + 360.98564736629 * d + 0.000387933 * t * t
        - t * t * t / 38_710_000.0)
        % 360.0;
    let gmst = if gmst_deg < 0.0 {
        gmst_deg + 360.0
    } else {
        gmst_deg
    };

    let lst_deg = (gmst + lon_deg) % 360.0;
    if lst_deg < 0.0 {
        (lst_deg + 360.0).to_radians()
    } else {
        lst_deg.to_radians()
    }
}

/// Converts ECI position [x, y, z] to ECF position
pub fn eci_to_ecf(eci: [f64; 3], lst_rad: f64) -> [f64; 3] {
    let x = eci[0] * lst_rad.cos() + eci[1] * lst_rad.sin();
    let y = -eci[0] * lst_rad.sin() + eci[1] * lst_rad.cos();
    let z = eci[2];
    [x, y, z]
}

/// Calculates Topocentric Horizon look angles (Azimuth, Elevation, Slant Range).
/// Errors when the range is zero or not finite: no direction is defined.
pub fn ecf_to_look_angles(
    lat_deg: f64,
    lon_deg: f64,
    alt_km: f64,
    sat_ecf: [f64; 3],
) -> Result<LookAngles, AppError> {
    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();

    let re = 6378.137; // WGS84 Equatorial radius
    let f = 1.0 / 298.257223563;
    let c = 1.0 / (1.0 - (2.0 * f - f * f) * lat_rad.sin() * lat_rad.sin()).sqrt();

    // Observer ECF coordinates
    let obs_x = (re * c + alt_km) * lat_rad.cos() * lon_rad.cos();
    let obs_y = (re * c + alt_km) * lat_rad.cos() * lon_rad.sin();
    let obs_z = (re * (c * (1.0 - f) * (1.0 - f)) + alt_km) * lat_rad.sin();

    // Range vector in ECF
    let rx = sat_ecf[0] - obs_x;
    let ry = sat_ecf[1] - obs_y;
    let rz = sat_ecf[2] - obs_z;

    // Rotate ECF vector to Topocentric Horizon frame (South, East, Up)
    let top_s = lat_rad.sin() * lon_rad.cos() * rx + lat_rad.sin() * lon_rad.sin() * ry
        - lat_rad.cos() * rz;
    let top_e = -lon_rad.sin() * rx + lon_rad.cos() * ry;
    let top_u = lat_rad.cos() * lon_rad.cos() * rx
        + lat_rad.cos() * lon_rad.sin() * ry
        + lat_rad.sin() * rz;

    let range_km = (rx * rx + ry * ry + rz * rz).sqrt();
    if !range_km.is_finite() || range_km < 1e-6 {
        return Err(AppError::BadRequest(format!(
            "look angles are undefined at a range of {range_km} km from the observer"
        )));
    }
    let elevation = (top_u / range_km).clamp(-1.0, 1.0).asin().to_degrees();

    let mut azimuth = top_e.atan2(-top_s).to_degrees();
    if azimuth < 0.0 {
        azimuth += 360.0;
    }

    Ok(LookAngles {
        azimuth,
        elevation,
        range_km,
    })
}

/// SGP4 propagation helper returning LookAngles at a specific timestamp
pub fn calculate_look_angles(
    satellite: &Satellite,
    lat: f64,
    lon: f64,
    alt: f64,
    time: DateTime<Utc>,
) -> Result<LookAngles, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    calculate_look_angles_from_ephemeris(&ephem, lat, lon, alt, time)
}

/// SGP4 look-angles evaluation using an already instantiated `Ephemeris`
pub fn calculate_look_angles_from_ephemeris(
    ephem: &Ephemeris,
    lat: f64,
    lon: f64,
    alt: f64,
    time: DateTime<Utc>,
) -> Result<LookAngles, AppError> {
    let prediction = ephem.propagate(time)?;
    let lst = calculate_local_sidereal_time(time, 0.0);
    let sat_ecf = eci_to_ecf(prediction.position, lst);
    ecf_to_look_angles(lat, lon, alt / 1000.0, sat_ecf)
}

/// SGP4 TEME position (km) at a timestamp
pub fn satellite_position_eci(
    satellite: &Satellite,
    time: DateTime<Utc>,
) -> Result<[f64; 3], AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    let prediction = ephem.propagate(time)?;
    Ok(prediction.position)
}

/// Lambertian-sphere phase function Phi(gamma) = (sin g + (pi - g) cos g) / pi
pub fn lambert_sphere_phase_function(gamma_rad: f64) -> f64 {
    (gamma_rad.sin() + (std::f64::consts::PI - gamma_rad) * gamma_rad.cos()) / std::f64::consts::PI
}

/// Apparent visual magnitude: M0 + 5 log10(max(rho/1000, 0.1)) - 2.5 log10(max(Phi(gamma), 1e-3)),
/// with M0 = 2.5 at rho = 1000 km and zero phase angle
pub fn visual_magnitude(range_km: f64, phase_angle_rad: f64) -> f64 {
    2.5 + 5.0 * (range_km / 1000.0).max(0.1).log10()
        - 2.5
            * lambert_sphere_phase_function(phase_angle_rad)
                .max(1e-3)
                .log10()
}

/// Phase angle (Sun-satellite-observer) in radians, all vectors in TEME
pub fn phase_angle_rad(sat_eci: [f64; 3], obs_eci: [f64; 3], sun_eci: [f64; 3]) -> f64 {
    let a = [
        sun_eci[0] - sat_eci[0],
        sun_eci[1] - sat_eci[1],
        sun_eci[2] - sat_eci[2],
    ];
    let b = [
        obs_eci[0] - sat_eci[0],
        obs_eci[1] - sat_eci[1],
        obs_eci[2] - sat_eci[2],
    ];
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let na = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
    let nb = (b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt();
    (dot / (na * nb)).clamp(-1.0, 1.0).acos()
}

/// Observer position in TEME (km): WGS-84 geodetic to ECEF, rotated by -GMST
pub fn observer_position_eci(
    lat_deg: f64,
    lon_deg: f64,
    alt_km: f64,
    time: DateTime<Utc>,
) -> [f64; 3] {
    let lat = lat_deg.to_radians();
    let lon = lon_deg.to_radians();
    let n = WGS84_A_KM / (1.0 - WGS84_E2 * lat.sin() * lat.sin()).sqrt();
    let ecf = [
        (n + alt_km) * lat.cos() * lon.cos(),
        (n + alt_km) * lat.cos() * lon.sin(),
        (n * (1.0 - WGS84_E2) + alt_km) * lat.sin(),
    ];
    let gmst = calculate_local_sidereal_time(time, 0.0);
    // Inverse of eci_to_ecf: rotate by -GMST
    [
        ecf[0] * gmst.cos() - ecf[1] * gmst.sin(),
        ecf[0] * gmst.sin() + ecf[1] * gmst.cos(),
        ecf[2],
    ]
}

/// Highest satellite above the observer's horizon at `time`, evaluated in parallel.
///
/// Objects that could not be evaluated are listed in `skipped`. Errors with the first failure when
/// no object could be evaluated, and with `NotFound` when none of the evaluated ones is up.
pub fn find_overhead_satellite(
    satellites: &[Satellite],
    lat: f64,
    lon: f64,
    alt: f64,
    time: DateTime<Utc>,
) -> Result<OverheadResponse, AppError> {
    let elevations: Vec<Result<f64, AppError>> = satellites
        .par_iter()
        .map(|sat| calculate_look_angles(sat, lat, lon, alt, time).map(|look| look.elevation))
        .collect();

    let mut best: Option<(&Satellite, f64)> = None;
    let mut skipped_objects = Vec::new();
    let mut first_error = None;
    for (sat, elevation) in satellites.iter().zip(elevations) {
        match elevation {
            Ok(e) if e > best.map_or(0.0, |b| b.1) => best = Some((sat, e)),
            Ok(_) => {}
            Err(e) => {
                skipped_objects.push(skipped(sat, &e));
                first_error.get_or_insert(e);
            }
        }
    }
    // Nothing could be evaluated: that is a failure, not an empty sky.
    if let Some(e) = first_error {
        if skipped_objects.len() == satellites.len() {
            return Err(e);
        }
    }
    let (satellite, elevation) = best.map(|(sat, e)| (sat.clone(), e)).unzip();
    Ok(OverheadResponse {
        satellite,
        elevation,
        skipped: skipped_objects,
    })
}

/// Predicts the next pass of a satellite above an elevation threshold.
///
/// Samples elevation every 60 s, refines any elevation peak between samples with a
/// golden-section search (so passes shorter than one step are not skipped), then
/// bisects the threshold crossing (AOS) to 1 s. Assumes elevation is unimodal within
/// +/-60 s of a sampled local maximum, which holds for orbits with period >> 2 min.
pub fn find_next_visible_pass(
    satellite: &Satellite,
    lat: f64,
    lon: f64,
    alt: f64,
    start_time: DateTime<Utc>,
    elevation_threshold_deg: f64,
    search_duration_minutes: i64,
) -> Result<NextVisiblePassResponse, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    let elev = |t: DateTime<Utc>| -> Result<f64, AppError> {
        calculate_look_angles_from_ephemeris(&ephem, lat, lon, alt, t).map(|l| l.elevation)
    };
    let at =
        |t0: DateTime<Utc>, secs: f64| t0 + chrono::Duration::milliseconds((secs * 1000.0) as i64);

    // One step past the search end is evaluated, so check that it is representable.
    let search = chrono::Duration::try_minutes(search_duration_minutes.saturating_add(1))
        .ok_or_else(|| AppError::BadRequest("search duration is too long".to_string()))?;
    offset_time(start_time, search)?;

    let step = 60.0;
    let mut prev_t = start_time;
    let mut prev_e = elev(start_time)?;
    let mut aos_bracket = if prev_e >= elevation_threshold_deg {
        Some((start_time, start_time))
    } else {
        None
    };

    let mut k = 1;
    while aos_bracket.is_none() && k <= search_duration_minutes {
        let t = start_time + chrono::Duration::minutes(k);
        let e = elev(t)?;
        if e >= elevation_threshold_deg {
            aos_bracket = Some((prev_t, t));
        } else {
            // A short pass can rise above the threshold and set again between samples.
            let next_e = elev(t + chrono::Duration::minutes(1))?;
            if e >= prev_e && e >= next_e {
                let (mut lo, mut hi) = (-step, step);
                while hi - lo > 1.0 {
                    let m1 = hi - 0.618_033_988_75 * (hi - lo);
                    let m2 = lo + 0.618_033_988_75 * (hi - lo);
                    if elev(at(t, m1))? > elev(at(t, m2))? {
                        hi = m2
                    } else {
                        lo = m1
                    }
                }
                let peak_t = at(t, (lo + hi) / 2.0);
                if elev(peak_t)? >= elevation_threshold_deg {
                    aos_bracket = Some((prev_t.max(at(t, -step)), peak_t));
                }
            }
        }
        prev_t = t;
        prev_e = e;
        k += 1;
    }

    let (mut below, mut above) = aos_bracket.ok_or(AppError::NotFound)?;
    while (above - below).num_milliseconds() > 1000 {
        let mid = below + (above - below) / 2;
        if elev(mid)? >= elevation_threshold_deg {
            above = mid
        } else {
            below = mid
        }
    }

    let look = calculate_look_angles_from_ephemeris(&ephem, lat, lon, alt, above)?;
    Ok(NextVisiblePassResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        pass_time: above,
        elevation_deg: look.elevation,
        azimuth_deg: look.azimuth,
        range_km: look.range_km,
    })
}

/// Converts ECF position [X, Y, Z] in km to WGS-84 Geodetic Latitude (deg), Longitude (deg), and Altitude (km)
pub fn ecf_to_geodetic(ecf: [f64; 3]) -> (f64, f64, f64) {
    let a = 6378.137; // WGS-84 equatorial radius in km
    let f = 1.0 / 298.257223563;
    let b = a * (1.0 - f);
    let e2 = (a * a - b * b) / (a * a);
    let ep2 = (a * a - b * b) / (b * b);

    let x = ecf[0];
    let y = ecf[1];
    let z = ecf[2];
    let p = (x * x + y * y).sqrt();

    let lon = y.atan2(x).to_degrees();

    if p < 1e-6 {
        let lat = if z >= 0.0 { 90.0 } else { -90.0 };
        let alt_km = z.abs() - b;
        return (lat, lon, alt_km);
    }

    let theta = (z * a).atan2(p * b);
    let lat_rad = (z + ep2 * b * theta.sin().powi(3)).atan2(p - e2 * a * theta.cos().powi(3));
    let lat = lat_rad.to_degrees();

    let n = a / (1.0 - e2 * lat_rad.sin().powi(2)).sqrt();
    let alt_km = p / lat_rad.cos() - n;

    (lat, lon, alt_km)
}

/// Converts ECI velocity vector to ECF velocity vector accounting for Earth rotation
pub fn eci_to_ecf_velocity(eci_pos: [f64; 3], eci_vel: [f64; 3], lst_rad: f64) -> [f64; 3] {
    let omega_e = 7.2921151467e-5; // Earth rotation angular velocity in rad/s
    let vx_eff = eci_vel[0] + omega_e * eci_pos[1];
    let vy_eff = eci_vel[1] - omega_e * eci_pos[0];
    let vz_eff = eci_vel[2];

    let vx_ecf = vx_eff * lst_rad.cos() + vy_eff * lst_rad.sin();
    let vy_ecf = -vx_eff * lst_rad.sin() + vy_eff * lst_rad.cos();
    let vz_ecf = vz_eff;

    [vx_ecf, vy_ecf, vz_ecf]
}

const WGS84_A_KM: f64 = 6378.137;
const WGS84_B_KM: f64 = 6_356.752_314_2;
const WGS84_E2: f64 = 1.0 - (WGS84_B_KM * WGS84_B_KM) / (WGS84_A_KM * WGS84_A_KM);

/// WGS-84 geocentric radius (km) at a geocentric latitude in radians
pub fn earth_radius_at_geocentric_lat_km(phi_gc_rad: f64) -> f64 {
    let (s, c) = phi_gc_rad.sin_cos();
    WGS84_A_KM * WGS84_B_KM
        / (WGS84_B_KM * WGS84_B_KM * c * c + WGS84_A_KM * WGS84_A_KM * s * s).sqrt()
}

/// WGS-84 geocentric radius (km) at a geodetic latitude in degrees
pub fn local_earth_radius_km(lat_deg: f64) -> f64 {
    let phi_gc = ((1.0 - WGS84_E2) * lat_deg.to_radians().tan()).atan();
    earth_radius_at_geocentric_lat_km(phi_gc)
}

/// Perigee and apogee altitudes (km) above the WGS-84 ellipsoid for mean/osculating elements.
/// The apsides lie at geocentric latitudes +/- asin(sin i sin w), which share one ellipsoid radius.
pub fn apsis_altitudes_km(a_km: f64, ecc: f64, inc_deg: f64, argp_deg: f64) -> (f64, f64) {
    let phi_gc = (inc_deg.to_radians().sin() * argp_deg.to_radians().sin())
        .clamp(-1.0, 1.0)
        .asin();
    let re = earth_radius_at_geocentric_lat_km(phi_gc);
    (a_km * (1.0 - ecc) - re, a_km * (1.0 + ecc) - re)
}

/// Computes the sub-satellite footprint coverage circle radius on Earth in km,
/// using the local geocentric radius at the sub-satellite geodetic latitude.
/// Errors for a non-finite altitude or one below the ellipsoid, which has no footprint.
pub fn calculate_footprint_radius(alt_km: f64, lat_deg: f64) -> Result<f64, AppError> {
    let re = local_earth_radius_km(lat_deg);
    // NaN fails both comparisons
    if !(alt_km >= 0.0 && re > 0.0) || alt_km.is_infinite() {
        return Err(AppError::Sgp4Error(format!(
            "no footprint for altitude {alt_km} km at latitude {lat_deg}"
        )));
    }
    Ok(re * (re / (re + alt_km)).acos())
}

/// Closed ring of 37 points (36 distinct, 10 degrees apart) forming a sub-satellite ground
/// footprint circle on Earth, counter-clockwise as RFC 7946 requires of an exterior ring
pub fn generate_footprint_polygon_coords(
    lat_deg: f64,
    lon_deg: f64,
    radius_km: f64,
) -> Vec<Vec<[f64; 3]>> {
    let ang_dist = radius_km / local_earth_radius_km(lat_deg);
    let lat0 = lat_deg.to_radians();
    let lon0 = lon_deg.to_radians();

    let mut ring = Vec::with_capacity(37);
    for step in 0..=36 {
        // Decreasing azimuth: north, west, south, east
        let azimuth = (-(step as f64) * 10.0).to_radians();
        let lat_rad = (lat0.sin() * ang_dist.cos() + lat0.cos() * ang_dist.sin() * azimuth.cos())
            .clamp(-1.0, 1.0)
            .asin();
        let dlon = (azimuth.sin() * ang_dist.sin() * lat0.cos())
            .atan2(ang_dist.cos() - lat0.sin() * lat_rad.sin());
        let mut lon = (lon0 + dlon).to_degrees();

        if lon > 180.0 {
            lon -= 360.0;
        } else if lon < -180.0 {
            lon += 360.0;
        }
        let lat = lat_rad.to_degrees();

        ring.push([lon, lat, 0.0]);
    }

    vec![ring]
}

/// True when the footprint ring neither encloses a pole nor crosses the anti-meridian,
/// i.e. when a single unsplit GeoJSON Polygon ring represents it correctly.
pub fn footprint_ring_is_simple(lat_deg: f64, lon_deg: f64, radius_km: f64) -> bool {
    let ang_deg = (radius_km / local_earth_radius_km(lat_deg)).to_degrees();
    // Polar guard first: |phi0| + sigma >= 90 deg means the cap contains a pole, so the
    // longitude half-width division below is never evaluated.
    if lat_deg.abs() + ang_deg >= 90.0 {
        return false;
    }
    // Max longitude half-width of a spherical cap: asin(sin(r) / cos(lat))
    let half_width = (ang_deg.to_radians().sin() / lat_deg.to_radians().cos())
        .min(1.0)
        .asin()
        .to_degrees();
    lon_deg - half_width > -180.0 && lon_deg + half_width < 180.0
}

/// Splits continuous coordinates across the ±180° Anti-Meridian line to prevent rendering streaks
pub fn build_anti_meridian_geojson_geometry(points: &[[f64; 3]]) -> GeoJsonGeometry {
    if points.is_empty() {
        return GeoJsonGeometry {
            r#type: "LineString".to_string(),
            coordinates: serde_json::json!([]),
        };
    }

    let mut segments: Vec<Vec<[f64; 3]>> = Vec::new();
    let mut current_segment: Vec<[f64; 3]> = Vec::new();

    for pt in points {
        if let Some(last_pt) = current_segment.last() {
            let lon_diff = (pt[0] - last_pt[0]).abs();
            if lon_diff > 180.0 && !current_segment.is_empty() {
                segments.push(current_segment);
                current_segment = Vec::new();
            }
        }
        current_segment.push(*pt);
    }
    if !current_segment.is_empty() {
        segments.push(current_segment);
    }

    if segments.len() == 1 {
        GeoJsonGeometry {
            r#type: "LineString".to_string(),
            coordinates: serde_json::json!(segments[0]),
        }
    } else {
        GeoJsonGeometry {
            r#type: "MultiLineString".to_string(),
            coordinates: serde_json::json!(segments),
        }
    }
}

/// Generates a full orbital 3D ground track trajectory, GeoJSON Anti-Meridian line, Footprint Polygon, and CZML
pub fn generate_ground_track(
    satellite: &Satellite,
    start_time: DateTime<Utc>,
    duration_minutes: usize,
    step_seconds: usize,
    include_geojson: bool,
    include_czml: bool,
    cancel: &CancellationToken,
) -> Result<GroundTrackResponse, AppError> {
    let eph = Ephemeris::from_satellite(satellite)?;
    let mean_motion_revs_day = eph.mean_motion_revs_day;
    if !(mean_motion_revs_day > 0.0 && mean_motion_revs_day.is_finite()) {
        return Err(AppError::Sgp4Error(format!(
            "no orbital period for a mean motion of {mean_motion_revs_day} rev/day"
        )));
    }
    let orbital_period_minutes = 1440.0 / mean_motion_revs_day;

    if include_czml {
        czml::check_step(step_seconds)?;
    }
    let Samples {
        points: trajectory,
        dropped: dropped_samples,
    } = eph.range(start_time, duration_minutes * 60, step_seconds, cancel)?;
    // RFC 7946: the third coordinate is height in metres above the WGS-84 ellipsoid
    let geojson_coords: Vec<[f64; 3]> = if include_geojson {
        trajectory
            .iter()
            .map(|p| [p.lon, p.lat, p.alt_km * 1000.0])
            .collect()
    } else {
        Vec::new()
    };

    // Footprint is instantaneous: evaluated at the first trajectory point.
    let first_pt = trajectory
        .first()
        .ok_or_else(|| AppError::Sgp4Error("no trajectory point could be computed".to_string()))?;
    let footprint_radius_km = calculate_footprint_radius(first_pt.alt_km, first_pt.lat)?;

    let (geojson, footprint_polygon) = if include_geojson {
        let geometry = build_anti_meridian_geojson_geometry(&geojson_coords);
        let feature = GeoJsonFeature {
            r#type: "Feature".to_string(),
            geometry,
            properties: serde_json::json!({
                "satelliteId": satellite.id,
                "satelliteName": satellite.name,
                "periodMinutes": orbital_period_minutes,
                "footprintRadiusKm": footprint_radius_km,
            }),
        };

        let footprint_poly =
            if footprint_ring_is_simple(first_pt.lat, first_pt.lon, footprint_radius_km) {
                let poly_ring = generate_footprint_polygon_coords(
                    first_pt.lat,
                    first_pt.lon,
                    footprint_radius_km,
                );
                Some(GeoJsonFeature {
                    r#type: "Feature".to_string(),
                    geometry: GeoJsonGeometry {
                        r#type: "Polygon".to_string(),
                        coordinates: serde_json::json!(poly_ring),
                    },
                    properties: serde_json::json!({
                        "satelliteId": satellite.id,
                        "satelliteName": satellite.name,
                        "footprintRadiusKm": footprint_radius_km,
                        "centerLat": first_pt.lat,
                        "centerLon": first_pt.lon,
                    }),
                })
            } else {
                None
            };

        (Some(feature), footprint_poly)
    } else {
        (None, None)
    };

    let czml = if include_czml {
        Some(czml::trajectory_document(
            satellite.id,
            &satellite.name,
            &trajectory,
        ))
    } else {
        None
    };

    Ok(GroundTrackResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        orbital_period_minutes,
        footprint_radius_km,
        duration_minutes,
        step_seconds,
        trajectory,
        dropped_samples,
        geojson,
        footprint_polygon,
        czml,
    })
}

/// Mean obliquity of the ecliptic (spec 4.1) at `d` days TT from J2000.0, in radians
pub fn mean_obliquity_rad(d_tt: f64) -> f64 {
    (23.439 - 0.00000036 * d_tt).to_radians()
}

/// Computes low-precision Sun ECI position vector [x, y, z] in km
pub fn calculate_sun_position_eci(time: DateTime<Utc>) -> [f64; 3] {
    let d = julian_date_tt(time) - 2451545.0;

    let l_deg = (280.459 + 0.98564736 * d) % 360.0;
    let g_deg = ((357.529 + 0.98560028 * d) % 360.0).to_radians();

    let lambda_deg = l_deg + 1.915 * g_deg.sin() + 0.020 * (2.0 * g_deg).sin();
    let lambda_rad = lambda_deg.to_radians();

    let eps_rad = mean_obliquity_rad(d);

    let r_au = 1.00014 - 0.01671 * g_deg.cos() - 0.00014 * (2.0 * g_deg).cos();
    let r_km = r_au * 149_597_870.7;

    let x = r_km * lambda_rad.cos();
    let y = r_km * eps_rad.cos() * lambda_rad.sin();
    let z = r_km * eps_rad.sin() * lambda_rad.sin();

    [x, y, z]
}

/// Determines solar lighting state (Umbra, Penumbra, FullSunlight) of a position in ECI at given time.
/// Errors for a position that is not finite or is inside the Earth.
pub fn get_satellite_lighting_state(
    sat_eci: [f64; 3],
    time: DateTime<Utc>,
) -> Result<LightingState, AppError> {
    let sun_eci = calculate_sun_position_eci(time);
    let rs_km = 696_340.0;

    let r_sat_mag = dot(sat_eci, sat_eci).sqrt();
    // Oblate Earth: local radius at the satellite's geocentric latitude
    let re_km = earth_radius_at_geocentric_lat_km(sat_eci[2].atan2(sat_eci[0].hypot(sat_eci[1])));
    // A metre of slack for frame round trips of a position on the surface
    if !r_sat_mag.is_finite() || r_sat_mag < re_km - 1e-3 {
        return Err(AppError::Sgp4Error(format!(
            "no lighting state for a position {r_sat_mag} km from the Earth's centre"
        )));
    }
    let d_vec = sub(sun_eci, sat_eci);
    let d_mag = dot(d_vec, d_vec).sqrt();

    let theta_e = (re_km / r_sat_mag).min(1.0).asin();
    let theta_s = (rs_km / d_mag).min(1.0).asin();
    let theta = (-dot(sat_eci, d_vec) / (r_sat_mag * d_mag))
        .clamp(-1.0, 1.0)
        .acos();

    Ok(if theta < theta_e - theta_s {
        LightingState::Umbra
    } else if theta < theta_e + theta_s {
        LightingState::Penumbra
    } else {
        LightingState::FullSunlight
    })
}

/// Optical geometry of a satellite and an observer at one instant.
struct OpticalState {
    lighting: LightingState,
    sun_elevation_deg: f64,
    look: LookAngles,
    sat_eci: [f64; 3],
}

impl OpticalState {
    fn at(
        ephem: &Ephemeris,
        lat: f64,
        lon: f64,
        alt_km: f64,
        time: DateTime<Utc>,
    ) -> Result<Self, AppError> {
        let sat_eci = ephem.propagate(time)?.position;
        let gmst = calculate_local_sidereal_time(time, 0.0);
        let sun_ecf = eci_to_ecf(calculate_sun_position_eci(time), gmst);
        Ok(Self {
            lighting: get_satellite_lighting_state(sat_eci, time)?,
            sun_elevation_deg: ecf_to_look_angles(lat, lon, alt_km, sun_ecf)?.elevation,
            look: ecf_to_look_angles(lat, lon, alt_km, eci_to_ecf(sat_eci, gmst))?,
            sat_eci,
        })
    }

    /// Lit satellite above the horizon of an observer in nautical twilight or darker.
    fn is_observable(&self) -> bool {
        self.lighting != LightingState::Umbra
            && self.sun_elevation_deg <= -6.0
            && self.look.elevation > 0.0
    }
}

/// Computes solar shadow geometry and observer twilight state
pub fn calculate_illumination(
    satellite: &Satellite,
    lat: f64,
    lon: f64,
    alt: f64,
    time: DateTime<Utc>,
) -> Result<IlluminationResponse, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    let state = OpticalState::at(&ephem, lat, lon, alt / 1000.0, time)?;
    let is_visibly_observable = state.is_observable();
    let observer_sun_elevation_deg = state.sun_elevation_deg;

    let observer_twilight_state = if observer_sun_elevation_deg > 0.0 {
        ObserverTwilightState::Daylight
    } else if observer_sun_elevation_deg >= -6.0 {
        ObserverTwilightState::CivilTwilight
    } else if observer_sun_elevation_deg >= -12.0 {
        ObserverTwilightState::NauticalTwilight
    } else if observer_sun_elevation_deg >= -18.0 {
        ObserverTwilightState::AstronomicalTwilight
    } else {
        ObserverTwilightState::Night
    };

    Ok(IlluminationResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        lighting_state: state.lighting,
        observer_twilight_state,
        observer_sun_elevation_deg,
        is_visibly_observable,
    })
}

/// Highest instant of the pass `[aos, los]` at which the satellite is optically observable, with
/// its visual magnitude there. The peak is tried first, then a grid of at most 10 s (coarser only
/// for passes over 4 h). `None` when no sampled instant is observable.
pub(crate) fn best_visible_instant(
    ephem: &Ephemeris,
    lat: f64,
    lon: f64,
    alt_km: f64,
    aos: DateTime<Utc>,
    peak: DateTime<Utc>,
    los: DateTime<Utc>,
) -> Result<Option<(DateTime<Utc>, f64)>, AppError> {
    let span_ms = (los - aos).num_milliseconds().max(0);
    let steps = (span_ms as u64).div_ceil(10_000).clamp(1, 1440) as i64;
    let grid = (0..=steps).map(|i| aos + chrono::Duration::milliseconds(span_ms * i / steps));

    let mut best: Option<(DateTime<Utc>, OpticalState)> = None;
    for t in std::iter::once(peak).chain(grid) {
        let state = OpticalState::at(ephem, lat, lon, alt_km, t)?;
        if state.is_observable()
            && best
                .as_ref()
                .is_none_or(|(_, b)| state.look.elevation > b.look.elevation)
        {
            best = Some((t, state));
            if t == peak {
                break;
            }
        }
    }
    Ok(best.map(|(t, state)| {
        let gamma = phase_angle_rad(
            state.sat_eci,
            observer_position_eci(lat, lon, alt_km, t),
            calculate_sun_position_eci(t),
        );
        (t, visual_magnitude(state.look.range_km, gamma))
    }))
}

/// Start and end of a contact interval.
type Window = (DateTime<Utc>, DateTime<Utc>);

/// Spacing of the grid on which contact windows are searched.
const WINDOW_STEP_MIN: i64 = 1;

/// Instant in `[lo, hi]` that maximises `f`, by golden-section search to 10 ms. Assumes a single
/// maximum in the interval.
pub(crate) fn refine_max(
    f: impl Fn(DateTime<Utc>) -> Result<f64, AppError>,
    mut lo: DateTime<Utc>,
    mut hi: DateTime<Utc>,
) -> Result<DateTime<Utc>, AppError> {
    while (hi - lo).num_milliseconds() > 10 {
        let span_ms = (hi - lo).num_milliseconds() as f64;
        let d = chrono::Duration::milliseconds((0.618_033_988_75 * span_ms) as i64);
        let (m1, m2) = (hi - d, lo + d);
        if f(m1)? > f(m2)? {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    Ok(lo + (hi - lo) / 2)
}

/// Instant in `[lo, hi]` that maximises `f`: best of a grid of `step`, then `refine_max` around it.
pub(crate) fn grid_max(
    f: impl Fn(DateTime<Utc>) -> Result<f64, AppError>,
    lo: DateTime<Utc>,
    hi: DateTime<Utc>,
    step: chrono::Duration,
) -> Result<DateTime<Utc>, AppError> {
    let mut best = (lo, f(lo)?);
    let mut t = lo;
    while t < hi {
        t = (t + step).min(hi);
        let v = f(t)?;
        if v > best.1 {
            best = (t, v);
        }
    }
    refine_max(f, (best.0 - step).max(lo), (best.0 + step).min(hi))
}

/// Intervals of `[start, start + minutes]` in which `margin >= 0`, edges bisected to 100 ms.
///
/// `margin` is evaluated every minute. Where a negative sample is a local maximum the peak between
/// its neighbours is refined, so a window shorter than the grid is found as long as the margin has
/// one maximum there. A gap shorter than the grid inside a window is not detected.
pub(crate) fn find_windows(
    margin: impl Fn(DateTime<Utc>) -> Result<f64, AppError>,
    start: DateTime<Utc>,
    minutes: i64,
    cancel: &CancellationToken,
) -> Result<Vec<Window>, AppError> {
    let end = offset_time(start, chrono::Duration::minutes(minutes))?;
    let margin = |t| {
        margin(t).and_then(|m| {
            if m.is_finite() {
                Ok(m)
            } else {
                Err(AppError::BadRequest(
                    "observer location and limits must be finite numbers".to_string(),
                ))
            }
        })
    };
    let at = |k: usize| start + chrono::Duration::minutes(k as i64 * WINDOW_STEP_MIN);
    // Edge between an instant outside the window and one inside; returns the inside end
    let edge = |mut outside: DateTime<Utc>, mut inside: DateTime<Utc>| {
        while (inside - outside).num_milliseconds().abs() > 100 {
            let mid = outside + (inside - outside) / 2;
            if margin(mid)? >= 0.0 {
                inside = mid;
            } else {
                outside = mid;
            }
        }
        Ok::<_, AppError>(inside)
    };

    let last = (minutes / WINDOW_STEP_MIN) as usize;
    let mut m = Vec::with_capacity(last + 1);
    for k in 0..=last {
        if cancel.is_cancelled() {
            return Err(crate::services::ephemeris::cancelled());
        }
        m.push(margin(at(k))?);
    }

    let mut windows = Vec::new();
    let mut k = 0;
    while k <= last {
        if m[k] >= 0.0 {
            let first = k;
            while k < last && m[k + 1] >= 0.0 {
                k += 1;
            }
            let from = if first == 0 {
                start
            } else {
                edge(at(first - 1), at(first))?
            };
            let to = if k == last {
                end
            } else {
                edge(at(k + 1), at(k))?
            };
            if to > from {
                windows.push((from, to));
            }
        } else {
            let rises = k == 0 || (m[k - 1] < 0.0 && m[k - 1] <= m[k]);
            let falls = k == last || (m[k + 1] < 0.0 && m[k + 1] < m[k]);
            if rises && falls {
                let (lo, hi) = (at(k.saturating_sub(1)), at((k + 1).min(last)));
                let peak = refine_max(margin, lo, hi)?;
                if margin(peak)? >= 0.0 {
                    windows.push((edge(lo, peak)?, edge(hi, peak)?));
                }
            }
        }
        k += 1;
    }
    Ok(windows)
}

/// Foster 2D collision probability for a Gaussian encounter-plane covariance given by its
/// principal axes. Integrates the density over the hard-body disk with the erf reduction of
/// spec 10.5 (substitution u1 = R sin(t) removes the endpoint singularity; Simpson in t).
/// All lengths in metres; (m1, m2) is the miss vector in the principal-axis frame.
pub fn foster_pc_principal_axes(r_hbr: f64, sigma_1: f64, sigma_2: f64, m1: f64, m2: f64) -> f64 {
    foster_pc_with_steps(r_hbr, sigma_1, sigma_2, m1, m2, 1000)
}

/// `foster_pc_principal_axes` with `steps` (even) Simpson panels between breakpoints. The
/// breakpoints follow the integrand's own length scales, so a covariance much thinner than the
/// disk is resolved instead of falling between fixed nodes.
fn foster_pc_with_steps(r: f64, sigma_1: f64, sigma_2: f64, m1: f64, m2: f64, steps: usize) -> f64 {
    let s2 = sigma_2 * std::f64::consts::SQRT_2;
    let m2 = m2.abs();
    let integrand = |t: f64| {
        let (sin_t, cos_t) = t.sin_cos();
        let u1 = r * sin_t;
        let w = r * cos_t;
        let g = (-(u1 - m1).powi(2) / (2.0 * sigma_1 * sigma_1)).exp()
            / (sigma_1 * (2.0 * std::f64::consts::PI).sqrt());
        // 0.5 [erf((w - m2)/s2) - erf((-w - m2)/s2)], rewritten with erfc to avoid cancellation
        let band = 0.5 * (libm::erfc((m2 - w) / s2) - libm::erfc((m2 + w) / s2));
        g * band * r * cos_t
    };

    // Along axis 1 the density is negligible 10 sigma from its largest value on the disk.
    let centre = m1.clamp(-r, r);
    let (lo, hi) = (
        (centre - 10.0 * sigma_1).max(-r),
        (centre + 10.0 * sigma_1).min(r),
    );
    let mut cuts = vec![lo, centre, hi];
    // Along axis 2 the band switches on where the chord half-width w passes |m2|.
    for k in [-8.0, 0.0, 8.0] {
        let w = m2 + k * sigma_2;
        if w > 0.0 && w < r {
            let u = (r * r - w * w).sqrt();
            cuts.extend([-u, u]);
        }
    }
    cuts.retain(|u| (lo..=hi).contains(u));
    cuts.sort_by(f64::total_cmp);

    let total: f64 = cuts
        .windows(2)
        .map(|c| {
            let (a, b) = ((c[0] / r).asin(), (c[1] / r).asin());
            let h = (b - a) / steps as f64;
            let inner: f64 = (1..steps)
                .map(|k| if k % 2 == 1 { 4.0 } else { 2.0 } * integrand(a + k as f64 * h))
                .sum();
            (integrand(a) + integrand(b) + inner) * h / 3.0
        })
        .sum();
    total.min(1.0)
}

/// Largest Pc over every scaling k of the covariance (sigma -> k sigma), with the k that gives it
/// (spec 10.6). A miss inside the hard-body disk tends to certain collision as k -> 0.
fn max_pc_over_covariance_scale(
    r: f64,
    sigma_1: f64,
    sigma_2: f64,
    m1: f64,
    m2: f64,
) -> (f64, f64) {
    if m1.hypot(m2) <= r {
        return (0.0, 1.0);
    }
    let pc = |ln_k: f64, steps| {
        let k = ln_k.exp();
        foster_pc_with_steps(r, k * sigma_1, k * sigma_2, m1, m2, steps)
    };
    // Constant-density optimum k^2 = (m1^2/s1^2 + m2^2/s2^2)/2; a finite disk only shifts it.
    let k0 = ((m1 / sigma_1).hypot(m2 / sigma_2) / std::f64::consts::SQRT_2).ln();
    const GRID: f64 = 0.25;
    let best = (-32..=32)
        .map(|i| k0 + f64::from(i) * GRID)
        .max_by(|a, b| pc(*a, 64).total_cmp(&pc(*b, 64)))
        .unwrap_or(k0);
    let (mut lo, mut hi) = (best - GRID, best + GRID);
    while hi - lo > 1e-4 {
        let third = (hi - lo) / 3.0;
        if pc(lo + third, 64) < pc(hi - third, 64) {
            lo += third;
        } else {
            hi -= third;
        }
    }
    let ln_k = (lo + hi) / 2.0;
    (ln_k.exp(), pc(ln_k, 1000))
}

/// Longest half-crossing time 3 sigma_max / v_rel (s) for which relative motion counts as linear.
/// Differential gravity bends the path by about 1.5 (n t)^2 of the separation, 1 % at 75 s in LEO.
const MAX_LINEAR_ENCOUNTER_S: f64 = 75.0;

/// Computes Foster 2D encounter-plane collision probability (Pc) from principal-axis
/// 1-sigma uncertainties (sigma_1_m, sigma_2_m) of the combined encounter-plane covariance.
/// `miss_angle_deg` is the angle of the miss vector from the sigma_1 axis.
/// The covariance is never circularized (spec 10.5). Inputs that are non-finite, or not positive
/// where they must be, are errors; a diluted or slow encounter is never labelled as safe.
pub fn calculate_foster_collision_probability(
    miss_distance_km: f64,
    relative_velocity_kms: f64,
    hard_body_radius_m: f64,
    sigma_1_m: f64,
    sigma_2_m: f64,
    miss_angle_deg: f64,
) -> Result<CollisionProbabilityResponse, AppError> {
    if !(miss_distance_km.is_finite() && miss_distance_km >= 0.0) {
        return Err(AppError::BadRequest(
            "miss distance must be a finite number >= 0".into(),
        ));
    }
    if !miss_angle_deg.is_finite() {
        return Err(AppError::BadRequest("miss angle must be finite".into()));
    }
    for (name, v) in [
        ("relative velocity", relative_velocity_kms),
        ("hard-body radius", hard_body_radius_m),
        ("sigma 1", sigma_1_m),
        ("sigma 2", sigma_2_m),
    ] {
        if !(v.is_finite() && v > 0.0) {
            return Err(AppError::BadRequest(format!(
                "{name} must be a positive finite number"
            )));
        }
    }

    let d_m = miss_distance_km * 1000.0;
    let alpha = miss_angle_deg.to_radians();
    let (m1, m2) = (d_m * alpha.cos(), d_m * alpha.sin());
    let pc = foster_pc_principal_axes(hard_body_radius_m, sigma_1_m, sigma_2_m, m1, m2);
    let (k_max, max_pc) =
        max_pc_over_covariance_scale(hard_body_radius_m, sigma_1_m, sigma_2_m, m1, m2);
    if !(pc.is_finite() && max_pc.is_finite()) {
        return Err(AppError::BadRequest(
            "collision probability is not computable for these inputs".into(),
        ));
    }
    // Diluted: a better-known (smaller) covariance would give a higher probability.
    let is_diluted = k_max < 1.0 && max_pc > pc * (1.0 + 1e-6);
    let short_encounter_valid =
        3.0 * sigma_1_m.max(sigma_2_m) / 1000.0 / relative_velocity_kms <= MAX_LINEAR_ENCOUNTER_S;

    let (risk_category, recommendation) = if pc >= 1e-4 {
        (
            "Critical (Pc >= 1e-4)".to_string(),
            "Immediate collision avoidance maneuver (CAM) planning recommended.".to_string(),
        )
    } else if !short_encounter_valid {
        (
            "Indeterminate (slow encounter)".to_string(),
            "Relative velocity is too low for the short-encounter model; this Pc does not bound the risk. Use a long-encounter method.".to_string(),
        )
    } else if is_diluted {
        (
            "Indeterminate (diluted covariance)".to_string(),
            format!(
                "Pc is low because the uncertainty is large, not because the miss is safe; it could reach {max_pc:.1e} with better tracking. Obtain more tracking data."
            ),
        )
    } else if pc >= 1e-5 {
        (
            "Elevated (1e-5 <= Pc < 1e-4)".to_string(),
            "Elevated conjunction risk; monitor tracking updates closely.".to_string(),
        )
    } else if pc >= 1e-7 {
        (
            "Low (1e-7 <= Pc < 1e-5)".to_string(),
            "Conjunction watch active; routine tracking monitoring.".to_string(),
        )
    } else {
        (
            "Negligible (Pc < 1e-7)".to_string(),
            "Collision probability negligible; no maneuver action required.".to_string(),
        )
    };

    Ok(CollisionProbabilityResponse {
        miss_distance_km,
        relative_velocity_kms,
        hard_body_radius_m,
        sigma_1_m,
        sigma_2_m,
        miss_angle_deg,
        collision_probability: pc,
        is_diluted,
        max_collision_probability: is_diluted.then_some(max_pc),
        short_encounter_valid,
        risk_category,
        recommendation,
    })
}

pub(crate) fn skipped(satellite: &Satellite, reason: &AppError) -> SkippedObject {
    SkippedObject {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        reason: reason.to_string(),
    }
}

/// True when both records carry the same NORAD catalogue number: one object, not a pair.
pub fn is_same_catalogue_object(a: &Satellite, b: &Satellite) -> bool {
    a.id == b.id || norad_id(a).is_some_and(|id| norad_id(b) == Some(id))
}

fn norad_id(s: &Satellite) -> Option<String> {
    normalize_tle_line(&s.tle.line_one, '1')
        .get(2..7)
        .map(str::to_owned)
}

/// Screening grid spacing (s). Separation minima are found from range-rate sign changes between
/// grid points, so only two minima closer together than this could be merged.
const SCREEN_STEP_S: i64 = 60;
/// Grid points per block. Blocks bound memory for large catalogues and keep the shells tight.
const SCREEN_BLOCK: i64 = 120;
/// Upper bound on closing speed (km/s) between two Earth-bound objects: twice the surface
/// escape speed of 11.2 km/s.
const MAX_CLOSING_KMS: f64 = 22.4;
/// Furthest (km) a radius can lie outside the range of its 60 s samples, for two objects:
/// 2 * (1/2) g (30 s)^2 = 8.8 km.
const SHELL_PAD_KM: f64 = 9.0;

/// TEME position (km) and velocity (km/s).
type State = ([f64; 3], [f64; 3]);

/// Instant with the relative geometry there, as returned by `relative`.
type Approach = (DateTime<Utc>, (f64, f64, f64));

/// Separation (km), relative speed (km/s) and dr . dv (km^2/s; negative while closing).
fn relative(a: &State, b: &State) -> (f64, f64, f64) {
    let dr = sub(a.0, b.0);
    let dv = sub(a.1, b.1);
    (dot(dr, dr).sqrt(), dot(dv, dv).sqrt(), dot(dr, dv))
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Closest approach inside `[t, t + span_s]`, given closing at the start and opening at the end.
/// Newton on dr . dv = 0 with derivative |dv|^2, i.e. t* = t - (dr . dv) / |dv|^2, kept inside
/// the sign-change bracket; every fourth step bisects so slow drifts converge too.
/// Returns the time, separation (km) and relative speed (km/s).
fn refine_tca(
    a: &Ephemeris,
    b: &Ephemeris,
    t: DateTime<Utc>,
    span_s: f64,
) -> Result<(DateTime<Utc>, f64, f64), AppError> {
    let at = |x: f64| -> Result<Approach, AppError> {
        let ti = offset_secs(t, x)?;
        let (pa, pb) = (a.propagate(ti)?, b.propagate(ti)?);
        Ok((
            ti,
            relative(&(pa.position, pa.velocity), &(pb.position, pb.velocity)),
        ))
    };
    let (mut lo, mut hi) = (0.0, span_s);
    let mut x = span_s / 2.0;
    for i in 1..=80 {
        let (_, (_, v, f)) = at(x)?;
        if f < 0.0 {
            lo = x;
        } else {
            hi = x;
        }
        let newton = x - f / (v * v);
        let next = if i % 4 != 0 && newton > lo && newton < hi {
            newton
        } else {
            (lo + hi) / 2.0
        };
        let moved = (next - x).abs();
        x = next;
        if moved < 1e-6 {
            break;
        }
    }
    let (ti, (d, v, _)) = at(x)?;
    Ok((ti, d, v))
}

/// All-pairs conjunction screening (spec 10.1), parallel over satellites and pairs.
///
/// Reports every local separation minimum within `max_distance_km`. Pairs whose radial shells
/// stay further apart than the threshold are skipped. Objects that cannot be parsed or propagated
/// are listed in `skipped`, instants that failed are counted in `dropped_samples`, and either
/// makes `is_complete` false: an empty result is then not evidence of safety.
pub fn find_conjunctions(
    satellites: &[Satellite],
    start_time: DateTime<Utc>,
    max_distance_km: f64,
    duration_hours: i64,
) -> Result<ConjunctionSearchResponse, AppError> {
    if !(max_distance_km.is_finite() && max_distance_km > 0.0) {
        return Err(AppError::BadRequest(
            "max distance must be a positive finite number".into(),
        ));
    }
    let duration_hrs = duration_hours.clamp(1, 72);
    let last_step = duration_hrs * 3600 / SCREEN_STEP_S;
    let step_time = |k: i64| offset_time(start_time, chrono::Duration::seconds(k * SCREEN_STEP_S));
    step_time(last_step)?;

    let mut skipped_objects = Vec::new();
    let mut objects = Vec::new();
    for sat in satellites {
        match Ephemeris::from_satellite(sat) {
            Ok(eph) => objects.push((sat, norad_id(sat), eph)),
            Err(e) => skipped_objects.push(skipped(sat, &e)),
        }
    }

    // Failed instants and the first failure, per object.
    let mut failures: Vec<(usize, Option<AppError>)> = objects.iter().map(|_| (0, None)).collect();
    let mut dropped_samples = 0;
    let mut results = Vec::new();

    for first in (0..=last_step).step_by(SCREEN_BLOCK as usize) {
        let last = (first + SCREEN_BLOCK - 1).min(last_step);
        // One extra point on each side, so that a minimum is judged against its neighbours.
        let times = (first - 1..=last + 1)
            .map(|k| {
                (0..=last_step)
                    .contains(&k)
                    .then(|| step_time(k))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let owned = 1..times.len() - 1;

        let blocks: Vec<_> = objects
            .par_iter()
            .map(|(_, _, eph)| {
                let (mut failed, mut error) = (0, None);
                let (mut r_min, mut r_max) = (f64::INFINITY, 0.0_f64);
                let states: Vec<Option<State>> = times
                    .iter()
                    .enumerate()
                    .map(|(i, t)| match eph.propagate((*t)?) {
                        Ok(p) => {
                            let r = dot(p.position, p.position).sqrt();
                            (r_min, r_max) = (r_min.min(r), r_max.max(r));
                            Some((p.position, p.velocity))
                        }
                        Err(e) => {
                            failed += usize::from(owned.contains(&i));
                            error.get_or_insert(e);
                            None
                        }
                    })
                    .collect();
                (states, r_min, r_max, failed, error)
            })
            .collect();

        let found: Vec<(Vec<ConjunctionMatch>, usize)> = (0..objects.len())
            .into_par_iter()
            .map(|i| {
                let (mut matches, mut failed) = (Vec::new(), 0);
                let (sat_a, norad_a, eph_a) = &objects[i];
                let (states_a, a_min, a_max, ..) = &blocks[i];
                for j in i + 1..objects.len() {
                    let (sat_b, norad_b, eph_b) = &objects[j];
                    let (states_b, b_min, b_max, ..) = &blocks[j];
                    if sat_a.id == sat_b.id || (norad_a.is_some() && norad_a == norad_b) {
                        continue;
                    }
                    // |r_a - r_b| never exceeds the separation, so disjoint shells cannot meet.
                    if (a_min - b_max).max(b_min - a_max) > max_distance_km + SHELL_PAD_KM {
                        continue;
                    }
                    let pair = |k: usize| Some(relative(&states_a[k]?, &states_b[k]?));
                    let mut push = |(t, d, v): (DateTime<Utc>, f64, f64)| {
                        if d <= max_distance_km {
                            matches.push(ConjunctionMatch {
                                satellite_a: SatelliteSummary {
                                    id: sat_a.id,
                                    name: sat_a.name.clone(),
                                },
                                satellite_b: SatelliteSummary {
                                    id: sat_b.id,
                                    name: sat_b.name.clone(),
                                },
                                closest_approach_time: t,
                                min_distance_km: d,
                                relative_velocity_kms: v,
                                // TLEs carry no covariance, so no Pc is reported here.
                                collision_probability: None,
                                risk_category: None,
                            });
                        }
                    };
                    let mut k = owned.start;
                    while k < owned.end {
                        let (Some(t), Some((d, v, f))) = (times[k], pair(k)) else {
                            k += 1;
                            continue;
                        };
                        // Steps in which this pair cannot close to the threshold.
                        let idle = (d - max_distance_km) / (MAX_CLOSING_KMS * SCREEN_STEP_S as f64);
                        if idle > 1.0 {
                            k += idle as usize;
                            continue;
                        }
                        if f < 0.0 {
                            match pair(k + 1) {
                                Some((_, _, f_next)) if f_next >= 0.0 => {
                                    match refine_tca(eph_a, eph_b, t, SCREEN_STEP_S as f64) {
                                        Ok(m) => push(m),
                                        Err(_) => failed += 1,
                                    }
                                }
                                Some(_) => {}
                                // Still closing at the end of the screened interval.
                                None => push((t, d, v)),
                            }
                        } else if pair(k - 1).is_none() {
                            // Already opening at its start.
                            push((t, d, v));
                        }
                        k += 1;
                    }
                }
                (matches, failed)
            })
            .collect();

        for (matches, failed) in found {
            results.extend(matches);
            dropped_samples += failed;
        }
        for (total, (.., failed, error)) in failures.iter_mut().zip(blocks) {
            total.0 += failed;
            if total.1.is_none() {
                total.1 = error;
            }
        }
    }

    for ((sat, ..), (failed, error)) in objects.iter().zip(failures) {
        match error {
            Some(e) if failed as i64 == last_step + 1 => skipped_objects.push(skipped(sat, &e)),
            _ => dropped_samples += failed,
        }
    }

    results.sort_by(|a, b| {
        a.min_distance_km
            .total_cmp(&b.min_distance_km)
            .then(a.closest_approach_time.cmp(&b.closest_approach_time))
    });
    Ok(ConjunctionSearchResponse {
        search_duration_hours: duration_hrs,
        max_distance_km,
        conjunctions_found: results.len(),
        results,
        is_complete: skipped_objects.is_empty() && dropped_samples == 0,
        skipped: skipped_objects,
        dropped_samples,
    })
}

/// Relativistic received frequency (spec 8.2): time dilation of transmitter and receiver in the
/// inertial frame, line-of-sight term and gravitational blue shift. Speeds are inertial (ECI)
/// speeds in km/s, radii in km.
pub fn relativistic_received_freq_hz(
    f0_hz: f64,
    range_rate_kms: f64,
    sat_speed_eci_kms: f64,
    obs_speed_eci_kms: f64,
    r_obs_km: f64,
    r_sat_km: f64,
) -> f64 {
    const C_KMS: f64 = 299_792.458;
    const MU_KM3_S2: f64 = 398_600.441_8;
    let beta_sat = sat_speed_eci_kms / C_KMS;
    let beta_obs = obs_speed_eci_kms / C_KMS;
    let grav = MU_KM3_S2 / (C_KMS * C_KMS) * (1.0 / r_obs_km - 1.0 / r_sat_km);
    f0_hz * ((1.0 - beta_sat * beta_sat) / (1.0 - beta_obs * beta_obs)).sqrt()
        / (1.0 + range_rate_kms / C_KMS)
        * (1.0 + grav)
}

/// Computes range rate (km/s) and real-time RF Doppler frequency shift (Hz) for a ground observer
pub fn calculate_doppler_shift(
    satellite: &Satellite,
    center_freq_hz: f64,
    lat: f64,
    lon: f64,
    alt_km: f64,
    time: DateTime<Utc>,
    relativistic: bool,
) -> Result<DopplerResponse, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    let prediction = ephem.propagate(time)?;

    let lst = calculate_local_sidereal_time(time, 0.0);
    let sat_ecf = eci_to_ecf(prediction.position, lst);
    let sat_vel_ecf = eci_to_ecf_velocity(prediction.position, prediction.velocity, lst);

    let lat_rad = lat.to_radians();
    let lon_rad = lon.to_radians();

    let re = 6378.137; // WGS84 Equatorial radius (km)
    let f = 1.0 / 298.257223563;
    let c_flat = 1.0 / (1.0 - (2.0 * f - f * f) * lat_rad.sin() * lat_rad.sin()).sqrt();

    let obs_x = (re * c_flat + alt_km) * lat_rad.cos() * lon_rad.cos();
    let obs_y = (re * c_flat + alt_km) * lat_rad.cos() * lon_rad.sin();
    let obs_z = (re * (c_flat * (1.0 - f) * (1.0 - f)) + alt_km) * lat_rad.sin();

    // Range vector in ECF
    let rx = sat_ecf[0] - obs_x;
    let ry = sat_ecf[1] - obs_y;
    let rz = sat_ecf[2] - obs_z;
    let range_km = (rx * rx + ry * ry + rz * rz).sqrt();

    if range_km < 1e-6 {
        return Err(AppError::InternalServerError(
            "Zero range calculation".to_string(),
        ));
    }

    // Range rate (dot product of range vector and satellite relative velocity vector in ECF)
    let range_rate_kms =
        (rx * sat_vel_ecf[0] + ry * sat_vel_ecf[1] + rz * sat_vel_ecf[2]) / range_km;

    // Speed of light in km/s
    let c_kms = 299_792.458;
    let corrected_freq_hz = if relativistic {
        let v_sat = prediction
            .velocity
            .iter()
            .map(|v| v * v)
            .sum::<f64>()
            .sqrt();
        // Observer speed in the inertial frame comes from Earth rotation only
        let v_obs = 7.2921151467e-5 * obs_x.hypot(obs_y);
        let r_sat = (sat_ecf[0].powi(2) + sat_ecf[1].powi(2) + sat_ecf[2].powi(2)).sqrt();
        let r_obs = (obs_x * obs_x + obs_y * obs_y + obs_z * obs_z).sqrt();
        relativistic_received_freq_hz(center_freq_hz, range_rate_kms, v_sat, v_obs, r_obs, r_sat)
    } else {
        center_freq_hz - center_freq_hz * (range_rate_kms / c_kms)
    };
    let doppler_shift_hz = corrected_freq_hz - center_freq_hz;

    let signal_direction = if range_rate_kms < -1e-5 {
        "Approaching (Blue Shift)".to_string()
    } else if range_rate_kms > 1e-5 {
        "Receding (Red Shift)".to_string()
    } else {
        "Stationary / Zero Doppler".to_string()
    };

    Ok(DopplerResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        center_freq_hz,
        range_rate_kms,
        doppler_shift_hz,
        corrected_freq_hz,
        signal_direction,
    })
}

/// Computes low-precision geocentric Moon position vector [X, Y, Z] in ECI (km).
///
/// Keeps only the leading term of each coordinate; evection, variation and the annual equation are
/// neglected, so the ecliptic longitude can be wrong by about 2 degrees (spec 4.2). That is several
/// lunar diameters: do not use it to decide whether something crosses the lunar disc.
pub fn calculate_lunar_position_eci(time: DateTime<Utc>) -> [f64; 3] {
    let d = julian_date_tt(time) - 2451545.0;

    // Mean longitude of the Moon in degrees
    let l_prime = (218.316 + 13.176396 * d) % 360.0;
    // Mean anomaly of the Moon in degrees
    let m_prime = (134.963 + 13.064993 * d) % 360.0;
    // Argument of latitude of the Moon in degrees
    let f = (93.272 + 13.229350 * d) % 360.0;

    let m_prime_rad = m_prime.to_radians();
    let f_rad = f.to_radians();

    // Ecliptic longitude & latitude in radians
    let lambda = (l_prime + 6.289 * m_prime_rad.sin()).to_radians();
    let beta = (5.128 * f_rad.sin()).to_radians();
    // Distance in km
    let r_km = 385_001.0 - 20_905.0 * m_prime_rad.cos();

    let eps_rad = mean_obliquity_rad(d);

    let x = r_km * beta.cos() * lambda.cos();
    let y = r_km * (beta.cos() * lambda.sin() * eps_rad.cos() - beta.sin() * eps_rad.sin());
    let z = r_km * (beta.cos() * lambda.sin() * eps_rad.sin() + beta.sin() * eps_rad.cos());

    [x, y, z]
}

/// Reported with every lunar transit prediction (spec 4.2).
const LUNAR_LIMITATION: &str =
    "The lunar position keeps only the leading periodic term and can be \
wrong by about 2 degrees, several times the 0.26 degree disc radius. Listed events are candidates \
only, and real transits can be missing; confirm with a full lunar ephemeris.";

/// Satellites passing within `max_angular_separation_deg` of the Sun's or Moon's centre while both
/// are above the observer's horizon, over a multi-day window. Closest approaches between the
/// one-minute samples are refined, so second-long transits are found.
#[allow(clippy::too_many_arguments)]
pub fn find_transits(
    target: TransitTarget,
    satellites: &[Satellite],
    lat: f64,
    lon: f64,
    alt_km: f64,
    start_time: DateTime<Utc>,
    duration_days: usize,
    max_angular_separation_deg: f64,
) -> Result<TransitPredictionResponse, AppError> {
    let minutes = i64::try_from(duration_days)
        .ok()
        .and_then(|d| d.checked_mul(1440))
        .filter(|m| *m <= 366 * 1440)
        .ok_or_else(|| AppError::BadRequest("forecast window is too long".to_string()))?;
    let target_radius_km = match target {
        TransitTarget::Sun => 696_340.0,
        TransitTarget::Moon => 1737.4,
    };
    let target_look = |t: DateTime<Utc>| {
        let eci = match target {
            TransitTarget::Sun => calculate_sun_position_eci(t),
            TransitTarget::Moon => calculate_lunar_position_eci(t),
        };
        let gmst = calculate_local_sidereal_time(t, 0.0);
        ecf_to_look_angles(lat, lon, alt_km, eci_to_ecf(eci, gmst))
    };
    // Request faults, rejected before any satellite is blamed for them
    offset_time(start_time, chrono::Duration::minutes(minutes))?;
    target_look(start_time)?;
    if !max_angular_separation_deg.is_finite() {
        return Err(AppError::BadRequest(
            "maximum angular separation must be a finite number".to_string(),
        ));
    }

    type Screened = (Vec<TransitMatch>, usize);
    let screen = |sat: &Satellite| -> Result<Screened, AppError> {
        let ephem = Ephemeris::from_satellite(sat)?;
        let separation = |t: DateTime<Utc>, target: &LookAngles| {
            let look = calculate_look_angles_from_ephemeris(&ephem, lat, lon, alt_km * 1000.0, t)?;
            let unit = |l: &LookAngles| {
                let (az, el) = (l.azimuth.to_radians(), l.elevation.to_radians());
                [el.cos() * az.sin(), el.cos() * az.cos(), el.sin()]
            };
            let sep = dot(unit(&look), unit(target)).clamp(-1.0, 1.0).acos();
            Ok::<_, AppError>((sep.to_degrees(), look.elevation))
        };

        // Failed instants count as far out of view. Grid instants are whole minutes from the
        // start; refinement also evaluates others, which must not be counted twice.
        let (evaluated, dropped) = (Cell::new(0usize), Cell::new(0usize));
        let first_error = RefCell::new(None);
        let margin = |t: DateTime<Utc>| {
            let target = target_look(t)?;
            // Well below the horizon there is nothing to find: skip the propagation
            if target.elevation < -1.0 {
                return Ok(target.elevation);
            }
            let on_grid = (t - start_time).num_milliseconds() % 60_000 == 0;
            match separation(t, &target) {
                Ok((sep, elevation)) => {
                    evaluated.set(evaluated.get() + usize::from(on_grid));
                    Ok((max_angular_separation_deg - sep)
                        .min(elevation)
                        .min(target.elevation))
                }
                Err(e) => {
                    dropped.set(dropped.get() + usize::from(on_grid));
                    first_error.borrow_mut().get_or_insert(e);
                    Ok(-180.0)
                }
            }
        };
        let windows = find_windows(margin, start_time, minutes, &CancellationToken::new())?;
        if let (0, Some(e)) = (evaluated.get(), first_error.take()) {
            return Err(e);
        }

        let mut matches = Vec::with_capacity(windows.len());
        for (from, to) in windows {
            let closeness = |t| separation(t, &target_look(t)?).map(|(sep, _)| -sep);
            let centre = grid_max(closeness, from, to, chrono::Duration::minutes(1))?;
            let look = target_look(centre)?;
            let (sep, _) = separation(centre, &look)?;
            let disc_radius = (target_radius_km / look.range_km)
                .min(1.0)
                .asin()
                .to_degrees();
            matches.push(TransitMatch {
                satellite_id: sat.id,
                satellite_name: sat.name.clone(),
                transit_start_utc: from,
                transit_center_utc: centre,
                transit_end_utc: to,
                transit_duration_seconds: (to - from).num_milliseconds() as f64 / 1000.0,
                min_angular_separation_deg: (sep * 1000.0).round() / 1000.0,
                target_elevation_deg: (look.elevation * 100.0).round() / 100.0,
                target_angular_radius_deg: (disc_radius * 10_000.0).round() / 10_000.0,
                crosses_disc: match target {
                    TransitTarget::Sun => Some(sep <= disc_radius),
                    TransitTarget::Moon => None,
                },
            });
        }
        Ok((matches, dropped.get()))
    };

    let screened: Vec<Result<Screened, AppError>> = satellites.par_iter().map(screen).collect();
    let mut results = Vec::new();
    let mut skipped_objects = Vec::new();
    let mut dropped_samples = 0;
    for (sat, outcome) in satellites.iter().zip(screened) {
        match outcome {
            Ok((matches, dropped)) => {
                results.extend(matches);
                dropped_samples += dropped;
            }
            Err(e) => skipped_objects.push(skipped(sat, &e)),
        }
    }

    Ok(TransitPredictionResponse {
        target,
        observer_lat: lat,
        observer_lon: lon,
        forecast_days: duration_days,
        transits_found: results.len(),
        results,
        skipped: skipped_objects,
        dropped_samples,
        accuracy_limitation: match target {
            TransitTarget::Sun => None,
            TransitTarget::Moon => Some(LUNAR_LIMITATION.to_string()),
        },
    })
}

/// Multi-day ground station pass prediction and scheduling engine
#[allow(clippy::too_many_arguments)]
pub fn find_pass_schedule(
    satellite: &Satellite,
    lat: f64,
    lon: f64,
    alt_m: f64,
    start_time: DateTime<Utc>,
    elevation_threshold_deg: f64,
    duration_days: usize,
    visible_only: bool,
    cancel: &CancellationToken,
) -> Result<PassScheduleResponse, AppError> {
    let days = duration_days.clamp(1, 14);
    let total_minutes = (days * 24 * 60) as i64;
    let threshold = elevation_threshold_deg.clamp(-10.0, 89.0);

    let ephem = Ephemeris::from_satellite(satellite)?;
    let look = |t: DateTime<Utc>| calculate_look_angles_from_ephemeris(&ephem, lat, lon, alt_m, t);
    let elev = |t: DateTime<Utc>| look(t).map(|l| l.elevation);
    let round2 = |x: f64| (x * 100.0).round() / 100.0;

    let mut passes = Vec::new();
    for (aos_time, los_time) in find_windows(
        |t| elev(t).map(|e| e - threshold),
        start_time,
        total_minutes,
        cancel,
    )? {
        let tca_time = grid_max(elev, aos_time, los_time, chrono::Duration::minutes(1))?;
        let (aos_look, tca_look, los_look) = (look(aos_time)?, look(tca_time)?, look(los_time)?);
        let duration_sec = (los_time - aos_time).num_milliseconds() as f64 / 1000.0;
        let visible = best_visible_instant(
            &ephem,
            lat,
            lon,
            alt_m / 1000.0,
            aos_time,
            tca_time,
            los_time,
        )?;
        if visible_only && visible.is_none() {
            continue;
        }
        passes.push(SatellitePass {
            pass_id: passes.len() + 1,
            aos_time,
            aos_azimuth_deg: round2(aos_look.azimuth),
            aos_elevation_deg: round2(aos_look.elevation),
            tca_time,
            tca_azimuth_deg: round2(tca_look.azimuth),
            max_elevation_deg: round2(tca_look.elevation),
            tca_range_km: (tca_look.range_km * 10.0).round() / 10.0,
            los_time,
            los_azimuth_deg: round2(los_look.azimuth),
            los_elevation_deg: round2(los_look.elevation),
            duration_seconds: (duration_sec * 10.0).round() / 10.0,
            is_visible: visible.is_some(),
            best_visible_time: visible.map(|(t, _)| t),
            visual_magnitude: visible.map(|(_, mag)| (mag * 10.0).round() / 10.0),
        });
    }

    Ok(PassScheduleResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        observer_lat: lat,
        observer_lon: lon,
        observer_alt_m: alt_m,
        elevation_threshold_deg: threshold,
        forecast_days: days,
        passes_found: passes.len(),
        passes,
        czml: None,
        czml_dropped_samples: None,
    })
}

/// Evaluates relative position and velocity vectors in Local-Vertical Local-Horizontal (LVLH / Hill's) frame
pub fn calculate_relative_motion(
    primary: &Satellite,
    target: &Satellite,
    epoch: DateTime<Utc>,
    duration_minutes: usize,
    step_seconds: usize,
) -> Result<RelativeMotionResponse, AppError> {
    let ephem_p = Ephemeris::from_satellite(primary)?;
    let ephem_t = Ephemeris::from_satellite(target)?;

    let compute_pt = |t: DateTime<Utc>| -> Result<(RelativeMotionPoint, [f64; 3]), AppError> {
        let pred_p = ephem_p.propagate(t)?;
        let pred_t = ephem_t.propagate(t)?;

        let rp = pred_p.position;
        let vp = pred_p.velocity;
        let rt = pred_t.position;
        let vt = pred_t.velocity;

        let rp_mag = (rp[0] * rp[0] + rp[1] * rp[1] + rp[2] * rp[2]).sqrt();
        if rp_mag < 1.0 {
            return Err(AppError::InternalServerError(
                "Primary satellite orbital radius near zero".to_string(),
            ));
        }

        // Hill's frame unit vectors:
        // Radial e_r = r / |r|
        let er = [rp[0] / rp_mag, rp[1] / rp_mag, rp[2] / rp_mag];

        // Angular momentum h = r x v
        let h_vec = [
            rp[1] * vp[2] - rp[2] * vp[1],
            rp[2] * vp[0] - rp[0] * vp[2],
            rp[0] * vp[1] - rp[1] * vp[0],
        ];
        let h_mag = (h_vec[0] * h_vec[0] + h_vec[1] * h_vec[1] + h_vec[2] * h_vec[2]).sqrt();
        if h_mag < 1e-6 {
            return Err(AppError::InternalServerError(
                "Angular momentum near zero".to_string(),
            ));
        }

        // Cross-track e_c = h / |h|
        let ec = [h_vec[0] / h_mag, h_vec[1] / h_mag, h_vec[2] / h_mag];

        // In-track e_i = e_c x e_r
        let ei = [
            ec[1] * er[2] - ec[2] * er[1],
            ec[2] * er[0] - ec[0] * er[2],
            ec[0] * er[1] - ec[1] * er[0],
        ];

        // Relative position in ECI
        let dr = [rt[0] - rp[0], rt[1] - rp[1], rt[2] - rp[2]];
        let radial_km = dr[0] * er[0] + dr[1] * er[1] + dr[2] * er[2];
        let in_track_km = dr[0] * ei[0] + dr[1] * ei[1] + dr[2] * ei[2];
        let cross_track_km = dr[0] * ec[0] + dr[1] * ec[1] + dr[2] * ec[2];
        let range_km = (dr[0] * dr[0] + dr[1] * dr[1] + dr[2] * dr[2]).sqrt();

        // Orbit angular velocity vector w = h / |r|^2
        let omega = [
            h_vec[0] / (rp_mag * rp_mag),
            h_vec[1] / (rp_mag * rp_mag),
            h_vec[2] / (rp_mag * rp_mag),
        ];
        // Inertial relative velocity
        let dv = [vt[0] - vp[0], vt[1] - vp[1], vt[2] - vp[2]];
        // Apparent velocity in rotating frame: v_rel = dv - (omega x dr)
        let w_cross_dr = [
            omega[1] * dr[2] - omega[2] * dr[1],
            omega[2] * dr[0] - omega[0] * dr[2],
            omega[0] * dr[1] - omega[1] * dr[0],
        ];
        let v_rel = [
            dv[0] - w_cross_dr[0],
            dv[1] - w_cross_dr[1],
            dv[2] - w_cross_dr[2],
        ];

        let v_radial = v_rel[0] * er[0] + v_rel[1] * er[1] + v_rel[2] * er[2];
        let v_in_track = v_rel[0] * ei[0] + v_rel[1] * ei[1] + v_rel[2] * ei[2];
        let v_cross_track = v_rel[0] * ec[0] + v_rel[1] * ec[1] + v_rel[2] * ec[2];

        let range_rate_kms = (dr[0] * dv[0] + dr[1] * dv[1] + dr[2] * dv[2]) / range_km.max(1e-6);

        Ok((
            RelativeMotionPoint {
                timestamp: t,
                radial_km,
                in_track_km,
                cross_track_km,
                range_km,
                range_rate_kms,
            },
            [v_radial, v_in_track, v_cross_track],
        ))
    };

    let (initial_pt, v_components) = compute_pt(epoch)?;

    let rpo_regime = if initial_pt.range_km < 1.0 {
        "Within TLE Error (< 1 km, relative position unreliable)".to_string()
    } else if initial_pt.range_km < 10.0 {
        "Close Proximity / Inspection Zone (1 - 10 km)".to_string()
    } else if initial_pt.range_km < 100.0 {
        "Intermediate Proximity Operations (10 - 100 km)".to_string()
    } else if initial_pt.range_km < 1000.0 {
        "Far-Field Rendezvous Operations (100 - 1000 km)".to_string()
    } else {
        "Co-orbital Drift / Distant Tracking (> 1000 km)".to_string()
    };

    let mut dropped_samples = 0;
    let trajectory = if duration_minutes > 0 {
        let dur_mins = duration_minutes.min(1440);
        let step_s = step_seconds.clamp(5, 300);
        let total_secs = dur_mins * 60;
        let mut pts = Vec::with_capacity(total_secs / step_s + 1);

        for sec in (0..=total_secs).step_by(step_s) {
            let t = offset_time(epoch, chrono::Duration::seconds(sec as i64))?;
            match compute_pt(t) {
                Ok((pt, _)) => pts.push(pt),
                Err(_) => dropped_samples += 1,
            }
        }
        Some(pts)
    } else {
        None
    };

    Ok(RelativeMotionResponse {
        primary_satellite: SatelliteSummary {
            id: primary.id,
            name: primary.name.clone(),
        },
        target_satellite: SatelliteSummary {
            id: target.id,
            name: target.name.clone(),
        },
        epoch,
        relative_distance_km: (initial_pt.range_km * 1000.0).round() / 1000.0,
        range_rate_kms: (initial_pt.range_rate_kms * 1e6).round() / 1e6,
        radial_distance_km: (initial_pt.radial_km * 1000.0).round() / 1000.0,
        in_track_distance_km: (initial_pt.in_track_km * 1000.0).round() / 1000.0,
        cross_track_distance_km: (initial_pt.cross_track_km * 1000.0).round() / 1000.0,
        radial_velocity_kms: (v_components[0] * 1e6).round() / 1e6,
        in_track_velocity_kms: (v_components[1] * 1e6).round() / 1e6,
        cross_track_velocity_kms: (v_components[2] * 1e6).round() / 1e6,
        rpo_regime,
        trajectory,
        dropped_samples,
    })
}

/// Brouwer mean semi-major axis a0'' (km) recovered from the TLE Kozai mean motion with the
/// SGP4 initialization (Spacetrack Report #3) and WGS-72 constants.
pub fn brouwer_mean_semi_major_axis_km(elements: &Elements) -> f64 {
    let g = &sgp4::WGS72;
    let n_o = elements.mean_motion * 2.0 * std::f64::consts::PI / 1440.0; // rad/min
    let e = elements.eccentricity;
    let k2 = 0.5 * g.j2;
    let cos_i = elements.inclination.to_radians().cos();
    let shape = (3.0 * cos_i * cos_i - 1.0) / (1.0 - e * e).powf(1.5);

    let a1 = (g.ke / n_o).powf(2.0 / 3.0);
    let d1 = 1.5 * k2 / (a1 * a1) * shape;
    let a0 = a1 * (1.0 - d1 / 3.0 - d1 * d1 - 134.0 / 81.0 * d1 * d1 * d1);
    let d0 = 1.5 * k2 / (a0 * a0) * shape;
    a0 / (1.0 - d0) * g.ae
}

/// Osculating classical elements from a TEME state (km, km/s). Angles of circular and
/// equatorial orbits are folded per spec 7.6 so position stays recoverable.
#[derive(Debug, Clone, Copy)]
pub struct OsculatingElements {
    pub semi_major_axis_km: f64,
    pub eccentricity: f64,
    pub inclination_deg: f64,
    pub raan_deg: f64,
    pub arg_of_perigee_deg: f64,
    pub true_anomaly_deg: f64,
    pub mean_anomaly_deg: f64,
}

pub fn osculating_elements(pos_eci: [f64; 3], vel_eci: [f64; 3]) -> OsculatingElements {
    let mu = 398_600.441_8; // Earth gravitational parameter km^3 / s^2

    let r = (pos_eci[0] * pos_eci[0] + pos_eci[1] * pos_eci[1] + pos_eci[2] * pos_eci[2]).sqrt();
    let v = (vel_eci[0] * vel_eci[0] + vel_eci[1] * vel_eci[1] + vel_eci[2] * vel_eci[2]).sqrt();

    // Specific angular momentum h = r x v
    let h_vec = [
        pos_eci[1] * vel_eci[2] - pos_eci[2] * vel_eci[1],
        pos_eci[2] * vel_eci[0] - pos_eci[0] * vel_eci[2],
        pos_eci[0] * vel_eci[1] - pos_eci[1] * vel_eci[0],
    ];
    let h = (h_vec[0] * h_vec[0] + h_vec[1] * h_vec[1] + h_vec[2] * h_vec[2]).sqrt();

    // Specific orbital energy
    let energy = (v * v) / 2.0 - mu / r;
    let semi_major_axis_km = -mu / (2.0 * energy);

    // Eccentricity vector e = ((v^2 - mu/r)*r - (r.v)*v) / mu
    let r_dot_v = pos_eci[0] * vel_eci[0] + pos_eci[1] * vel_eci[1] + pos_eci[2] * vel_eci[2];
    let e_vec = [
        ((v * v - mu / r) * pos_eci[0] - r_dot_v * vel_eci[0]) / mu,
        ((v * v - mu / r) * pos_eci[1] - r_dot_v * vel_eci[1]) / mu,
        ((v * v - mu / r) * pos_eci[2] - r_dot_v * vel_eci[2]) / mu,
    ];
    let eccentricity = (e_vec[0] * e_vec[0] + e_vec[1] * e_vec[1] + e_vec[2] * e_vec[2]).sqrt();

    let inclination_deg = (h_vec[2] / h).clamp(-1.0, 1.0).acos().to_degrees();

    // Line of nodes n = z_unit x h = [-h_y, h_x, 0]
    let n_vec = [-h_vec[1], h_vec[0], 0.0];
    let n_mag = (n_vec[0] * n_vec[0] + n_vec[1] * n_vec[1]).sqrt();

    // Non-singular angle handling (spec 7.6): fold the undefined angle into the defined one
    // so that position along the orbit is preserved.
    let circular = eccentricity < 1e-6;
    let equatorial = n_mag / h < 1e-8;
    let retrograde = h_vec[2] < 0.0;
    let wrap = |deg: f64| deg.rem_euclid(360.0);

    let raan_deg = if equatorial {
        0.0
    } else {
        let mut raan = (n_vec[0] / n_mag).clamp(-1.0, 1.0).acos().to_degrees();
        if n_vec[1] < 0.0 {
            raan = 360.0 - raan;
        }
        raan
    };

    let (arg_of_perigee_deg, true_anomaly_deg) = if circular && equatorial {
        // true longitude l = atan2(r_y, r_x), flipped for retrograde
        let l = pos_eci[1].atan2(pos_eci[0]).to_degrees();
        (0.0, wrap(if retrograde { -l } else { l }))
    } else if circular {
        // argument of latitude u
        let dot = (n_vec[0] * pos_eci[0] + n_vec[1] * pos_eci[1]) / (n_mag * r);
        let mut u = dot.clamp(-1.0, 1.0).acos().to_degrees();
        if pos_eci[2] < 0.0 {
            u = 360.0 - u;
        }
        (0.0, u)
    } else {
        let omega = if equatorial {
            // longitude of periapsis varpi = atan2(e_y, e_x), flipped for retrograde
            let w = e_vec[1].atan2(e_vec[0]).to_degrees();
            wrap(if retrograde { -w } else { w })
        } else {
            let dot = (n_vec[0] * e_vec[0] + n_vec[1] * e_vec[1]) / (n_mag * eccentricity);
            let mut arg = dot.clamp(-1.0, 1.0).acos().to_degrees();
            if e_vec[2] < 0.0 {
                arg = 360.0 - arg;
            }
            arg
        };
        let dot = (e_vec[0] * pos_eci[0] + e_vec[1] * pos_eci[1] + e_vec[2] * pos_eci[2])
            / (eccentricity * r);
        let mut nu = dot.clamp(-1.0, 1.0).acos().to_degrees();
        if r_dot_v < 0.0 {
            nu = 360.0 - nu;
        }
        (omega, nu)
    };

    // Mean anomaly from true anomaly via eccentric anomaly E
    let nu_rad = true_anomaly_deg.to_radians();
    let cos_e = (eccentricity + nu_rad.cos()) / (1.0 + eccentricity * nu_rad.cos());
    let sin_e = ((1.0 - eccentricity * eccentricity).max(0.0).sqrt() * nu_rad.sin())
        / (1.0 + eccentricity * nu_rad.cos());
    let e_anom_rad = sin_e.atan2(cos_e);
    let mean_anom_rad = e_anom_rad - eccentricity * e_anom_rad.sin();
    let mut mean_anomaly_deg = mean_anom_rad.to_degrees() % 360.0;
    if mean_anomaly_deg < 0.0 {
        mean_anomaly_deg += 360.0;
    }

    OsculatingElements {
        semi_major_axis_km,
        eccentricity,
        inclination_deg,
        raan_deg,
        arg_of_perigee_deg,
        true_anomaly_deg,
        mean_anomaly_deg,
    }
}

/// Computes state vector (ECI, ECEF, Geodetic) and osculating Keplerian orbital elements
pub fn calculate_satellite_state(
    satellite: &Satellite,
    epoch: DateTime<Utc>,
) -> Result<SatelliteStateResponse, AppError> {
    let ephem = Ephemeris::from_satellite(satellite)?;
    let prediction = ephem.propagate(epoch)?;

    let pos_eci = prediction.position;
    let vel_eci = prediction.velocity;

    let lst = calculate_local_sidereal_time(epoch, 0.0);
    let pos_ecef = eci_to_ecf(pos_eci, lst);
    let vel_ecef = eci_to_ecf_velocity(pos_eci, vel_eci, lst);

    let (latitude_deg, longitude_deg, altitude_km) = ecf_to_geodetic(pos_ecef);

    let mu = 398_600.441_8; // Earth gravitational parameter km^3 / s^2
    let OsculatingElements {
        semi_major_axis_km,
        eccentricity,
        inclination_deg,
        raan_deg,
        arg_of_perigee_deg,
        true_anomaly_deg,
        mean_anomaly_deg,
    } = osculating_elements(pos_eci, vel_eci);

    let orbital_period_minutes =
        (2.0 * std::f64::consts::PI * (semi_major_axis_km.powi(3) / mu).sqrt()) / 60.0;
    let (perigee_altitude_km, apogee_altitude_km) = apsis_altitudes_km(
        semi_major_axis_km,
        eccentricity,
        inclination_deg,
        arg_of_perigee_deg,
    );

    Ok(SatelliteStateResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        epoch,
        tle_epoch: ephem.epoch(),
        tle_age_days: ephem.age_days(epoch),
        position_eci_km: pos_eci,
        velocity_eci_kms: vel_eci,
        position_ecef_km: pos_ecef,
        velocity_ecef_kms: vel_ecef,
        latitude_deg: (latitude_deg * 10000.0).round() / 10000.0,
        longitude_deg: (longitude_deg * 10000.0).round() / 10000.0,
        altitude_km: (altitude_km * 100.0).round() / 100.0,
        keplerian_elements: KeplerianElements {
            semi_major_axis_km: (semi_major_axis_km * 100.0).round() / 100.0,
            eccentricity: (eccentricity * 1000000.0).round() / 1000000.0,
            inclination_deg: (inclination_deg * 10000.0).round() / 10000.0,
            raan_deg: (raan_deg * 10000.0).round() / 10000.0,
            arg_of_perigee_deg: (arg_of_perigee_deg * 10000.0).round() / 10000.0,
            true_anomaly_deg: (true_anomaly_deg * 10000.0).round() / 10000.0,
            mean_anomaly_deg: (mean_anomaly_deg * 10000.0).round() / 10000.0,
            orbital_period_minutes: (orbital_period_minutes * 100.0).round() / 100.0,
            perigee_altitude_km: (perigee_altitude_km * 100.0).round() / 100.0,
            apogee_altitude_km: (apogee_altitude_km * 100.0).round() / 100.0,
        },
    })
}

/// Risk score 0-100 from perigee altitude: linear between the knots of spec 9.4, so it is
/// continuous and never decreases as perigee drops.
pub fn decay_risk_score(perigee_altitude_km: f64) -> f64 {
    const KNOTS: [(f64, f64); 5] = [
        (100.0, 100.0),
        (200.0, 85.0),
        (300.0, 50.0),
        (500.0, 10.0),
        (600.0, 0.0),
    ];
    let h = perigee_altitude_km.clamp(KNOTS[0].0, KNOTS[4].0);
    let i = KNOTS[1..4].iter().filter(|k| k.0 <= h).count();
    let ((h0, s0), (h1, s1)) = (KNOTS[i], KNOTS[i + 1]);
    s0 + (h - h0) / (h1 - h0) * (s1 - s0)
}

/// Evaluates atmospheric drag decay rate, perigee altitude, and re-entry risk for a satellite
pub fn calculate_decay_risk(satellite: &Satellite) -> Result<SatelliteDecayRiskResponse, AppError> {
    let elements = parse_satellite_elements(satellite)?;

    let semi_major_axis = brouwer_mean_semi_major_axis_km(&elements);

    let ecc = elements.eccentricity;
    let (perigee_altitude_km, apogee_altitude_km) = apsis_altitudes_km(
        semi_major_axis,
        ecc,
        elements.inclination,
        elements.argument_of_perigee,
    );
    let bstar = elements.drag_term;
    let mean_motion_derivative = elements.mean_motion_dot * 2.0;

    if !perigee_altitude_km.is_finite() {
        return Err(AppError::Sgp4Error(
            "perigee altitude is not finite for this TLE".into(),
        ));
    }

    // Regime and score depend on perigee altitude only. B* is an SGP4 fit parameter, not a
    // ballistic coefficient, so no lifetime is estimated from a TLE alone (spec 9.2).
    let decay_status = match perigee_altitude_km {
        h if h < 150.0 => "Critical (perigee below 150 km)",
        h if h < 200.0 => "High (perigee 150-200 km)",
        h if h < 300.0 => "Moderate (perigee 200-300 km)",
        h if h < 500.0 => "Low (perigee 300-500 km)",
        _ => "Minimal (perigee 500 km or higher)",
    }
    .to_string();
    let risk_score = decay_risk_score(perigee_altitude_km);

    Ok(SatelliteDecayRiskResponse {
        satellite_id: satellite.id,
        satellite_name: satellite.name.clone(),
        perigee_altitude_km: (perigee_altitude_km * 10.0).round() / 10.0,
        apogee_altitude_km: (apogee_altitude_km * 10.0).round() / 10.0,
        bstar_drag: bstar,
        mean_motion_derivative_rev_day2: mean_motion_derivative,
        orbital_lifetime_days_estimate: None,
        decay_status,
        reentry_risk_score: (risk_score * 10.0).round() / 10.0,
    })
}

/// Catalogue scan for objects with perigee at or below `max_perigee_km`, highest risk first.
/// At most `limit` are returned; the count covers all of them, and unusable TLEs are listed.
pub fn scan_decay_watch(
    satellites: &[Satellite],
    max_perigee_km: f64,
    limit: usize,
) -> Result<DecayWatchResponse, AppError> {
    if !max_perigee_km.is_finite() {
        return Err(AppError::BadRequest("max perigee must be finite".into()));
    }
    let risks: Vec<Result<SatelliteDecayRiskResponse, AppError>> =
        satellites.par_iter().map(calculate_decay_risk).collect();

    let mut objects = Vec::new();
    let mut skipped_objects = Vec::new();
    for (sat, risk) in satellites.iter().zip(risks) {
        match risk {
            Ok(r) if r.perigee_altitude_km <= max_perigee_km => objects.push(r),
            Ok(_) => {}
            Err(e) => skipped_objects.push(skipped(sat, &e)),
        }
    }
    objects.sort_by(|a, b| a.perigee_altitude_km.total_cmp(&b.perigee_altitude_km));
    let found = objects.len();
    objects.truncate(limit.clamp(1, 500));

    Ok(DecayWatchResponse {
        scanned_satellites_count: satellites.len(),
        decaying_satellites_found: found,
        threshold_perigee_km: max_perigee_km,
        objects,
        skipped: skipped_objects,
    })
}

/// Converts a Cartesian TEME state (km, km/s) into classical Keplerian elements.
/// Delegates to `osculating_elements` (spec 7.6 angle folding) so state and transform endpoints agree.
pub fn cartesian_to_keplerian(pos_eci: [f64; 3], vel_eci: [f64; 3]) -> ClassicalKeplerianElements {
    let mu = 398_600.441_8; // Earth gravitational parameter km^3 / s^2
    let o = osculating_elements(pos_eci, vel_eci);
    let (perigee_altitude_km, apogee_altitude_km) = apsis_altitudes_km(
        o.semi_major_axis_km,
        o.eccentricity,
        o.inclination_deg,
        o.arg_of_perigee_deg,
    );
    ClassicalKeplerianElements {
        semi_major_axis_km: o.semi_major_axis_km,
        eccentricity: o.eccentricity,
        inclination_deg: o.inclination_deg,
        raan_deg: o.raan_deg,
        arg_of_perigee_deg: o.arg_of_perigee_deg,
        true_anomaly_deg: o.true_anomaly_deg,
        mean_anomaly_deg: o.mean_anomaly_deg,
        orbital_period_minutes: 2.0
            * std::f64::consts::PI
            * (o.semi_major_axis_km.abs().powi(3) / mu).sqrt()
            / 60.0,
        perigee_altitude_km,
        apogee_altitude_km,
    }
}

/// Solves Kepler's equation M = E - e*sin(E) for Eccentric Anomaly, then computes True Anomaly (rad)
pub fn solve_kepler_equation(mean_anomaly_rad: f64, eccentricity: f64) -> f64 {
    let m = mean_anomaly_rad.rem_euclid(2.0 * std::f64::consts::PI);
    let mut e_anom = if eccentricity < 0.8 {
        m
    } else {
        std::f64::consts::PI
    };

    for _ in 0..60 {
        let f = e_anom - eccentricity * e_anom.sin() - m;
        let f_prime = 1.0 - eccentricity * e_anom.cos();
        let delta = f / f_prime;
        e_anom -= delta;
        if delta.abs() < 1e-13 {
            break;
        }
    }

    let cos_e = e_anom.cos();
    let sin_e = e_anom.sin();
    let cos_nu = (cos_e - eccentricity) / (1.0 - eccentricity * cos_e);
    let sin_nu = ((1.0 - eccentricity * eccentricity).max(0.0).sqrt() * sin_e)
        / (1.0 - eccentricity * cos_e);
    let mut nu = sin_nu.atan2(cos_nu);
    if nu < 0.0 {
        nu += 2.0 * std::f64::consts::PI;
    }
    nu
}

/// Converts Classical Keplerian Elements into Cartesian State Vector in ECI (TEME) frame
pub fn keplerian_to_cartesian(
    a: f64,
    e: f64,
    inc_deg: f64,
    raan_deg: f64,
    arg_pe_deg: f64,
    true_anomaly_deg: f64,
) -> Result<CartesianState, AppError> {
    if a <= 0.0 {
        return Err(AppError::BadRequest(
            "Semi-major axis must be positive for bound orbits".to_string(),
        ));
    }
    if !(0.0..1.0).contains(&e) {
        return Err(AppError::BadRequest(
            "Eccentricity must be in range [0, 1) for bound elliptic orbits".to_string(),
        ));
    }
    let mu = 398_600.441_8;
    let p = a * (1.0 - e * e);
    let nu = true_anomaly_deg.to_radians();
    let r = p / (1.0 + e * nu.cos());

    // Perifocal state
    let r_pqw = [r * nu.cos(), r * nu.sin(), 0.0];
    let v_factor = (mu / p).sqrt();
    let v_pqw = [-v_factor * nu.sin(), v_factor * (e + nu.cos()), 0.0];

    // Transformation PQW -> ECI: Rz(-raan) * Rx(-inc) * Rz(-arg_pe)
    let raan = raan_deg.to_radians();
    let inc = inc_deg.to_radians();
    let arg_pe = arg_pe_deg.to_radians();

    let c_raan = raan.cos();
    let s_raan = raan.sin();
    let c_inc = inc.cos();
    let s_inc = inc.sin();
    let c_pe = arg_pe.cos();
    let s_pe = arg_pe.sin();

    // Basis vectors of perifocal frame in ECI
    let p_hat = [
        c_raan * c_pe - s_raan * s_pe * c_inc,
        s_raan * c_pe + c_raan * s_pe * c_inc,
        s_pe * s_inc,
    ];
    let q_hat = [
        -c_raan * s_pe - s_raan * c_pe * c_inc,
        -s_raan * s_pe + c_raan * c_pe * c_inc,
        c_pe * s_inc,
    ];

    let pos_eci = [
        r_pqw[0] * p_hat[0] + r_pqw[1] * q_hat[0],
        r_pqw[0] * p_hat[1] + r_pqw[1] * q_hat[1],
        r_pqw[0] * p_hat[2] + r_pqw[1] * q_hat[2],
    ];

    let vel_eci = [
        v_pqw[0] * p_hat[0] + v_pqw[1] * q_hat[0],
        v_pqw[0] * p_hat[1] + v_pqw[1] * q_hat[1],
        v_pqw[0] * p_hat[2] + v_pqw[1] * q_hat[2],
    ];

    Ok(CartesianState {
        position_km: pos_eci,
        velocity_kms: vel_eci,
    })
}

/// Converts Classical Keplerian Elements into Singularity-Free Modified Equinoctial Elements (p, f, g, h, k, L)
pub fn keplerian_to_equinoctial(
    kep: &ClassicalKeplerianElements,
    retrograde_factor: Option<i32>,
) -> ModifiedEquinoctialElements {
    let p = kep.semi_major_axis_km * (1.0 - kep.eccentricity * kep.eccentricity);
    let inc_rad = kep.inclination_deg.to_radians();
    let raan_rad = kep.raan_deg.to_radians();
    let arg_pe_rad = kep.arg_of_perigee_deg.to_radians();
    let nu_rad = kep.true_anomaly_deg.to_radians();
    let m_rad = kep.mean_anomaly_deg.to_radians();

    let i_factor = match retrograde_factor {
        Some(-1) => -1,
        Some(_) => 1,
        None => {
            if kep.inclination_deg > 90.0 {
                -1
            } else {
                1
            }
        }
    };

    let (f, g, h, k, l_rad, lambda_rad) = if i_factor == 1 {
        let tan_half_i = (inc_rad / 2.0).tan();
        let f = kep.eccentricity * (arg_pe_rad + raan_rad).cos();
        let g = kep.eccentricity * (arg_pe_rad + raan_rad).sin();
        let h = tan_half_i * raan_rad.cos();
        let k = tan_half_i * raan_rad.sin();
        let l_rad = (raan_rad + arg_pe_rad + nu_rad).rem_euclid(2.0 * std::f64::consts::PI);
        let lambda_rad = (raan_rad + arg_pe_rad + m_rad).rem_euclid(2.0 * std::f64::consts::PI);
        (f, g, h, k, l_rad, lambda_rad)
    } else {
        let cot_half_i = 1.0 / (inc_rad / 2.0).tan();
        let f = kep.eccentricity * (arg_pe_rad - raan_rad).cos();
        let g = kep.eccentricity * (arg_pe_rad - raan_rad).sin();
        let h = cot_half_i * raan_rad.cos();
        let k = cot_half_i * raan_rad.sin();
        let l_rad = (-raan_rad + arg_pe_rad + nu_rad).rem_euclid(2.0 * std::f64::consts::PI);
        let lambda_rad = (-raan_rad + arg_pe_rad + m_rad).rem_euclid(2.0 * std::f64::consts::PI);
        (f, g, h, k, l_rad, lambda_rad)
    };

    ModifiedEquinoctialElements {
        p_km: p,
        f,
        g,
        h,
        k,
        true_longitude_deg: l_rad.to_degrees(),
        mean_longitude_deg: lambda_rad.to_degrees(),
        retrograde_factor: i_factor,
    }
}

/// Converts Modified Equinoctial Elements into Classical Keplerian Elements
pub fn equinoctial_to_keplerian(
    mee: &ModifiedEquinoctialElements,
) -> Result<ClassicalKeplerianElements, AppError> {
    let e = (mee.f * mee.f + mee.g * mee.g).sqrt();
    if e >= 1.0 {
        return Err(AppError::BadRequest(
            "Modified equinoctial eccentricity sqrt(f^2 + g^2) must be < 1 for bound orbits"
                .to_string(),
        ));
    }
    let a = mee.p_km / (1.0 - e * e);
    let i_factor = if mee.retrograde_factor == -1 { -1 } else { 1 };
    let tan_half_i = (mee.h * mee.h + mee.k * mee.k).sqrt();

    let inc_rad = if i_factor == 1 {
        2.0 * tan_half_i.atan()
    } else {
        2.0 * (1.0 / tan_half_i).atan()
    };

    let raan_rad = mee.k.atan2(mee.h).rem_euclid(2.0 * std::f64::consts::PI);
    let varpi_rad = mee.g.atan2(mee.f).rem_euclid(2.0 * std::f64::consts::PI);

    let arg_pe_rad = if i_factor == 1 {
        (varpi_rad - raan_rad).rem_euclid(2.0 * std::f64::consts::PI)
    } else {
        (varpi_rad + raan_rad).rem_euclid(2.0 * std::f64::consts::PI)
    };

    let nu_rad =
        (mee.true_longitude_deg.to_radians() - varpi_rad).rem_euclid(2.0 * std::f64::consts::PI);

    // Compute mean anomaly from nu and e
    let cos_e = (e + nu_rad.cos()) / (1.0 + e * nu_rad.cos());
    let sin_e = ((1.0 - e * e).max(0.0).sqrt() * nu_rad.sin()) / (1.0 + e * nu_rad.cos());
    let e_anom_rad = sin_e.atan2(cos_e);
    let m_rad = (e_anom_rad - e * e_anom_rad.sin()).rem_euclid(2.0 * std::f64::consts::PI);

    let mu = 398_600.441_8;
    let orbital_period_minutes = (2.0 * std::f64::consts::PI * (a.powi(3) / mu).sqrt()) / 60.0;
    let (perigee_altitude_km, apogee_altitude_km) =
        apsis_altitudes_km(a, e, inc_rad.to_degrees(), arg_pe_rad.to_degrees());

    Ok(ClassicalKeplerianElements {
        semi_major_axis_km: a,
        eccentricity: e,
        inclination_deg: inc_rad.to_degrees(),
        raan_deg: raan_rad.to_degrees(),
        arg_of_perigee_deg: arg_pe_rad.to_degrees(),
        true_anomaly_deg: nu_rad.to_degrees(),
        mean_anomaly_deg: m_rad.to_degrees(),
        orbital_period_minutes,
        perigee_altitude_km,
        apogee_altitude_km,
    })
}

/// Unified element transformation: converts between Cartesian, Classical Keplerian, and Modified Equinoctial Elements
pub fn transform_orbital_elements(
    req: &ElementTransformRequest,
) -> Result<ElementTransformResponse, AppError> {
    if let Some(cart) = &req.cartesian {
        let keplerian = cartesian_to_keplerian(cart.position_km, cart.velocity_kms);
        if !(keplerian.semi_major_axis_km > 0.0 && keplerian.eccentricity < 1.0) {
            return Err(AppError::BadRequest(
                "Cartesian state is not a bound elliptic orbit (need a > 0 and e < 1)".to_string(),
            ));
        }
        let equinoctial = keplerian_to_equinoctial(&keplerian, None);
        Ok(ElementTransformResponse {
            cartesian: cart.clone(),
            keplerian,
            equinoctial,
        })
    } else if let Some(kep) = &req.keplerian {
        let nu_deg = if let Some(nu) = kep.true_anomaly_deg {
            nu
        } else if let Some(m) = kep.mean_anomaly_deg {
            solve_kepler_equation(m.to_radians(), kep.eccentricity).to_degrees()
        } else {
            return Err(AppError::BadRequest(
                "keplerian input requires trueAnomalyDeg or meanAnomalyDeg".to_string(),
            ));
        };

        let cartesian = keplerian_to_cartesian(
            kep.semi_major_axis_km,
            kep.eccentricity,
            kep.inclination_deg,
            kep.raan_deg,
            kep.arg_of_perigee_deg,
            nu_deg,
        )?;

        let full_keplerian = cartesian_to_keplerian(cartesian.position_km, cartesian.velocity_kms);
        let equinoctial = keplerian_to_equinoctial(&full_keplerian, None);

        Ok(ElementTransformResponse {
            cartesian,
            keplerian: full_keplerian,
            equinoctial,
        })
    } else if let Some(eq) = &req.equinoctial {
        let true_long = if let Some(l) = eq.true_longitude_deg {
            l
        } else if let Some(lambda) = eq.mean_longitude_deg {
            let e = (eq.f * eq.f + eq.g * eq.g).sqrt();
            let varpi = eq.g.atan2(eq.f).to_degrees();
            let m_deg = (lambda - varpi).rem_euclid(360.0);
            let nu_deg = solve_kepler_equation(m_deg.to_radians(), e).to_degrees();
            (varpi + nu_deg).rem_euclid(360.0)
        } else {
            return Err(AppError::BadRequest(
                "equinoctial input requires trueLongitudeDeg or meanLongitudeDeg".to_string(),
            ));
        };

        let mee = ModifiedEquinoctialElements {
            p_km: eq.p_km,
            f: eq.f,
            g: eq.g,
            h: eq.h,
            k: eq.k,
            true_longitude_deg: true_long,
            mean_longitude_deg: eq.mean_longitude_deg.unwrap_or(0.0),
            retrograde_factor: eq.retrograde_factor.unwrap_or(1),
        };

        let keplerian = equinoctial_to_keplerian(&mee)?;
        let cartesian = keplerian_to_cartesian(
            keplerian.semi_major_axis_km,
            keplerian.eccentricity,
            keplerian.inclination_deg,
            keplerian.raan_deg,
            keplerian.arg_of_perigee_deg,
            keplerian.true_anomaly_deg,
        )?;
        let full_equinoctial = keplerian_to_equinoctial(&keplerian, Some(mee.retrograde_factor));

        Ok(ElementTransformResponse {
            cartesian,
            keplerian: full_equinoctial_round(keplerian),
            equinoctial: full_equinoctial,
        })
    } else {
        Err(AppError::BadRequest(
            "One of 'cartesian', 'keplerian', or 'equinoctial' must be provided in request"
                .to_string(),
        ))
    }
}

fn full_equinoctial_round(mut k: ClassicalKeplerianElements) -> ClassicalKeplerianElements {
    k.true_anomaly_deg = k.true_anomaly_deg.rem_euclid(360.0);
    k.mean_anomaly_deg = k.mean_anomaly_deg.rem_euclid(360.0);
    k.raan_deg = k.raan_deg.rem_euclid(360.0);
    k.arg_of_perigee_deg = k.arg_of_perigee_deg.rem_euclid(360.0);
    k
}

/// Converts ECF position [X, Y, Z] to ECI position using Local/Greenwich Sidereal Time
pub fn ecf_to_eci(ecf: [f64; 3], lst_rad: f64) -> [f64; 3] {
    let x = ecf[0] * lst_rad.cos() - ecf[1] * lst_rad.sin();
    let y = ecf[0] * lst_rad.sin() + ecf[1] * lst_rad.cos();
    let z = ecf[2];
    [x, y, z]
}

/// Converts ECF velocity vector to ECI velocity vector accounting for Earth rotation kinematics
pub fn ecf_to_eci_velocity(eci_pos: [f64; 3], ecf_vel: [f64; 3], lst_rad: f64) -> [f64; 3] {
    let omega_e = 7.2921151467e-5; // rad/s
    let vx_eff = ecf_vel[0] * lst_rad.cos() - ecf_vel[1] * lst_rad.sin();
    let vy_eff = ecf_vel[0] * lst_rad.sin() + ecf_vel[1] * lst_rad.cos();
    let vz_eff = ecf_vel[2];

    let vx_eci = vx_eff - omega_e * eci_pos[1];
    let vy_eci = vy_eff + omega_e * eci_pos[0];
    let vz_eci = vz_eff;

    [vx_eci, vy_eci, vz_eci]
}

/// Computes observer ECEF Cartesian coordinates from WGS-84 Geodetic Latitude, Longitude, and Altitude
pub fn observer_geodetic_to_ecf(lat_deg: f64, lon_deg: f64, alt_km: f64) -> [f64; 3] {
    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();
    let re = 6378.137;
    let f = 1.0 / 298.257223563;
    let c = 1.0 / (1.0 - (2.0 * f - f * f) * lat_rad.sin().powi(2)).sqrt();
    let obs_x = (re * c + alt_km) * lat_rad.cos() * lon_rad.cos();
    let obs_y = (re * c + alt_km) * lat_rad.cos() * lon_rad.sin();
    let obs_z = (re * (c * (1.0 - f).powi(2)) + alt_km) * lat_rad.sin();
    [obs_x, obs_y, obs_z]
}

/// Transforms ECEF satellite position into Topocentric Horizon SEZ (South, East, Zenith) coordinates
pub fn ecf_to_sez(sat_ecf: [f64; 3], lat_deg: f64, lon_deg: f64, alt_km: f64) -> [f64; 3] {
    let obs = observer_geodetic_to_ecf(lat_deg, lon_deg, alt_km);
    let rx = sat_ecf[0] - obs[0];
    let ry = sat_ecf[1] - obs[1];
    let rz = sat_ecf[2] - obs[2];

    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();

    let s = lat_rad.sin() * lon_rad.cos() * rx + lat_rad.sin() * lon_rad.sin() * ry
        - lat_rad.cos() * rz;
    let e = -lon_rad.sin() * rx + lon_rad.cos() * ry;
    let z = lat_rad.cos() * lon_rad.cos() * rx
        + lat_rad.cos() * lon_rad.sin() * ry
        + lat_rad.sin() * rz;
    [s, e, z]
}

/// Transforms ECEF velocity vector into Topocentric Horizon SEZ velocity
pub fn ecf_to_sez_velocity(vel_ecf: [f64; 3], lat_deg: f64, lon_deg: f64) -> [f64; 3] {
    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();
    let vx = vel_ecf[0];
    let vy = vel_ecf[1];
    let vz = vel_ecf[2];

    let vs = lat_rad.sin() * lon_rad.cos() * vx + lat_rad.sin() * lon_rad.sin() * vy
        - lat_rad.cos() * vz;
    let ve = -lon_rad.sin() * vx + lon_rad.cos() * vy;
    let vz_top = lat_rad.cos() * lon_rad.cos() * vx
        + lat_rad.cos() * lon_rad.sin() * vy
        + lat_rad.sin() * vz;
    [vs, ve, vz_top]
}

/// Transforms Topocentric Horizon SEZ slant vector into ECEF satellite position
pub fn sez_to_ecf(sez: [f64; 3], lat_deg: f64, lon_deg: f64, alt_km: f64) -> [f64; 3] {
    let obs = observer_geodetic_to_ecf(lat_deg, lon_deg, alt_km);
    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();

    let s = sez[0];
    let e = sez[1];
    let z = sez[2];

    // Transpose of direction cosine rotation matrix
    let rx =
        lat_rad.sin() * lon_rad.cos() * s - lon_rad.sin() * e + lat_rad.cos() * lon_rad.cos() * z;
    let ry =
        lat_rad.sin() * lon_rad.sin() * s + lon_rad.cos() * e + lat_rad.cos() * lon_rad.sin() * z;
    let rz = -lat_rad.cos() * s + lat_rad.sin() * z;

    [obs[0] + rx, obs[1] + ry, obs[2] + rz]
}

/// Transforms Topocentric Horizon SEZ velocity vector into ECEF velocity
pub fn sez_to_ecf_velocity(vel_sez: [f64; 3], lat_deg: f64, lon_deg: f64) -> [f64; 3] {
    let lat_rad = lat_deg.to_radians();
    let lon_rad = lon_deg.to_radians();
    let vs = vel_sez[0];
    let ve = vel_sez[1];
    let vz = vel_sez[2];

    let vx = lat_rad.sin() * lon_rad.cos() * vs - lon_rad.sin() * ve
        + lat_rad.cos() * lon_rad.cos() * vz;
    let vy = lat_rad.sin() * lon_rad.sin() * vs
        + lon_rad.cos() * ve
        + lat_rad.cos() * lon_rad.sin() * vz;
    let vz_ecf = -lat_rad.cos() * vs + lat_rad.sin() * vz;

    [vx, vy, vz_ecf]
}

/// Transforms Cartesian state vectors across ECI (TEME), ECEF (WGS-84), SEZ, and NED frames
pub fn transform_coordinate_frame(
    req: &FrameTransformRequest,
) -> Result<FrameTransformResponse, AppError> {
    let lst = calculate_local_sidereal_time(req.epoch, 0.0);

    // Step 1: Convert source frame to ECEF
    let (pos_ecef, vel_ecef) = match req.source_frame {
        CoordinateFrame::EcefWgs84 => (req.position, req.velocity),
        CoordinateFrame::EciTeme => {
            let pos_ecf = eci_to_ecf(req.position, lst);
            let vel_ecf = req
                .velocity
                .map(|v| eci_to_ecf_velocity(req.position, v, lst));
            (pos_ecf, vel_ecf)
        }
        CoordinateFrame::TopocentricSez => {
            let lat = req.observer_lat_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLatDeg is required when sourceFrame is TOPOCENTRIC_SEZ".to_string(),
                )
            })?;
            let lon = req.observer_lon_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLonDeg is required when sourceFrame is TOPOCENTRIC_SEZ".to_string(),
                )
            })?;
            let alt_km = req.observer_alt_m.unwrap_or(0.0) / 1000.0;
            let pos_ecf = sez_to_ecf(req.position, lat, lon, alt_km);
            let vel_ecf = req.velocity.map(|v| sez_to_ecf_velocity(v, lat, lon));
            (pos_ecf, vel_ecf)
        }
        CoordinateFrame::TopocentricNed => {
            let lat = req.observer_lat_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLatDeg is required when sourceFrame is TOPOCENTRIC_NED".to_string(),
                )
            })?;
            let lon = req.observer_lon_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLonDeg is required when sourceFrame is TOPOCENTRIC_NED".to_string(),
                )
            })?;
            let alt_km = req.observer_alt_m.unwrap_or(0.0) / 1000.0;
            // NED [North, East, Down] -> SEZ [-North, East, -Down]
            let pos_sez = [-req.position[0], req.position[1], -req.position[2]];
            let pos_ecf = sez_to_ecf(pos_sez, lat, lon, alt_km);
            let vel_ecf = req.velocity.map(|v| {
                let v_sez = [-v[0], v[1], -v[2]];
                sez_to_ecf_velocity(v_sez, lat, lon)
            });
            (pos_ecf, vel_ecf)
        }
    };

    // Step 2: Convert ECEF to target frame
    let (target_pos, target_vel) = match req.target_frame {
        CoordinateFrame::EcefWgs84 => (pos_ecef, vel_ecef),
        CoordinateFrame::EciTeme => {
            let pos_eci = ecf_to_eci(pos_ecef, lst);
            let vel_eci = vel_ecef.map(|v| ecf_to_eci_velocity(pos_eci, v, lst));
            (pos_eci, vel_eci)
        }
        CoordinateFrame::TopocentricSez => {
            let lat = req.observer_lat_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLatDeg is required when targetFrame is TOPOCENTRIC_SEZ".to_string(),
                )
            })?;
            let lon = req.observer_lon_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLonDeg is required when targetFrame is TOPOCENTRIC_SEZ".to_string(),
                )
            })?;
            let alt_km = req.observer_alt_m.unwrap_or(0.0) / 1000.0;
            let pos_sez = ecf_to_sez(pos_ecef, lat, lon, alt_km);
            let vel_sez = vel_ecef.map(|v| ecf_to_sez_velocity(v, lat, lon));
            (pos_sez, vel_sez)
        }
        CoordinateFrame::TopocentricNed => {
            let lat = req.observer_lat_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLatDeg is required when targetFrame is TOPOCENTRIC_NED".to_string(),
                )
            })?;
            let lon = req.observer_lon_deg.ok_or_else(|| {
                AppError::BadRequest(
                    "observerLonDeg is required when targetFrame is TOPOCENTRIC_NED".to_string(),
                )
            })?;
            let alt_km = req.observer_alt_m.unwrap_or(0.0) / 1000.0;
            let pos_sez = ecf_to_sez(pos_ecef, lat, lon, alt_km);
            let vel_sez = vel_ecef.map(|v| ecf_to_sez_velocity(v, lat, lon));
            // SEZ [South, East, Zenith] -> NED [-South, East, -Zenith]
            let pos_ned = [-pos_sez[0], pos_sez[1], -pos_sez[2]];
            let vel_ned = vel_sez.map(|v| [-v[0], v[1], -v[2]]);
            (pos_ned, vel_ned)
        }
    };

    // Geodetic sub-satellite coordinates
    let (geo_lat, geo_lon, geo_alt) = ecf_to_geodetic(pos_ecef);
    let geodetic = Some(GeodeticCoordinates {
        latitude_deg: (geo_lat * 10000.0).round() / 10000.0,
        longitude_deg: (geo_lon * 10000.0).round() / 10000.0,
        altitude_km: (geo_alt * 100.0).round() / 100.0,
    });

    // Optional look angles if observer position is provided
    let look_angles = if let (Some(lat), Some(lon)) = (req.observer_lat_deg, req.observer_lon_deg) {
        let alt_km = req.observer_alt_m.unwrap_or(0.0) / 1000.0;
        let pos_sez = ecf_to_sez(pos_ecef, lat, lon, alt_km);
        let range =
            (pos_sez[0] * pos_sez[0] + pos_sez[1] * pos_sez[1] + pos_sez[2] * pos_sez[2]).sqrt();
        let el = if range > 1e-6 {
            (pos_sez[2] / range).clamp(-1.0, 1.0).asin().to_degrees()
        } else {
            0.0
        };
        let mut az = pos_sez[1].atan2(-pos_sez[0]).to_degrees();
        if az < 0.0 {
            az += 360.0;
        }
        let range_rate = vel_ecef.and_then(|v| {
            if range > 1e-6 {
                let v_sez = ecf_to_sez_velocity(v, lat, lon);
                Some(
                    (pos_sez[0] * v_sez[0] + pos_sez[1] * v_sez[1] + pos_sez[2] * v_sez[2]) / range,
                )
            } else {
                None
            }
        });
        Some(LookAnglesDetail {
            azimuth_deg: (az * 10000.0).round() / 10000.0,
            elevation_deg: (el * 10000.0).round() / 10000.0,
            slant_range_km: (range * 100.0).round() / 100.0,
            range_rate_kms: range_rate.map(|rr| (rr * 10000.0).round() / 10000.0),
        })
    } else {
        None
    };

    Ok(FrameTransformResponse {
        source_frame: req.source_frame,
        target_frame: req.target_frame,
        epoch: req.epoch,
        position: target_pos,
        velocity: target_vel,
        geodetic,
        look_angles,
    })
}
