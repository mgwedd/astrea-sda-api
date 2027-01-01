use crate::repository::{
    validate_name, ElementSet, NamedElementSet, Provenance, SatelliteRepository,
    EPOCH_RESOLUTION_US,
};
use crate::services::astrodynamics::{format_catalog_number, MAX_TLE_CATALOG_NUMBER};
use chrono::{DateTime, Datelike, NaiveDateTime, Timelike, Utc};
use reqwest::Url;
use serde::Deserialize;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CelesTrakGroup {
    Stations,
    Visual,
    Starlink,
    Weather,
    Last30Days,
    Active,
}

impl CelesTrakGroup {
    pub const ALL: &'static [CelesTrakGroup] = &[
        CelesTrakGroup::Stations,
        CelesTrakGroup::Visual,
        CelesTrakGroup::Starlink,
        CelesTrakGroup::Weather,
        CelesTrakGroup::Last30Days,
        CelesTrakGroup::Active,
    ];

    pub const CURATED: &'static [CelesTrakGroup] = &[
        CelesTrakGroup::Stations,
        CelesTrakGroup::Visual,
        CelesTrakGroup::Last30Days,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            CelesTrakGroup::Stations => "stations",
            CelesTrakGroup::Visual => "visual",
            CelesTrakGroup::Starlink => "starlink",
            CelesTrakGroup::Weather => "weather",
            CelesTrakGroup::Last30Days => "last-30-days",
            CelesTrakGroup::Active => "active",
        }
    }

    pub fn all_names() -> Vec<&'static str> {
        Self::ALL.iter().map(|g| g.as_str()).collect()
    }

    pub fn from_str_strict(s: &str) -> Option<CelesTrakGroup> {
        match s.trim().to_lowercase().as_str() {
            "stations" | "station" => Some(CelesTrakGroup::Stations),
            "visual" | "brightest" => Some(CelesTrakGroup::Visual),
            "starlink" => Some(CelesTrakGroup::Starlink),
            "weather" => Some(CelesTrakGroup::Weather),
            "last-30-days" | "last_30_days" | "last30days" | "recent" => {
                Some(CelesTrakGroup::Last30Days)
            }
            "active" => Some(CelesTrakGroup::Active),
            _ => None,
        }
    }

    pub fn parse_groups(input: &str) -> Result<Vec<CelesTrakGroup>, String> {
        let trimmed = input.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("curated")
            || trimmed.eq_ignore_ascii_case("default")
        {
            return Ok(Self::CURATED.to_vec());
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::ALL.to_vec());
        }

        let mut groups = Vec::new();
        let mut unknown = Vec::new();

        for part in trimmed.split(',') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            if p.eq_ignore_ascii_case("curated") || p.eq_ignore_ascii_case("default") {
                for g in Self::CURATED {
                    if !groups.contains(g) {
                        groups.push(*g);
                    }
                }
            } else if p.eq_ignore_ascii_case("all") {
                for g in Self::ALL {
                    if !groups.contains(g) {
                        groups.push(*g);
                    }
                }
            } else if let Some(g) = Self::from_str_strict(p) {
                if !groups.contains(&g) {
                    groups.push(g);
                }
            } else {
                unknown.push(p.to_string());
            }
        }

        if !unknown.is_empty() {
            return Err(format!(
                "Unknown satellite group(s): '{}'. Supported groups: {}, or 'curated', 'all'",
                unknown.join(", "),
                Self::all_names().join(", ")
            ));
        }

        if groups.is_empty() {
            return Ok(Self::CURATED.to_vec());
        }

        Ok(groups)
    }
}

