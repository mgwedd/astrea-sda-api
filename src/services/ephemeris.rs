//! TLE → ECEF sampling. One place that parses a satellite's TLE and turns
//! times into `GroundTrackPoint`s, shared by ground track and pass CZML.

use crate::error::AppError;
use crate::models::{GroundTrackPoint, Satellite};
use crate::services::astrodynamics::{
    calculate_local_sidereal_time, earth_radius_at_geocentric_lat_km, ecf_to_geodetic, eci_to_ecf,
    eci_to_ecf_velocity,
};
use chrono::{DateTime, Duration, Utc};
use sgp4::{Constants, Elements};
use tokio_util::sync::CancellationToken;

/// Longest span of a single sampled track.
pub const MAX_SPAN_SECS: usize = 24 * 3600;
/// Most samples in a single track.
pub const MAX_SAMPLES: usize = 2000;

/// Furthest an orbit is propagated from its TLE epoch, forwards or backwards. SGP4 position error
/// grows from kilometres at epoch to thousands of kilometres within months, so this is an outer
/// sanity bound, not an accuracy claim: judge a result by the TLE age reported with it.
pub const MAX_TLE_AGE_DAYS: f64 = 365.0;

/// `t + offset`, or an error when the result is outside the representable calendar.
pub fn offset_time(t: DateTime<Utc>, offset: Duration) -> Result<DateTime<Utc>, AppError> {
    t.checked_add_signed(offset)
        .ok_or_else(|| AppError::BadRequest(format!("time {t} is outside the supported range")))
}

/// `t + secs`, to the microsecond; errors like `offset_time`.
pub fn offset_secs(t: DateTime<Utc>, secs: f64) -> Result<DateTime<Utc>, AppError> {
    offset_time(t, Duration::microseconds((secs * 1e6).round() as i64))
}

/// Error returned by compute that observed its token fire; the caller has already gone.
pub fn cancelled() -> AppError {
    AppError::InternalServerError("cancelled".into())
}

pub struct Ephemeris {
    constants: Constants,
    elements: Elements,
    epoch: DateTime<Utc>,
    pub mean_motion_revs_day: f64,
}

/// Samples plus how many requested instants SGP4 could not produce.
pub struct Samples {
    pub points: Vec<GroundTrackPoint>,
    pub dropped: usize,
}

impl Ephemeris {
    pub fn from_satellite(satellite: &Satellite) -> Result<Self, AppError> {
        let elements = crate::services::astrodynamics::parse_satellite_elements(satellite)?;
        // TLE mean elements are fitted with WGS-72, so they must be propagated with WGS-72.
        let constants = Constants::from_elements_afspc_compatibility_mode(&elements)
            .map_err(|e| AppError::Sgp4Error(format!("Constants error: {:?}", e)))?;
        Ok(Self {
            constants,
            epoch: DateTime::<Utc>::from_naive_utc_and_offset(elements.datetime, Utc),
            mean_motion_revs_day: elements.mean_motion,
            elements,
        })
    }

    pub fn constants(&self) -> &Constants {
        &self.constants
    }

    pub fn elements(&self) -> &Elements {
        &self.elements
    }

    pub fn epoch(&self) -> DateTime<Utc> {
        self.epoch
    }

    /// Signed age of the TLE at `t` in days (negative before its epoch).
    pub fn age_days(&self, t: DateTime<Utc>) -> f64 {
        self.minutes_from_epoch(t) / 1440.0
    }

    fn minutes_from_epoch(&self, t: DateTime<Utc>) -> f64 {
        let d = t - self.epoch;
        d.num_seconds() as f64 / 60.0 + d.subsec_nanos() as f64 / 6e10
    }

    /// Propagates the orbit to timestamp `t`: TEME position (km) and velocity (km/s).
    ///
    /// Errors when `t` is more than `MAX_TLE_AGE_DAYS` from the TLE epoch, when SGP4 fails, and
    /// when the state is non-finite or inside the Earth (SGP4 itself reports neither).
    pub fn propagate(&self, t: DateTime<Utc>) -> Result<sgp4::Prediction, AppError> {
        let age = self.age_days(t);
        if age.abs() > MAX_TLE_AGE_DAYS {
            return Err(AppError::Sgp4Error(format!(
                "{t} is {age:.0} days from the TLE epoch {}; the limit is {MAX_TLE_AGE_DAYS} days",
                self.epoch
            )));
        }
        let pred = self
            .constants
            .propagate_afspc_compatibility_mode(self.minutes_from_epoch(t))
            .map_err(|e| AppError::Sgp4Error(format!("SGP4 propagation error: {:?}", e)))?;
        if !pred
            .position
            .iter()
            .chain(&pred.velocity)
            .all(|v| v.is_finite())
        {
            return Err(AppError::Sgp4Error(format!(
                "SGP4 propagation error: non-finite state at {t}"
            )));
        }
        let [x, y, z] = pred.position;
        let surface = earth_radius_at_geocentric_lat_km(z.atan2(x.hypot(y)));
        let r = (x * x + y * y + z * z).sqrt();
        if r < surface {
            return Err(AppError::Sgp4Error(format!(
                "SGP4 propagation error: orbit is {:.0} km below the Earth's surface at {t} (decayed)",
                surface - r
            )));
        }
        Ok(pred)
    }

