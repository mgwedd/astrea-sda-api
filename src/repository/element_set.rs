//! Validated element sets and the rules deciding which one the catalogue holds.
//!
//! These rules are shared by every `DataProvider` (the Postgres upsert expresses the ordering
//! rule in SQL), so identity, validation and ordering cannot differ between backends.

use crate::error::AppError;
use crate::models::{Satellite, Tle, UpdateSatelliteDto};
use crate::services::astrodynamics::{normalize_tle_line, parse_tle_elements_raw};
use chrono::{DateTime, Duration, Utc};
use std::ops::RangeInclusive;
use uuid::Uuid;

/// Highest catalogue number the five TLE columns can hold. The locked `sgp4` crate parses them as
/// a plain integer (no Alpha-5), so larger numbers are rejected rather than stored truncated.
pub const MAX_TLE_CATALOG_NUMBER: u64 = 99_999;

/// The TLE epoch field resolves 1e-8 day, which is exactly 864 microseconds.
pub const EPOCH_RESOLUTION_US: i64 = 864;

/// Element sets are never replaced by older ones, so one with a corrupt far-future epoch would
/// lock its object. Epochs further ahead than this are rejected.
const MAX_EPOCH_LEAD_DAYS: i64 = 7;

/// A line-1/line-2 pair that the `sgp4` crate parses and can initialise a propagator from.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementSet {
    pub norad_cat_id: u32,
    pub epoch: DateTime<Utc>,
    pub tle: Tle,
}

/// Where a batch of element sets came from and when it was obtained.
#[derive(Debug, Clone, PartialEq)]
pub struct Provenance {
    pub source: String,
    pub fetched_at: DateTime<Utc>,
}

impl Provenance {
    pub fn now(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            fetched_at: Utc::now(),
        }
    }
}

/// An element set with the object name its source gave it (two-line files carry none).
#[derive(Debug, Clone, PartialEq)]
pub struct NamedElementSet {
    pub name: Option<String>,
    pub elements: ElementSet,
}

impl NamedElementSet {
    /// Name for an object seen for the first time.
    pub fn name_or_default(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("NORAD {}", self.elements.norad_cat_id))
    }
}

/// What a batch upsert did. Only `inserted` and `updated` changed the catalogue.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpsertOutcome {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Older than the stored element set: kept in the history, never made current.
    pub stale: usize,
    pub changed_ids: Vec<Uuid>,
}

impl UpsertOutcome {
    pub fn changed(&self) -> usize {
        self.inserted + self.updated
    }

    pub fn merge(&mut self, other: UpsertOutcome) {
        self.inserted += other.inserted;
        self.updated += other.updated;
        self.unchanged += other.unchanged;
        self.stale += other.stale;
        self.changed_ids.extend(other.changed_ids);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertAction {
    Update,
    Unchanged,
    Stale,
}

impl ElementSet {
    /// Parses and validates a pair. The lines are kept as supplied, without outer whitespace.
    pub fn parse(line_one: &str, line_two: &str) -> Result<Self, String> {
        // The parser indexes bytes, assumes ASCII and subtracts b'0' from the checksum column,
        // so these are checked before it sees the lines.
        for (line, number) in [(line_one, '1'), (line_two, '2')] {
            if !line.is_ascii() {
                return Err(format!("TLE line {number} contains non-ASCII characters"));
            }
            let normalized = normalize_tle_line(line, number);
            if normalized.len() != 69 {
                return Err(format!(
                    "TLE line {number} has {} characters, expected 69",
                    normalized.len()
                ));
            }
            if !normalized.as_bytes()[68].is_ascii_digit() {
                return Err(format!("TLE line {number} has no checksum in column 69"));
            }
        }

        let elements = parse_tle_elements_raw("", line_one, line_two).map_err(|e| e.to_string())?;
        let in_range = |label: &str, value: f64, range: RangeInclusive<f64>| {
            if range.contains(&value) {
                Ok(())
            } else {
                Err(format!("{label} {value} is out of range"))
            }
        };
        in_range("inclination", elements.inclination, 0.0..=180.0)?;
        in_range("right ascension", elements.right_ascension, 0.0..=360.0)?;
        in_range(
            "argument of perigee",
            elements.argument_of_perigee,
            0.0..=360.0,
        )?;
        in_range("mean anomaly", elements.mean_anomaly, 0.0..=360.0)?;
        in_range(
            "mean motion",
            elements.mean_motion,
            f64::MIN_POSITIVE..=20.0,
        )?;
        if elements.norad_id == 0 {
            return Err("catalogue number is 0".to_string());
        }
        sgp4::Constants::from_elements(&elements)
            .map_err(|e| format!("SGP4 cannot be initialised from the element set: {e:?}"))?;

        // Snap to the field's own resolution, so equal epoch fields compare equal everywhere.
        let micros = elements.datetime.and_utc().timestamp_micros();
        let units = (micros + EPOCH_RESOLUTION_US / 2).div_euclid(EPOCH_RESOLUTION_US);
        let epoch = DateTime::from_timestamp_micros(units * EPOCH_RESOLUTION_US)
            .ok_or_else(|| "epoch is out of range".to_string())?;
        if epoch > Utc::now() + Duration::days(MAX_EPOCH_LEAD_DAYS) {
            return Err(format!("epoch {epoch} is in the future"));
        }

        Ok(Self {
            norad_cat_id: u32::try_from(elements.norad_id).map_err(|e| e.to_string())?,
            epoch,
            tle: Tle {
                line_one: line_one.trim().to_string(),
                line_two: line_two.trim().to_string(),
            },
        })
    }
}

/// Object names are free text, but blank ones identify nothing and Postgres cannot store NUL.
pub fn validate_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        Err("object name is empty".to_string())
    } else if name.chars().any(char::is_control) {
        Err("object name contains control characters".to_string())
    } else {
        Ok(name.to_string())
    }
}