/// The GP fields of an OMM record that a TLE needs. Every orbital field is required: a missing
/// one rejects the record instead of being replaced by a default.
#[derive(Debug, Deserialize)]
pub struct OmmRecord {
    #[serde(rename = "OBJECT_NAME")]
    pub object_name: String,
    #[serde(rename = "OBJECT_ID")]
    pub object_id: Option<String>,
    #[serde(rename = "NORAD_CAT_ID")]
    pub norad_cat_id: u64,
    #[serde(rename = "CLASSIFICATION_TYPE")]
    pub classification_type: Option<String>,
    #[serde(rename = "EPOCH")]
    pub epoch: String,
    #[serde(rename = "MEAN_MOTION")]
    pub mean_motion: f64,
    #[serde(rename = "ECCENTRICITY")]
    pub eccentricity: f64,
    #[serde(rename = "INCLINATION")]
    pub inclination: f64,
    #[serde(rename = "RA_OF_ASC_NODE")]
    pub ra_of_asc_node: f64,
    #[serde(rename = "ARG_OF_PERICENTER")]
    pub arg_of_pericenter: f64,
    #[serde(rename = "MEAN_ANOMALY")]
    pub mean_anomaly: f64,
    #[serde(rename = "EPHEMERIS_TYPE")]
    pub ephemeris_type: Option<u32>,
    #[serde(rename = "ELEMENT_SET_NO")]
    pub element_set_no: Option<u32>,
    #[serde(rename = "REV_AT_EPOCH")]
    pub rev_at_epoch: Option<u64>,
    #[serde(rename = "BSTAR")]
    pub bstar: f64,
    #[serde(rename = "MEAN_MOTION_DOT")]
    pub mean_motion_dot: f64,
    #[serde(rename = "MEAN_MOTION_DDOT")]
    pub mean_motion_ddot: f64,
}

fn format_cat_id(norad_cat_id: u64) -> Result<String, String> {
    if norad_cat_id == 0 {
        return Err("catalogue number is 0".to_string());
    }
    format_catalog_number(norad_cat_id).ok_or_else(|| {
        format!(
            "catalogue number {norad_cat_id} does not fit a TLE (maximum {MAX_TLE_CATALOG_NUMBER})"
        )
    })
}

/// `1998-067A` becomes `98067A  `. Objects without a designator get a blank field.
fn format_object_id(object_id: Option<&str>) -> Result<String, String> {
    let id = object_id.unwrap_or("").trim();
    if id.is_empty() {
        return Ok(" ".repeat(8));
    }
    let valid = |year: &str, rest: &str| {
        year.len() == 4
            && year.bytes().all(|b| b.is_ascii_digit())
            && (4..=6).contains(&rest.len())
            && rest.bytes().take(3).all(|b| b.is_ascii_digit())
            && rest.bytes().skip(3).all(|b| b.is_ascii_uppercase())
    };
    match id.split_once('-') {
        Some((year, rest)) if valid(year, rest) => {
            Ok(format!("{:<8}", format!("{}{}", &year[2..], rest)))
        }
        _ => Err(format!("malformed international designator '{id}'")),
    }
}

fn format_tle_epoch(epoch: &str) -> Result<String, String> {
    let parsed = DateTime::parse_from_rfc3339(epoch)
        .map(|d| d.naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(epoch, "%Y-%m-%dT%H:%M:%S%.f"))
        .map_err(|e| format!("unreadable epoch '{epoch}': {e}"))?;

    // Integer units of 1e-8 day, so rounding up at midnight carries into the day and the year.
    let unit_ns = EPOCH_RESOLUTION_US * 1000;
    let units_per_day = 86_400_000_000_000 / unit_ns;
    let day_ns = i64::from(parsed.num_seconds_from_midnight()) * 1_000_000_000
        + i64::from(parsed.nanosecond());
    let units = (day_ns + unit_ns / 2) / unit_ns;
    let date = parsed.date()
        + chrono::Days::new(u64::try_from(units / units_per_day).map_err(|e| e.to_string())?);
    if !(1957..=2056).contains(&date.year()) {
        return Err(format!("epoch year {} does not fit a TLE", date.year()));
    }
    Ok(format!(
        "{:02}{:03}.{:08}",
        date.year() % 100,
        date.ordinal(),
        units % units_per_day
    ))
}

fn sign_char(value: f64) -> char {
    if value < 0.0 {
        '-'
    } else {
        ' '
    }
}

fn format_mean_motion_dot(value: f64) -> Result<String, String> {
    let digits = (value.abs() * 1e8).round();
    if digits >= 1e8 {
        return Err(format!("MEAN_MOTION_DOT {value} does not fit a TLE"));
    }
    Ok(format!("{}.{:08}", sign_char(value), digits as u64))
}