    /// Earth-fixed state at `t`; errors like `propagate`.
    pub fn at(&self, t: DateTime<Utc>) -> Result<GroundTrackPoint, AppError> {
        let pred = self.propagate(t)?;
        let lst = calculate_local_sidereal_time(t, 0.0);
        let pos = eci_to_ecf(pred.position, lst);
        let vel = eci_to_ecf_velocity(pred.position, pred.velocity, lst);
        let (lat, lon, alt_km) = ecf_to_geodetic(pos);
        Ok(GroundTrackPoint {
            timestamp: t,
            lat,
            lon,
            alt_km,
            position_ecf_km: pos,
            velocity_ecf_kms: vel,
        })
    }

    /// Validates a sampling request and returns the sample count. Callers that
    /// run inside the compute engine call this first so rejections are 400s.
    pub fn check_range(span_secs: usize, step_secs: usize) -> Result<usize, AppError> {
        if step_secs == 0 || span_secs == 0 {
            return Err(AppError::BadRequest(
                "duration and step must be positive".into(),
            ));
        }
        if span_secs > MAX_SPAN_SECS {
            return Err(AppError::BadRequest(format!(
                "duration exceeds {} h",
                MAX_SPAN_SECS / 3600
            )));
        }
        let n = span_secs / step_secs + 1;
        if n > MAX_SAMPLES {
            return Err(AppError::BadRequest(format!(
                "{n} samples exceeds the {MAX_SAMPLES} limit; increase step_seconds"
            )));
        }
        Ok(n)
    }

    /// Samples `start ..= start + span_secs` every `step_secs`. Rejects
    /// requests over `MAX_SPAN_SECS` / `MAX_SAMPLES` rather than clamping, and
    /// stops with `cancelled()` once `cancel` fires. Failed instants are counted
    /// in `dropped`; when every instant fails the first failure is returned.
    pub fn range(
        &self,
        start: DateTime<Utc>,
        span_secs: usize,
        step_secs: usize,
        cancel: &CancellationToken,
    ) -> Result<Samples, AppError> {
        Self::check_range(span_secs, step_secs)?;
        self.sample(start, span_secs, step_secs, cancel)
    }

    /// `range` without the request caps, for spans the caller has already bounded.
    pub(crate) fn sample(
        &self,
        start: DateTime<Utc>,
        span_secs: usize,
        step_secs: usize,
        cancel: &CancellationToken,
    ) -> Result<Samples, AppError> {
        let n = span_secs / step_secs + 1;
        let mut points = Vec::with_capacity(n);
        let mut first_error = None;
        for i in 0..n {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let t = offset_time(start, Duration::seconds((i * step_secs) as i64))?;
            match self.at(t) {
                Ok(p) => points.push(p),
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        if let (true, Some(e)) = (points.is_empty(), first_error) {
            return Err(e);
        }
        Ok(Samples {
            dropped: n - points.len(),
            points,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn eph() -> Ephemeris {
        let sat = Satellite {
            id: uuid::Uuid::nil(),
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
        Ephemeris::from_satellite(&sat).unwrap_or_else(|_| panic!("fixture TLE"))
    }

    #[test]
    fn rejects_over_cap_instead_of_clamping() {
        let e = eph();
        let t = Utc.with_ymd_and_hms(2024, 3, 25, 12, 0, 0).unwrap();
        let live = CancellationToken::new();
        assert!(e.range(t, MAX_SPAN_SECS + 1, 60, &live).is_err());
        assert!(e.range(t, 3600, 1, &live).is_err()); // 3601 samples
        assert!(e.range(t, 3600, 60, &live).is_ok());
    }

    #[test]
    fn stops_when_cancelled() {
        let t = Utc.with_ymd_and_hms(2024, 3, 25, 12, 0, 0).unwrap();
        let token = CancellationToken::new();
        token.cancel();
        assert!(matches!(
            eph().range(t, 3600, 60, &token),
            Err(AppError::InternalServerError(m)) if m == "cancelled"
        ));
    }
}
