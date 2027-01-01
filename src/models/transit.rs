use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::SkippedObject;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub enum TransitTarget {
    Sun,
    Moon,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransitMatch {
    pub satellite_id: Uuid,
    pub satellite_name: String,
    /// Start of the interval within the requested angular separation (not of the disc crossing)
    pub transit_start_utc: DateTime<Utc>,
    /// Closest approach to the centre of the target
    pub transit_center_utc: DateTime<Utc>,
    /// End of the interval within the requested angular separation
    pub transit_end_utc: DateTime<Utc>,
    /// Time spent within the requested angular separation, not in front of the disc
    pub transit_duration_seconds: f64,
    /// Separation from the target's centre at closest approach
    pub min_angular_separation_deg: f64,
    pub target_elevation_deg: f64,
    /// Angular radius of the target's disc seen from the observer at closest approach
    pub target_angular_radius_deg: f64,
    /// Whether the satellite passes in front of the disc. Set for the Sun and the Moon.
    /// The lunar series is about 10 arcseconds (§4.2), so a limb miss still needs a full ephemeris.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crosses_disc: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransitPredictionResponse {
    pub target: TransitTarget,
    pub observer_lat: f64,
    pub observer_lon: f64,
    pub forecast_days: usize,
    pub transits_found: usize,
    pub results: Vec<TransitMatch>,
    /// Satellites that could not be screened; the results say nothing about them
    pub skipped: Vec<SkippedObject>,
    /// One-minute samples of the screened satellites that SGP4 could not produce
    pub dropped_samples: usize,
    /// Known limitation of the prediction, when the target position is too coarse for transits
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accuracy_limitation: Option<String>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransitQueryParams {
    /// Observer latitude in decimal degrees (-90.0 to 90.0)
    pub lat: f64,
    /// Observer longitude in decimal degrees (-180.0 to 180.0)
    pub lon: f64,
    /// Observer height above the WGS-84 ellipsoid in meters (default: 0.0)
    pub alt: Option<f64>,
    /// Forecast window in days (default: 7 days, max: 30)
    pub duration_days: Option<usize>,
    /// Maximum angular separation from Sun/Moon center in degrees (default: 0.5 degrees)
    pub max_angular_separation_deg: Option<f64>,
}