/// Formats `±0.mmmmm × 10^±e` as `±mmmmm±e`. The single exponent digit limits the field to
/// magnitudes below 1e9, and values below 1e-10 lose leading digits rather than their exponent.
fn format_tle_exp(label: &str, value: f64) -> Result<String, String> {
    const MIN_EXPONENT: i32 = -9;
    let zero = || Ok(" 00000-0".to_string());
    if value == 0.0 {
        return zero();
    }
    let mut exponent = (value.abs().log10().floor() as i32 + 1).max(MIN_EXPONENT);
    let mut mantissa = (value.abs() * 10f64.powi(5 - exponent)).round() as u64;
    if mantissa == 100_000 {
        mantissa = 10_000;
        exponent += 1;
    }
    if mantissa == 0 {
        return zero();
    }
    if exponent > 9 {
        return Err(format!("{label} {value} does not fit a TLE"));
    }
    let exponent_sign = if exponent > 0 { '+' } else { '-' };
    Ok(format!(
        "{}{mantissa:05}{exponent_sign}{}",
        sign_char(value),
        exponent.abs()
    ))
}

fn format_eccentricity(eccentricity: f64) -> Result<String, String> {
    let digits = (eccentricity * 1e7).round();
    if eccentricity < 0.0 || digits >= 1e7 {
        return Err(format!("eccentricity {eccentricity} is out of range"));
    }
    Ok(format!("{:07}", digits as u64))
}

pub fn calculate_tle_checksum(line: &str) -> char {
    let sum: u32 = line
        .chars()
        .take(68)
        .map(|c| {
            if c == '-' {
                1
            } else {
                c.to_digit(10).unwrap_or(0)
            }
        })
        .sum();
    std::char::from_digit(sum % 10, 10).unwrap_or('0')
}

fn with_checksum(line: String) -> Result<String, String> {
    if line.len() != 68 {
        return Err(format!("a value does not fit its TLE column: '{line}'"));
    }
    let checksum = calculate_tle_checksum(&line);
    Ok(line + &checksum.to_string())
}

pub fn omm_record_to_tle_lines(record: &OmmRecord) -> Result<(String, String), String> {
    let cat_id = format_cat_id(record.norad_cat_id)?;
    // Revolution and element-set numbers are counters that TLEs wrap to the field width.
    let line_one = format!(
        "1 {}{} {} {} {} {} {} {} {:>4}",
        cat_id,
        record.classification_type.as_deref().unwrap_or("U"),
        format_object_id(record.object_id.as_deref())?,
        format_tle_epoch(&record.epoch)?,
        format_mean_motion_dot(record.mean_motion_dot)?,
        format_tle_exp("MEAN_MOTION_DDOT", record.mean_motion_ddot)?,
        format_tle_exp("BSTAR", record.bstar)?,
        record.ephemeris_type.unwrap_or(0),
        record.element_set_no.unwrap_or(999) % 10_000
    );
    let line_two = format!(
        "2 {} {:8.4} {:8.4} {} {:8.4} {:8.4} {:11.8}{:5}",
        cat_id,
        record.inclination,
        record.ra_of_asc_node,
        format_eccentricity(record.eccentricity)?,
        record.arg_of_pericenter,
        record.mean_anomaly,
        record.mean_motion,
        record.rev_at_epoch.unwrap_or(0) % 100_000
    );
    Ok((with_checksum(line_one)?, with_checksum(line_two)?))
}

/// A feed record that was not stored, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct RejectedRecord {
    pub record: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedFeed {
    pub accepted: Vec<NamedElementSet>,
    pub rejected: Vec<RejectedRecord>,
}

impl ParsedFeed {
    fn reject(&mut self, record: &str, reason: impl Into<String>) {
        self.rejected.push(RejectedRecord {
            record: record.chars().take(40).collect(),
            reason: reason.into(),
        });
    }

    fn push(&mut self, label: &str, result: Result<NamedElementSet, String>) {
        match result {
            Ok(record) => self.accepted.push(record),
            Err(reason) => self.reject(label, reason),
        }
    }

    /// The first few rejections, for logs and errors.
    fn rejection_summary(&self) -> String {
        let shown: Vec<String> = self
            .rejected
            .iter()
            .take(5)
            .map(|r| format!("{:?}: {}", r.record, r.reason))
            .collect();
        shown.join("; ")
    }
}

/// Where discovery feeds are read from.
#[derive(Debug, Clone, PartialEq)]
pub enum FeedSource {
    /// A `gp.php`-compatible endpoint, queried with `GROUP=<group>&FORMAT=json`.
    Http(Url),
    /// A local directory holding `<group>.json`, `<group>.tle` or `<group>.txt`.
    Directory(PathBuf),
}