pub fn new_satellite(name: String, elements: ElementSet, provenance: &Provenance) -> Satellite {
    let now = Utc::now();
    Satellite {
        id: Uuid::new_v4(),
        norad_cat_id: elements.norad_cat_id,
        name,
        tle: elements.tle,
        tle_epoch: elements.epoch,
        tle_source: provenance.source.clone(),
        tle_fetched_at: provenance.fetched_at,
        created_date: now,
        last_modified_date: now,
    }
}

/// Newer epochs win. At an equal epoch the latest delivery wins, if it differs at all.
pub fn upsert_action(current: &Satellite, incoming: &NamedElementSet) -> UpsertAction {
    let elements = &incoming.elements;
    if elements.epoch < current.tle_epoch {
        UpsertAction::Stale
    } else if elements.epoch == current.tle_epoch
        && elements.tle == current.tle
        && incoming.name.as_ref().is_none_or(|n| *n == current.name)
    {
        UpsertAction::Unchanged
    } else {
        UpsertAction::Update
    }
}

pub fn apply_elements(
    current: &Satellite,
    name: Option<String>,
    elements: ElementSet,
    provenance: &Provenance,
) -> Satellite {
    Satellite {
        id: current.id,
        norad_cat_id: current.norad_cat_id,
        name: name.unwrap_or_else(|| current.name.clone()),
        tle: elements.tle,
        tle_epoch: elements.epoch,
        tle_source: provenance.source.clone(),
        tle_fetched_at: provenance.fetched_at,
        created_date: current.created_date,
        last_modified_date: Utc::now(),
    }
}

/// Resolves a PATCH against the stored record: the new record, or `None` if nothing changes.
pub fn plan_update(
    current: &Satellite,
    dto: UpdateSatelliteDto,
    provenance: &Provenance,
) -> Result<Option<Satellite>, AppError> {
    let bad = AppError::BadRequest;
    let name = dto
        .name
        .map(|n| validate_name(&n))
        .transpose()
        .map_err(bad)?;

    let elements = match (dto.line_one, dto.line_two) {
        (None, None) => None,
        (Some(one), Some(two)) => Some(ElementSet::parse(&one, &two).map_err(bad)?),
        _ => {
            return Err(bad(
                "lineOne and lineTwo must be updated together: they are one element set"
                    .to_string(),
            ))
        }
    };

    let Some(elements) = elements else {
        return Ok(name.filter(|n| *n != current.name).map(|name| Satellite {
            name,
            last_modified_date: Utc::now(),
            ..current.clone()
        }));
    };

    if elements.norad_cat_id != current.norad_cat_id {
        return Err(bad(format!(
            "Element set is for catalogue number {}, but this satellite is {}",
            elements.norad_cat_id, current.norad_cat_id
        )));
    }
    if elements.epoch < current.tle_epoch {
        return Err(bad(format!(
            "Element set epoch {} is older than the stored epoch {}",
            elements.epoch, current.tle_epoch
        )));
    }
    // Line 2 carries no epoch, so a splice only shows as one line still being the stored one.
    let same = |a: &str, b: &str, n| normalize_tle_line(a, n) == normalize_tle_line(b, n);
    let same_one = same(&elements.tle.line_one, &current.tle.line_one, '1');
    let same_two = same(&elements.tle.line_two, &current.tle.line_two, '2');
    if (same_one && !same_two) || (same_two && elements.epoch != current.tle_epoch) {
        return Err(bad(
            "lineOne and lineTwo come from different element sets: only one of them changed"
                .to_string(),
        ));
    }
    if same_one && same_two && name.as_ref().is_none_or(|n| *n == current.name) {
        return Ok(None);
    }
    Ok(Some(apply_elements(current, name, elements, provenance)))
}

pub fn duplicate_object(norad_cat_id: u32) -> AppError {
    AppError::BadRequest(format!(
        "A satellite with catalogue number {norad_cat_id} already exists"
    ))
}
