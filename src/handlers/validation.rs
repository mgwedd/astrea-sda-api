//! Request validation shared by the handlers. Out-of-range input is always a 400,
//! never silently clamped.

use crate::error::AppError;
use crate::models::Satellite;
use chrono::{DateTime, Datelike, Utc};
use std::collections::hash_map::DefaultHasher;
use std::fmt::Display;
use std::hash::{Hash, Hasher};
use std::ops::RangeInclusive;

/// Longest accepted sensor name or scene label, in characters.
const MAX_LABEL_CHARS: usize = 128;
/// From the first satellite launch to far beyond any useful TLE propagation.
const YEARS: RangeInclusive<i32> = 1957..=2199;

/// Rejects anything outside `range`; NaN is outside every range.
pub(crate) fn in_range<T: PartialOrd + Display>(
    name: &str,
    value: T,
    range: RangeInclusive<T>,
) -> Result<T, AppError> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(AppError::BadRequest(format!(
            "{name} must be between {} and {}",
            range.start(),
            range.end()
        )))
    }
}

/// Requires a finite number above zero.
pub(crate) fn positive(name: &str, value: f64) -> Result<f64, AppError> {
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err(AppError::BadRequest(format!(
            "{name} must be a positive finite number"
        )))
    }
}

/// A requested time, or the current UTC second if omitted. Sub-second digits are dropped so a
/// cache key and the computation that stored it name the same instant.
pub(crate) fn timestamp(
    name: &str,
    value: Option<DateTime<Utc>>,
) -> Result<DateTime<Utc>, AppError> {
    let time = value.unwrap_or_else(|| {
        DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap_or_else(Utc::now)
    });
    in_range(&format!("{name} year"), time.year(), YEARS)?;
    Ok(time)
}

pub(crate) fn elevation_threshold(name: &str, value: f64) -> Result<f64, AppError> {
    in_range(name, value, -10.0..=89.0)
}

pub(crate) fn label(name: &str, value: &str) -> Result<(), AppError> {
    if value.chars().count() > MAX_LABEL_CHARS {
        return Err(AppError::BadRequest(format!(
            "{name} must be at most {MAX_LABEL_CHARS} characters"
        )));
    }
    Ok(())
}

/// Matches `value` case-insensitively against `allowed`; the first entry is the default.
pub(crate) fn format(
    value: Option<&str>,
    allowed: &[&'static str],
) -> Result<&'static str, AppError> {
    let Some(value) = value else {
        return Ok(allowed[0]);
    };
    allowed
        .iter()
        .find(|a| a.eq_ignore_ascii_case(value))
        .copied()
        .ok_or_else(|| {
            AppError::BadRequest(format!("format must be one of: {}", allowed.join(", ")))
        })
}

/// A ground observer whose coordinates have been checked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Observer {
    pub lat: f64,
    pub lon: f64,
    pub alt_m: f64,
}

impl Observer {
    /// Altitude defaults to 0 m.
    pub fn new(lat: f64, lon: f64, alt_m: Option<f64>) -> Result<Self, AppError> {
        Ok(Self {
            lat: in_range("observer latitude (degrees)", lat, -90.0..=90.0)?,
            lon: in_range("observer longitude (degrees)", lon, -180.0..=180.0)?,
            alt_m: in_range(
                "observer altitude (metres)",
                alt_m.unwrap_or(0.0),
                -500.0..=100_000.0,
            )?,
        })
    }

    pub fn cache_key(&self) -> String {
        format!("{}:{}:{}", self.lat, self.lon, self.alt_m)
    }
}

/// Fingerprint of everything a computed result takes from one satellite, for cache keys.
pub(crate) fn satellite_revision(satellite: &Satellite) -> u64 {
    let mut hasher = DefaultHasher::new();
    (
        satellite.id.as_bytes(),
        &satellite.name,
        &satellite.tle.line_one,
        &satellite.tle.line_two,
    )
        .hash(&mut hasher);
    hasher.finish()
}

/// Fingerprint of a whole catalogue, independent of the order it is listed in.
pub(crate) fn catalogue_revision(satellites: &[Satellite]) -> String {
    let sum = satellites
        .iter()
        .map(satellite_revision)
        .fold(0, u64::wrapping_add);
    format!("{}:{sum:016x}", satellites.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Tle;
    use uuid::Uuid;

    fn satellite(id: u128, line_one: &str) -> Satellite {
        Satellite {
            id: Uuid::from_u128(id),
            name: "S".into(),
            tle: Tle {
                line_one: line_one.into(),
                line_two: "2".into(),
            },
            created_date: DateTime::UNIX_EPOCH,
            last_modified_date: DateTime::UNIX_EPOCH,
            ..Default::default()
        }
    }

    #[test]
    fn catalogue_revision_tracks_tles_and_ids_but_not_order_or_count_alone() {
        let base = catalogue_revision(&[satellite(1, "a"), satellite(2, "b")]);
        assert_eq!(
            base,
            catalogue_revision(&[satellite(2, "b"), satellite(1, "a")])
        );
        assert_ne!(
            base,
            catalogue_revision(&[satellite(1, "a"), satellite(2, "c")])
        );
        assert_ne!(
            base,
            catalogue_revision(&[satellite(1, "a"), satellite(3, "b")])
        );
    }

    #[test]
    fn non_finite_numbers_are_outside_every_range() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(in_range("x", bad, -90.0..=90.0).is_err());
            assert!(positive("x", bad).is_err());
            assert!(Observer::new(0.0, 0.0, Some(bad)).is_err());
        }
    }
}