const DEFAULT_FEED_URL: &str = "https://celestrak.org/NORAD/elements/gp.php";
const MAX_FEED_BYTES: usize = 64 * 1024 * 1024;
const FETCH_ATTEMPTS: u32 = 3;
const FETCH_BACKOFF: Duration = Duration::from_secs(2);
const MAX_REDIRECTS: usize = 5;

enum FetchError {
    Transient(String),
    Permanent(String),
}

impl FeedSource {
    /// Reads `DISCOVERY_FEED_URL` or `DISCOVERY_FEED_DIR`; CelesTrak when neither is set.
    pub fn from_env() -> Result<Self, String> {
        let var = |name| std::env::var(name).ok();
        Self::from_settings(var("DISCOVERY_FEED_URL"), var("DISCOVERY_FEED_DIR"))
    }

    pub fn from_settings(url: Option<String>, dir: Option<String>) -> Result<Self, String> {
        let set = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        match (set(url), set(dir)) {
            (Some(_), Some(_)) => {
                Err("Set only one of DISCOVERY_FEED_URL and DISCOVERY_FEED_DIR".to_string())
            }
            (None, Some(dir)) => Ok(Self::Directory(PathBuf::from(dir.trim()))),
            (url, None) => {
                let url = Url::parse(url.as_deref().unwrap_or(DEFAULT_FEED_URL).trim())
                    .map_err(|e| format!("Invalid DISCOVERY_FEED_URL: {e}"))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err("DISCOVERY_FEED_URL must be an http(s) URL".to_string());
                }
                Ok(Self::Http(url))
            }
        }
    }

    /// Returns the raw feed text of a group and the source name recorded with its element sets.
    async fn fetch(&self, group: CelesTrakGroup) -> Result<(String, String), String> {
        match self {
            Self::Http(base) => {
                let body = fetch_http(base, group, MAX_FEED_BYTES, FETCH_BACKOFF).await?;
                let host = base.host_str().unwrap_or("unknown");
                Ok((body, format!("{host}/{}", group.as_str())))
            }
            Self::Directory(dir) => {
                let (body, file) = read_feed_file(dir, group).await?;
                Ok((body, format!("file:{file}")))
            }
        }
    }
}

async fn read_feed_file(
    dir: &std::path::Path,
    group: CelesTrakGroup,
) -> Result<(String, String), String> {
    let mut found = Vec::new();
    for extension in ["json", "tle", "txt"] {
        let name = format!("{}.{extension}", group.as_str());
        match tokio::fs::metadata(dir.join(&name)).await {
            Ok(meta) => found.push((name, meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot read feed file {name}: {e}")),
        }
    }
    match found.as_slice() {
        [] => Err(format!(
            "No feed file for group '{}' in the feed directory (expected .json, .tle or .txt)",
            group.as_str()
        )),
        [(name, size)] if *size > MAX_FEED_BYTES as u64 => Err(format!(
            "Feed file {name} exceeds the {MAX_FEED_BYTES} byte limit"
        )),
        [(name, _)] => {
            let body = tokio::fs::read_to_string(dir.join(name))
                .await
                .map_err(|e| format!("Cannot read feed file {name}: {e}"))?;
            Ok((body, name.clone()))
        }
        _ => Err(format!(
            "Several feed files for group '{}': keep only one of .json, .tle and .txt",
            group.as_str()
        )),
    }
}

/// Downloads a feed. Network errors, 5xx and 429 are retried with exponential backoff.
async fn fetch_http(
    base: &Url,
    group: CelesTrakGroup,
    max_bytes: usize,
    backoff: Duration,
) -> Result<String, String> {
    let mut url = base.clone();
    url.query_pairs_mut()
        .append_pair("GROUP", group.as_str())
        .append_pair("FORMAT", "json");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("redirect to a non-HTTPS address refused")
            } else if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|e| e.without_url().to_string())?;

    let mut attempt = 1;
    loop {
        match fetch_once(&client, &url, max_bytes).await {
            Ok(body) => return Ok(body),
            Err(FetchError::Transient(e)) if attempt < FETCH_ATTEMPTS => {
                warn!(
                    "Feed request for group '{}' failed (attempt {}/{}): {}",
                    group.as_str(),
                    attempt,
                    FETCH_ATTEMPTS,
                    e
                );
                tokio::time::sleep(backoff * 2u32.pow(attempt - 1)).await;
                attempt += 1;
            }
            Err(FetchError::Transient(e) | FetchError::Permanent(e)) => return Err(e),
        }
    }
}

async fn fetch_once(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
) -> Result<String, FetchError> {
    let mut response = client
        .get(url.clone())
        .header("User-Agent", "astrea-sda-api/0.1.0")
        .send()
        .await
        .map_err(|e| {
            // `Display` for a reqwest error includes the URL, which can carry a feed token.
            let redirected = e.is_redirect();
            let message = format!("Feed request failed: {}", e.without_url());
            if redirected {
                FetchError::Permanent(message)
            } else {
                FetchError::Transient(message)
            }
        })?;

    let status = response.status();
    if !status.is_success() {
        let message = format!("Feed returned status {status}");
        return Err(
            if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                FetchError::Transient(message)
            } else {
                FetchError::Permanent(message)
            },
        );
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        FetchError::Transient(format!("Feed response was cut off: {}", e.without_url()))
    })? {
        if body.len() + chunk.len() > max_bytes {
            return Err(FetchError::Permanent(format!(
                "Feed response exceeds the {max_bytes} byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| FetchError::Permanent("Feed response is not valid UTF-8".to_string()))
}

pub struct DiscoveryPipeline;

impl DiscoveryPipeline {
    /// Parses a feed body: an OMM JSON array, or two- or three-line TLE text.
    ///
    /// Bad records are listed in `rejected`. A body without a single valid record is an error,
    /// since error pages and empty results arrive with status 200 too.
    pub fn parse_discovery_response(text: &str) -> Result<ParsedFeed, String> {
        let trimmed = text.trim();
        let feed = if trimmed.starts_with('[') || trimmed.starts_with('{') {
            Self::parse_omm_json(trimmed)?
        } else {
            Self::parse_tle_text(trimmed)
        };
        if feed.accepted.is_empty() {
            return Err(format!(
                "Feed contains no valid element set ({} records rejected) {}",
                feed.rejected.len(),
                feed.rejection_summary()
            )
            .trim_end()
            .to_string());
        }
        Ok(feed)
    }

    fn parse_omm_json(text: &str) -> Result<ParsedFeed, String> {
        let records: Vec<serde_json::Value> =
            serde_json::from_str(text).map_err(|e| format!("Feed is not a JSON array: {e}"))?;
        let mut feed = ParsedFeed::default();
        for (index, value) in records.into_iter().enumerate() {
            let label = match (&value["NORAD_CAT_ID"], value["OBJECT_NAME"].as_str()) {
                (serde_json::Value::Number(n), name) => format!("{n} {}", name.unwrap_or("")),
                (_, Some(name)) => name.to_string(),
                _ => format!("record {}", index + 1),
            };
            let result = serde_json::from_value::<OmmRecord>(value)
                .map_err(|e| e.to_string())
                .and_then(|record| {
                    let (line_one, line_two) = omm_record_to_tle_lines(&record)?;
                    Ok(NamedElementSet {
                        name: Some(validate_name(&record.object_name)?),
                        elements: ElementSet::parse(&line_one, &line_two)?,
                    })
                });
            feed.push(&label, result);
        }
        Ok(feed)
    }

    /// Parses two- or three-line TLE text. Lines that belong to no complete set are rejected.
    pub fn parse_tle_text(text: &str) -> ParsedFeed {
        // Names are at most 24 characters, so length tells a data line from a name like "1 SAT".
        let is_data = |line: &str, prefix: &str| line.starts_with(prefix) && line.len() >= 60;
        let mut feed = ParsedFeed::default();
        let mut name: Option<&str> = None;
        let mut lines = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .peekable();

        while let Some(line) = lines.next() {
            if is_data(line, "1 ") {
                let label = name.unwrap_or(line);
                match lines.next_if(|next| is_data(next, "2 ")) {
                    Some(line_two) => {
                        let named = name
                            .map(|n| validate_name(n.strip_prefix("0 ").unwrap_or(n)))
                            .transpose();
                        let result = named.and_then(|name| {
                            Ok(NamedElementSet {
                                name,
                                elements: ElementSet::parse(line, line_two)?,
                            })
                        });
                        feed.push(label, result);
                    }
                    None => feed.reject(label, "TLE line 1 is not followed by a line 2"),
                }
                name = None;
            } else if is_data(line, "2 ") {
                feed.reject(name.take().unwrap_or(line), "TLE line 2 without a line 1");
            } else if let Some(orphan) = name.replace(line) {
                feed.reject(orphan, "no element set follows this line");
            }
        }
        if let Some(orphan) = name {
            feed.reject(orphan, "no element set follows this line");
        }
        feed
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupSyncResult {
    pub group: String,
    /// Satellites added or changed. Records already up to date are not counted.
    pub synced_count: usize,
    /// Feed records that failed validation and were not stored.
    pub rejected_count: usize,
    /// `synced`, `fresh`, or `busy` when another sync holds the group.
    pub status: String,
    pub last_synced_at: Option<chrono::DateTime<chrono::Utc>>,
    pub age_hours: Option<f64>,
}

impl DiscoveryPipeline {
    /// Synchronizes a group from the configured feed with freshness gating to prevent spamming it.
    /// If existing data is younger than `max_age_hours` and `!force`, outbound requests are skipped.
    pub async fn sync_group_with_freshness(
        repo: &SatelliteRepository,
        group: CelesTrakGroup,
        max_age_hours: f64,
        force: bool,
    ) -> Result<GroupSyncResult, String> {
        Self::sync_group_from(&FeedSource::from_env()?, repo, group, max_age_hours, force).await
    }

    pub async fn sync_group_from(
        feed: &FeedSource,
        repo: &SatelliteRepository,
        group: CelesTrakGroup,
        max_age_hours: f64,
        force: bool,
    ) -> Result<GroupSyncResult, String> {
        let group_str = group.as_str();
        let last_synced = repo.get_pipeline_last_sync(group_str).await.map_err(|e| {
            format!("storage: Cannot read the sync time for group {group_str}: {e}")
        })?;

        // A directory feed is this machine's files. Freshness exists to avoid hammering a remote
        // catalogue, so a local file is always read.
        if !matches!(feed, FeedSource::Directory(_)) {
            if let Some(last_sync) = last_synced {
                let elapsed_secs = (Utc::now() - last_sync).num_seconds().max(0) as f64;
                let age_hours = elapsed_secs / 3600.0;

                if !force && max_age_hours > 0.0 && age_hours < max_age_hours {
                    info!(
                        "Group '{}' is up to date (synced {:.2}h ago, max age: {:.1}h). Skipping feed request to avoid spamming.",
                        group_str, age_hours, max_age_hours
                    );
                    return Ok(GroupSyncResult {
                        group: group_str.to_string(),
                        synced_count: 0,
                        rejected_count: 0,
                        status: "fresh".to_string(),
                        last_synced_at: Some(last_sync),
                        age_hours: Some(age_hours),
                    });
                }
            }
        }

        // After the freshness decision: the lock is held across the download, and a connection
        // left idle in that transaction is not covered by statement_timeout.
        let _guard = match repo.provider.lock_group(group_str).await {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                info!("Group '{group_str}' is already being synchronised");
                let age_hours = last_synced
                    .map(|last_sync| (Utc::now() - last_sync).num_seconds().max(0) as f64 / 3600.0);
                return Ok(GroupSyncResult {
                    group: group_str.to_string(),
                    synced_count: 0,
                    rejected_count: 0,
                    status: "busy".to_string(),
                    last_synced_at: last_synced,
                    age_hours,
                });
            }
            Err(e) => {
                return Err(format!(
                    "storage: Cannot lock group {group_str} for synchronisation: {e}"
                ))
            }
        };

        info!(
            "Fetching discovery feed for group '{}' (force={}, max_age_hours={:.1})...",
            group_str, force, max_age_hours
        );
        let (body, source) = feed.fetch(group).await?;
        let provenance = Provenance::now(source);
        let parsed = tokio::task::spawn_blocking(move || Self::parse_discovery_response(&body))
            .await
            .map_err(|e| format!("Feed parser failed: {e}"))?
            .map_err(|e| format!("Feed for group {group_str} rejected: {e}"))?;

        let rejected_count = parsed.rejected.len();
        if rejected_count > 0 {
            warn!(
                "Rejected {} of {} feed records for group {}: {}",
                rejected_count,
                rejected_count + parsed.accepted.len(),
                group_str,
                parsed.rejection_summary()
            );
        }

        // Perform batch upsert in 500-record transaction chunks with post-commit cache invalidation
        let outcome = repo
            .batch_upsert_satellites(parsed.accepted, &provenance, 500)
            .await
            .map_err(|e| format!("storage: Batch upsert failed for group {group_str}: {e}"))?;

        repo.record_pipeline_sync(group_str, outcome.changed())
            .await
            .map_err(|e| {
                format!(
                    "storage: Group {group_str} was stored, but its sync time was not recorded: {e}"
                )
            })?;

        info!(
            "Synced group {}: {} added, {} updated, {} unchanged, {} older than stored, {} rejected",
            group_str,
            outcome.inserted,
            outcome.updated,
            outcome.unchanged,
            outcome.stale,
            rejected_count
        );

        Ok(GroupSyncResult {
            group: group_str.to_string(),
            synced_count: outcome.changed(),
            rejected_count,
            status: "synced".to_string(),
            last_synced_at: Some(Utc::now()),
            age_hours: Some(0.0),
        })
    }

    /// Direct wrapper that forces a sync without freshness check
    pub async fn sync_group(
        repo: &SatelliteRepository,
        group: CelesTrakGroup,
    ) -> Result<usize, String> {
        let res = Self::sync_group_with_freshness(repo, group, 0.0, true).await?;
        Ok(res.synced_count)
    }

    /// Starts a background worker on a dedicated thread with its own current-thread Tokio runtime.
    /// The thread keeps the process's normal scheduling priority.
    pub fn start_background_sync(
        repo: SatelliteRepository,
        settings: SyncSettings,
        interval_hours: u64,
    ) {
        std::thread::Builder::new()
            .name("ingestion-pipeline-worker".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .thread_name("ingestion-worker")
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        error!("Failed to build ingestion pipeline Tokio runtime: {}", e);
                        return;
                    }
                };

                rt.block_on(async move {
                    let interval_hours = interval_hours.max(1);
                    let SyncSettings {
                        groups,
                        max_age_hours,
                    } = settings;

                    let group_names: Vec<&str> = groups.iter().map(|g| g.as_str()).collect();
                    info!(
                        "🚀 Configured background discovery pipeline for groups: [{}] (every {}h, max age: {:.1}h)",
                        group_names.join(", "),
                        interval_hours,
                        max_age_hours
                    );

                    let max_age_hours = scheduled_max_age(max_age_hours, interval_hours);
                    run_worker(Duration::from_secs(interval_hours * 3600), move || {
                        Self::sync_cycle(repo.clone(), groups.clone(), max_age_hours)
                    })
                    .await;
                });
            })
            .expect("Failed to spawn ingestion pipeline background worker thread");
    }

    async fn sync_cycle(
        repo: SatelliteRepository,
        groups: Vec<CelesTrakGroup>,
        max_age_hours: f64,
    ) {
        for group in groups {
            if let Err(e) =
                Self::sync_group_with_freshness(&repo, group, max_age_hours, false).await
            {
                error!("Failed discovery sync for group {}: {}", group.as_str(), e);
            }
        }
    }
}

/// What the background worker synchronises, from `DISCOVERY_SYNC_GROUPS` and
/// `PIPELINE_MAX_AGE_HOURS`.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncSettings {
    pub groups: Vec<CelesTrakGroup>,
    /// Groups synchronised more recently than this are skipped. Also the default of
    /// `POST /v1/pipelines/sync`.
    pub max_age_hours: f64,
}

impl SyncSettings {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let set = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());
        let groups = set("DISCOVERY_SYNC_GROUPS").unwrap_or_else(|| "curated".to_string());
        let max_age_hours = match set("PIPELINE_MAX_AGE_HOURS") {
            None => 6.0,
            Some(raw) => raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|h| h.is_finite() && *h >= 0.0)
                .ok_or_else(|| {
                    format!("PIPELINE_MAX_AGE_HOURS={raw:?}: expected a number of hours, 0 or more")
                })?,
        };
        Ok(Self {
            groups: CelesTrakGroup::parse_groups(&groups)
                .map_err(|e| format!("DISCOVERY_SYNC_GROUPS={groups:?}: {e}"))?,
            max_age_hours,
        })
    }
}

/// The age limit a scheduled cycle applies. A sync is recorded shortly after its tick, so at the
/// tick that should refresh it the data is slightly younger than the limit: without the margin
/// every such cycle would be skipped and the real cadence would be one interval longer.
fn scheduled_max_age(max_age_hours: f64, interval_hours: u64) -> f64 {
    (max_age_hours - 0.1 * interval_hours as f64).max(0.0)
}

/// Runs one cycle now and then one per period. A panicking cycle is logged and does not end
/// the worker.
async fn run_worker<F, Fut>(period: Duration, cycle: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(e) = tokio::spawn(cycle()).await {
            error!("Discovery sync cycle failed: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::Redirect, routing::get, Router};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    async fn serve(app: Router) -> Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/gp.php", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Url::parse(&url).unwrap()
    }

    /// Serves `statuses` in turn (then 200) and returns the outcome and the request count.
    async fn fetch_with(statuses: &'static [u16]) -> (Result<String, String>, u32) {
        let hits = Arc::new(AtomicU32::new(0));
        let counter = hits.clone();
        let handler = move |uri: axum::http::Uri| async move {
            let hit = counter.fetch_add(1, Ordering::SeqCst) as usize;
            let status = statuses.get(hit).copied().unwrap_or(200);
            let query = uri.query().unwrap_or_default().to_string();
            (StatusCode::from_u16(status).unwrap(), query)
        };
        let url = serve(Router::new().route("/gp.php", get(handler))).await;
        let result = fetch_http(&url, CelesTrakGroup::Visual, 1024, Duration::from_millis(1)).await;
        (result, hits.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn transient_failures_are_retried_a_bounded_number_of_times() {
        let query = "GROUP=visual&FORMAT=json".to_string();
        assert_eq!(fetch_with(&[503, 429]).await, (Ok(query), 3));

        let (result, hits) = fetch_with(&[500, 500, 500, 500]).await;
        assert!(result.unwrap_err().contains("500"));
        assert_eq!(hits, 3);

        // CelesTrak answers repeated downloads with 403: asking again makes it worse.
        let (result, hits) = fetch_with(&[403]).await;
        assert!(result.unwrap_err().contains("403"));
        assert_eq!(hits, 1);
    }

    #[tokio::test]
    async fn oversized_bodies_and_plain_http_redirects_are_refused() {
        let app = Router::new()
            .route("/gp.php", get(|| async { "x".repeat(4096) }))
            .route("/moved", get(|| async { Redirect::temporary("/gp.php") }));
        let url = serve(app).await;
        let fetch = |url: Url, limit| async move {
            fetch_http(&url, CelesTrakGroup::Visual, limit, Duration::ZERO).await
        };
        assert_eq!(fetch(url.clone(), 4096).await.unwrap().len(), 4096);
        assert!(fetch(url.clone(), 4095)
            .await
            .unwrap_err()
            .contains("limit"));
        assert!(fetch(url.join("/moved").unwrap(), 4096).await.is_err());
    }

    #[test]
    fn a_scheduled_cycle_refreshes_data_recorded_just_after_the_previous_one() {
        let age_at_next_tick = 6.0 - 60.0 / 3600.0;
        assert!(age_at_next_tick >= scheduled_max_age(6.0, 6));
        assert!(age_at_next_tick < scheduled_max_age(12.0, 6));
        assert_eq!(scheduled_max_age(0.0, 6), 0.0);
    }

    #[tokio::test]
    async fn the_worker_runs_once_per_period_and_survives_a_panicking_cycle() {
        let cycles = Arc::new(AtomicU32::new(0));
        let counter = cycles.clone();
        let started = std::time::Instant::now();
        let period = Duration::from_millis(100);
        let worker = tokio::spawn(run_worker(period, move || {
            let cycle = counter.fetch_add(1, Ordering::SeqCst);
            async move { assert_ne!(cycle, 0, "simulated failure of the first cycle") }
        }));

        while cycles.load(Ordering::SeqCst) < 3 {
            assert!(started.elapsed() < Duration::from_secs(10), "worker died");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The first cycle is immediate and each later one waits a full period.
        assert!(started.elapsed() >= period * 2 - Duration::from_millis(20));
        worker.abort();
    }
}
