mod common;

use astrea_sda_api::repository::{ElementSet, NamedElementSet, Provenance, SatelliteRepository};
use astrea_sda_api::services::astrodynamics::parse_tle_elements_raw;
use astrea_sda_api::services::pipeline::{
    omm_record_to_tle_lines, CelesTrakGroup, DiscoveryPipeline, FeedSource, OmmRecord,
};
use common::tle_lines;
use serde_json::{json, Value};

#[test]
fn test_parse_3_line_tle_text() {
    let raw_tle_data = r#"
ISS (ZARYA)
1 25544U 98067A   21239.66170074  .00000250  00000-0  20987-4 0  9995
2 25544  51.6461  83.8459 0000831 296.4901  63.6005 15.58764259512779
TIANGONG (CSS)
1 48274U 21035A   21239.50000000  .00010000  00000-0  10000-3 0  9993
2 48274  41.4700 120.0000 0005000 100.0000 260.0000 15.60000000012342
"#;

    let parsed = DiscoveryPipeline::parse_tle_text(raw_tle_data);
    assert_eq!(parsed.rejected, []);
    let parsed = parsed.accepted;

    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].name.as_deref(), Some("ISS (ZARYA)"));
    assert_eq!(
        parsed[0].elements.tle.line_one,
        "1 25544U 98067A   21239.66170074  .00000250  00000-0  20987-4 0  9995"
    );
    assert_eq!(
        parsed[0].elements.tle.line_two,
        "2 25544  51.6461  83.8459 0000831 296.4901  63.6005 15.58764259512779"
    );

    assert_eq!(parsed[1].name.as_deref(), Some("TIANGONG (CSS)"));
    assert_eq!(
        parsed[1].elements.tle.line_one,
        "1 48274U 21035A   21239.50000000  .00010000  00000-0  10000-3 0  9993"
    );
}

#[test]
fn test_parse_omm_json_response_with_6_digit_catalog_number() {
    let json_data = r#"[
        {
            "OBJECT_NAME": "ELECTRON KICK STAGE R/B",
            "OBJECT_ID": "2026-223C",
            "EPOCH": "2026-09-30T22:59:27.056256",
            "MEAN_MOTION": 15.04386585,
            "ECCENTRICITY": 0.00182254,
            "INCLINATION": 37.8692,
            "RA_OF_ASC_NODE": 254.7608,
            "ARG_OF_PERICENTER": 322.1735,
            "MEAN_ANOMALY": 37.7742,
            "EPHEMERIS_TYPE": 0,
            "CLASSIFICATION_TYPE": "U",
            "NORAD_CAT_ID": 100831,
            "ELEMENT_SET_NO": 999,
            "REV_AT_EPOCH": 74,
            "BSTAR": 0.00018750396,
            "MEAN_MOTION_DOT": 0.00002571,
            "MEAN_MOTION_DDOT": 0.0
        }
    ]"#;

    // 100831 used to be stored truncated, as object 00831.
    let feed = DiscoveryPipeline::parse_discovery_response(json_data).unwrap();
    assert_eq!(feed.rejected, []);
    let elements = &feed.accepted[0].elements;
    assert_eq!(elements.norad_cat_id, 100_831);
    assert_eq!(&elements.tle.line_one[..8], "1 A0831U");
}

fn named(name: &str, norad: u32, epoch: &str) -> NamedElementSet {
    let (one, two) = tle_lines(norad, epoch, 15.6);
    NamedElementSet {
        name: Some(name.to_string()),
        elements: ElementSet::parse(&one, &two).unwrap(),
    }
}

#[tokio::test]
async fn test_chunked_batch_upsert_satellites() {
    let repo = SatelliteRepository::new(None).await;
    let provenance = Provenance::now("test");

    // Create 1200 dummy satellites to test 500-record batch chunking
    let records = (1..=1200)
        .map(|i| named(&format!("SAT_TEST_{i:04}"), i, "21239.50000000"))
        .collect();

    // Upsert in batches of 500
    let outcome = repo
        .batch_upsert_satellites(records, &provenance, 500)
        .await
        .unwrap();
    assert_eq!(outcome.inserted, 1200);

    let list = repo.list_satellites().await.unwrap();
    assert_eq!(list.len(), 1200);

    // Verify updating an existing satellite via batch upsert
    let update = vec![named("SAT_TEST_0001", 1, "21239.60000000")];
    let outcome = repo
        .batch_upsert_satellites(update, &provenance, 500)
        .await
        .unwrap();
    assert_eq!((outcome.inserted, outcome.updated), (0, 1));

    // Ensure size didn't increase
    let list2 = repo.list_satellites().await.unwrap();
    assert_eq!(list2.len(), 1200);
}

fn omm() -> Value {
    json!({
        "OBJECT_NAME": "ISS (ZARYA)",
        "OBJECT_ID": "1998-067A",
        "EPOCH": "2024-03-23T21:31:22.762752",
        "MEAN_MOTION": 15.49814442,
        "ECCENTRICITY": 0.0004543,
        "INCLINATION": 51.6416,
        "RA_OF_ASC_NODE": 195.9189,
        "ARG_OF_PERICENTER": 98.7845,
        "MEAN_ANOMALY": 261.3938,
        "EPHEMERIS_TYPE": 0,
        "CLASSIFICATION_TYPE": "U",
        "NORAD_CAT_ID": 25544,
        "ELEMENT_SET_NO": 999,
        "REV_AT_EPOCH": 44501,
        "BSTAR": 0.00026815,
        "MEAN_MOTION_DOT": 0.00014815,
        "MEAN_MOTION_DDOT": 0.0
    })
}

fn omm_with(field: &str, value: Value) -> Value {
    let mut record = omm();
    record[field] = value;
    record
}

/// Formats a record and reads it back with the independent `sgp4` parser.
fn round_trip(record: Value) -> sgp4::Elements {
    let record: OmmRecord = serde_json::from_value(record).unwrap();
    let (one, two) = omm_record_to_tle_lines(&record).unwrap();
    sgp4::Elements::from_tle(None, one.as_bytes(), two.as_bytes())
        .unwrap_or_else(|e| panic!("{e:?}\n{one}\n{two}"))
}

#[test]
fn omm_record_matches_the_published_tle() {
    let record: OmmRecord = serde_json::from_value(omm()).unwrap();
    let (one, two) = omm_record_to_tle_lines(&record).unwrap();
    // Published by CelesTrak; its zero second derivative is written `+0`, ours `-0`.
    let published = "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996";
    assert_eq!(one[..68], published.replace("00000+0", "00000-0")[..68]);
    assert_eq!(
        two,
        "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012"
    );
}

/// The first six are the examples in Space-Track's Alpha-5 documentation. I and O are not used.
const ALPHA5_PAIRS: [(u64, &str); 9] = [
    (100_000, "A0000"),
    (148_493, "E8493"),
    (182_931, "J2931"),
    (234_018, "P4018"),
    (301_928, "W1928"),
    (339_999, "Z9999"),
    // Either side of the two skipped letters.
    (179_999, "H9999"),
    (229_999, "N9999"),
    (99_999, "99999"),
];

#[test]
fn catalogue_numbers_above_99999_are_stored_in_alpha5() {
    for (number, field) in ALPHA5_PAIRS {
        let record: OmmRecord =
            serde_json::from_value(omm_with("NORAD_CAT_ID", json!(number))).unwrap();
        let (one, two) = omm_record_to_tle_lines(&record).unwrap();
        assert_eq!((&one[2..7], &two[2..7]), (field, field));
        let set = ElementSet::parse(&one, &two).unwrap();
        assert_eq!(u64::from(set.norad_cat_id), number);
    }
}

#[test]
fn alpha5_changes_the_number_and_nothing_else() {
    let elements = |number: u64| {
        let record: OmmRecord =
            serde_json::from_value(omm_with("NORAD_CAT_ID", json!(number))).unwrap();
        let (one, two) = omm_record_to_tle_lines(&record).unwrap();
        (parse_tle_elements_raw("", &one, &two).unwrap(), one, two)
    };
    let (alpha, one, two) = elements(100_057);
    let (numeric, _, _) = elements(57);
    assert_eq!((alpha.norad_id, numeric.norad_id), (100_057, 57));
    let state = |e: &sgp4::Elements| {
        let constants = sgp4::Constants::from_elements(e).unwrap();
        constants.propagate(90.0).unwrap().position
    };
    assert_eq!(state(&alpha), state(&numeric));

    // The checks the parser makes on numeric lines still hold.
    let other = two.replacen("A0057", "B0057", 1);
    assert!(ElementSet::parse(&one, &other).is_err(), "lines disagree");
    let unmarked = two.replacen("A0057", "00057", 1);
    assert!(
        ElementSet::parse(&one, &unmarked).is_err(),
        "one is numeric"
    );
    let corrupt = one.replacen("A0057", "A0058", 1);
    assert!(ElementSet::parse(&corrupt, &two).is_err(), "checksum");
    for unused in ["I0057", "O0057", "a0057"] {
        let (one, two) = (
            one.replacen("A0057", unused, 1),
            two.replacen("A0057", unused, 1),
        );
        assert!(ElementSet::parse(&one, &two).is_err(), "{unused}");
    }
}

#[test]
fn small_terms_round_trip_through_the_sgp4_parser() {
    for value in [
        0.0f64,
        5e-11,
        5e-10,
        9.99996e-10,
        1e-9,
        1e-5,
        0.00099999,
        0.000999996,
        0.1,
        0.0999999,
        0.5,
        1.0,
        12.5,
        99999.9,
    ] {
        for value in [value, -value] {
            for field in ["BSTAR", "MEAN_MOTION_DDOT"] {
                let elements = round_trip(omm_with(field, json!(value)));
                let parsed = if field == "BSTAR" {
                    elements.drag_term
                } else {
                    elements.mean_motion_ddot
                };
                // Five significant digits, or the smallest step the field has.
                let tolerance = (value.abs() * 1e-4).max(1e-14);
                assert!(
                    (parsed - value).abs() <= tolerance,
                    "{field} {value} was read back as {parsed}"
                );
            }
        }
    }
    for value in [0.0, 1e-8, -0.00012345, 0.99999999] {
        let parsed = round_trip(omm_with("MEAN_MOTION_DOT", json!(value))).mean_motion_dot;
        assert!((parsed - value).abs() < 1e-8, "{value} read as {parsed}");
    }
}

#[test]
fn epoch_rounding_carries_into_the_next_day_and_year() {
    for (epoch, expected) in [
        ("2024-03-23T23:59:59.999999", "2024-03-24T00:00:00"),
        ("2023-12-31T23:59:59.999999", "2024-01-01T00:00:00"),
        ("2024-12-31T12:00:00", "2024-12-31T12:00:00"),
    ] {
        let parsed = round_trip(omm_with("EPOCH", json!(epoch))).datetime;
        assert_eq!(parsed.format("%Y-%m-%dT%H:%M:%S").to_string(), expected);
    }
}

#[test]
fn bad_records_are_skipped_and_counted_without_losing_the_batch() {
    let mut no_id = omm();
    no_id.as_object_mut().unwrap().remove("NORAD_CAT_ID");
    let mut no_bstar = omm();
    no_bstar.as_object_mut().unwrap().remove("BSTAR");
    let bad = [
        (no_id, "NORAD_CAT_ID"),
        (no_bstar, "BSTAR"),
        (omm_with("NORAD_CAT_ID", json!(0)), "is 0"),
        (omm_with("NORAD_CAT_ID", json!(340_000)), "does not fit"),
        (omm_with("EPOCH", json!("yesterday")), "unreadable epoch"),
        (omm_with("EPOCH", json!("2055-01-01T00:00:00")), "future"),
        (omm_with("ECCENTRICITY", json!(1.0)), "eccentricity"),
        (omm_with("ECCENTRICITY", json!(-0.1)), "eccentricity"),
        (omm_with("INCLINATION", json!(1234.5)), "column"),
        (omm_with("INCLINATION", json!(181.0)), "inclination"),
        (omm_with("MEAN_MOTION", json!(0.0)), "mean motion"),
        (omm_with("MEAN_MOTION_DOT", json!(1.5)), "MEAN_MOTION_DOT"),
        (omm_with("BSTAR", json!(1e12)), "BSTAR"),
        (omm_with("OBJECT_ID", json!("é9")), "designator"),
        (omm_with("OBJECT_ID", json!("19é8-067A")), "designator"),
        (omm_with("CLASSIFICATION_TYPE", json!("é")), "column"),
        (omm_with("OBJECT_NAME", json!("  ")), "name is empty"),
        (json!("not an object"), "invalid type"),
    ];
    let mut records: Vec<Value> = bad.iter().map(|(record, _)| record.clone()).collect();
    records.insert(3, omm());

    let feed =
        DiscoveryPipeline::parse_discovery_response(&Value::from(records).to_string()).unwrap();
    assert_eq!(feed.accepted.len(), 1);
    assert_eq!(feed.accepted[0].elements.norad_cat_id, 25544);
    assert_eq!(feed.rejected.len(), bad.len());
    for (rejected, (_, expected)) in feed.rejected.iter().zip(&bad) {
        assert!(
            rejected.reason.contains(expected),
            "{rejected:?}: {expected}"
        );
    }
}

#[test]
fn a_missing_designator_is_blank_not_invented() {
    let record: OmmRecord = serde_json::from_value(omm_with("OBJECT_ID", Value::Null)).unwrap();
    let (one, _) = omm_record_to_tle_lines(&record).unwrap();
    assert_eq!(&one[9..17], "        ");
}

#[test]
fn bodies_without_a_valid_record_are_errors() {
    for body in [
        "",
        "  \n ",
        "[]",
        "{}",
        "[{\"OBJECT_NAME\": ",
        "{\"error\": \"rate limited\"}",
        "No GP data found",
        "<html><body>Service unavailable</body></html>",
        "1é",
        "NAME\n1\n2",
    ] {
        assert!(
            DiscoveryPipeline::parse_discovery_response(body).is_err(),
            "{body:?} was accepted"
        );
    }
}

#[test]
fn tle_text_resynchronises_after_damage_and_accepts_two_line_files() {
    let (one, two) = tle_lines(7, "21239.50000000", 15.6);
    let (other_one, other_two) = tle_lines(8, "21239.50000000", 15.6);
    let bad_checksum = format!("{}x", &one[..68]);
    let text = format!(
        "FIRST\n{one}\n{two}\n\
         NO LINE TWO\n{one}\n\
         MIXED OBJECTS\n{one}\n{other_two}\n\
         BAD CHECKSUM\n{bad_checksum}\n{two}\n\
         0 PREFIXED\n{other_one}\n{other_two}\n\
         {one}\n{two}\n\
         DANGLING"
    );
    let feed = DiscoveryPipeline::parse_tle_text(&text);
    let accepted: Vec<_> = feed
        .accepted
        .iter()
        .map(|r| (r.name.as_deref(), r.elements.norad_cat_id))
        .collect();
    assert_eq!(
        accepted,
        [(Some("FIRST"), 7), (Some("PREFIXED"), 8), (None, 7)]
    );
    let rejected: Vec<_> = feed.rejected.iter().map(|r| r.record.as_str()).collect();
    assert_eq!(
        rejected,
        ["NO LINE TWO", "MIXED OBJECTS", "BAD CHECKSUM", "DANGLING"]
    );
}

/// A feed directory in the system temp folder, removed on drop.
struct FeedDir(std::path::PathBuf);

impl FeedDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("astrea-feed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.0.join(name), body).unwrap();
    }

    async fn sync(
        &self,
        repo: &SatelliteRepository,
    ) -> Result<astrea_sda_api::services::pipeline::GroupSyncResult, String> {
        let feed = FeedSource::Directory(self.0.clone());
        DiscoveryPipeline::sync_group_from(&feed, repo, CelesTrakGroup::Stations, 0.0, true).await
    }
}

impl Drop for FeedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_feed_without_valid_records_is_not_recorded_as_a_sync() {
    let repo = SatelliteRepository::new(None).await;
    let dir = FeedDir::new();
    assert!(dir.sync(&repo).await.unwrap_err().contains("No feed file"));

    for body in ["No GP data found", "[]", "[{\"NORAD_CAT_ID\": 5}]"] {
        dir.write("stations.json", body);
        assert!(dir.sync(&repo).await.is_err(), "{body}");
        assert_eq!(repo.get_pipeline_last_sync("stations").await.unwrap(), None);
    }
}

#[tokio::test]
async fn directory_sync_records_provenance_and_refreshes_cached_satellites() {
    let repo = SatelliteRepository::new(None).await;
    let dir = FeedDir::new();
    let too_big = omm_with("NORAD_CAT_ID", json!(340_000));
    dir.write("stations.json", &json!([omm(), too_big]).to_string());

    let result = dir.sync(&repo).await.unwrap();
    assert_eq!((result.synced_count, result.rejected_count), (1, 1));
    assert!(repo
        .get_pipeline_last_sync("stations")
        .await
        .unwrap()
        .is_some());

    let id = repo.list_satellites().await.unwrap()[0].id;
    let first = repo.get_satellite_by_id(id).await.unwrap();
    assert_eq!(first.norad_cat_id, 25544);
    assert_eq!(first.tle_source, "file:stations.json");

    let newer = omm_with("EPOCH", json!("2024-03-24T21:31:22.762752"));
    dir.write("stations.json", &json!([newer]).to_string());
    assert_eq!(dir.sync(&repo).await.unwrap().synced_count, 1);
    let second = repo.get_satellite_by_id(id).await.unwrap();
    assert!(second.tle_epoch > first.tle_epoch, "stale cached satellite");
    assert_eq!(repo.list_satellites().await.unwrap()[0], second);

    // The same file again changes nothing.
    assert_eq!(dir.sync(&repo).await.unwrap().synced_count, 0);
    assert_eq!(repo.get_satellite_by_id(id).await.unwrap(), second);

    dir.write("stations.tle", "ambiguous");
    assert!(dir.sync(&repo).await.unwrap_err().contains("Several"));
}

#[test]
fn feed_settings_are_validated() {
    let settings = |url: Option<&str>, dir: Option<&str>| {
        FeedSource::from_settings(url.map(String::from), dir.map(String::from))
    };
    let FeedSource::Http(default) = settings(None, Some("")).unwrap() else {
        panic!("default feed is not HTTP");
    };
    assert_eq!(default.host_str(), Some("celestrak.org"));
    assert_eq!(
        settings(None, Some("/srv/feeds")).unwrap(),
        FeedSource::Directory("/srv/feeds".into())
    );
    assert!(settings(Some("https://mirror/gp.php"), None).is_ok());
    assert!(settings(Some("ftp://mirror/gp.php"), None).is_err());
    assert!(settings(Some("mirror"), None).is_err());
    assert!(settings(Some("https://mirror/gp.php"), Some("/srv")).is_err());
}

#[test]
fn test_celestrak_group_parse_groups_defaults_and_validation() {
    // 1. Defaults / Curated
    assert_eq!(
        CelesTrakGroup::parse_groups("").unwrap(),
        CelesTrakGroup::CURATED.to_vec()
    );
    assert_eq!(
        CelesTrakGroup::parse_groups("curated").unwrap(),
        CelesTrakGroup::CURATED.to_vec()
    );
    assert_eq!(
        CelesTrakGroup::parse_groups("default").unwrap(),
        CelesTrakGroup::CURATED.to_vec()
    );

    // 2. All
    assert_eq!(
        CelesTrakGroup::parse_groups("all").unwrap(),
        CelesTrakGroup::ALL.to_vec()
    );

    // 3. Single groups & case insensitivity
    assert_eq!(
        CelesTrakGroup::parse_groups("Starlink").unwrap(),
        vec![CelesTrakGroup::Starlink]
    );
    assert_eq!(
        CelesTrakGroup::parse_groups("stations").unwrap(),
        vec![CelesTrakGroup::Stations]
    );
    assert_eq!(
        CelesTrakGroup::parse_groups("weather").unwrap(),
        vec![CelesTrakGroup::Weather]
    );

    // 4. Comma-separated list with deduplication
    assert_eq!(
        CelesTrakGroup::parse_groups("stations, visual, stations").unwrap(),
        vec![CelesTrakGroup::Stations, CelesTrakGroup::Visual]
    );

    // 5. Unknown group / typo error handling
    let err = CelesTrakGroup::parse_groups("sterlink").unwrap_err();
    assert!(
        err.contains("Unknown satellite group(s): 'sterlink'"),
        "Expected error message mentioning typo, got: {}",
        err
    );
    assert!(
        err.contains("Supported groups:"),
        "Expected error message listing supported groups, got: {}",
        err
    );
}

#[tokio::test]
async fn test_pipeline_sync_endpoint_validation_and_auth() {
    use astrea_sda_api::{create_router, repository::SatelliteRepository};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    let repo = SatelliteRepository::new(None).await;
    let app = create_router(repo);

    // 1. Login as admin
    let login_payload = json!({
        "email": "admin@astrea.local",
        "password": "password123"
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&login_payload).unwrap()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let auth_val: Value = serde_json::from_slice(&bytes).unwrap();
    let admin_token = auth_val["token"].as_str().unwrap();

    // 2. Calling with typo/invalid group -> Expect 400 Bad Request
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pipelines/sync?group=sterlink")
        .header("authorization", format!("Bearer {}", admin_token))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let err_body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err_body["status"], 400);
    assert!(err_body["error"]
        .as_str()
        .unwrap()
        .contains("Unknown satellite group(s): 'sterlink'"));
}

#[tokio::test]
async fn test_pipeline_sync_freshness_anti_spam_and_force() {
    use astrea_sda_api::{create_router, repository::SatelliteRepository};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{json, Value};
    use tower::ServiceExt;

    let repo = SatelliteRepository::new(None).await;

    // Simulate that group 'stations' was synced previously
    repo.record_pipeline_sync("stations", 20).await.unwrap();

    let app = create_router(repo);

    // 1. Admin login
    let login_payload = json!({
        "email": "admin@astrea.local",
        "password": "password123"
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&login_payload).unwrap()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let auth_val: Value = serde_json::from_slice(&bytes).unwrap();
    let admin_token = auth_val["token"].as_str().unwrap();

    // 2. Query sync with max_age_hours=12.0 -> Should skip CelesTrak call because 1h < 12h
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pipelines/sync?group=stations&max_age_hours=12")
        .header("authorization", format!("Bearer {}", admin_token))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let res_json: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(res_json["syncedCount"], 0);
    assert_eq!(res_json["maxAgeHours"], 12.0);
    assert_eq!(res_json["force"], false);
    assert_eq!(res_json["groups"][0]["status"], "fresh");
    assert_eq!(res_json["groups"][0]["syncedCount"], 0);
    assert!(res_json["message"].as_str().unwrap().contains("up-to-date"));
    assert!(res_json["message"]
        .as_str()
        .unwrap()
        .contains("skipped to prevent spam"));
}

#[test]
fn sync_settings_have_defaults_and_refuse_bad_values() {
    use astrea_sda_api::services::pipeline::SyncSettings;
    let parse = |vars: &'static [(&str, &str)]| {
        SyncSettings::from_lookup(|key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.to_string())
        })
    };

    let defaults = parse(&[]).unwrap();
    assert_eq!(defaults.max_age_hours, 6.0);
    assert_eq!(defaults.groups, CelesTrakGroup::CURATED.to_vec());

    let set = parse(&[
        ("DISCOVERY_SYNC_GROUPS", "stations"),
        ("PIPELINE_MAX_AGE_HOURS", "0.5"),
    ])
    .unwrap();
    assert_eq!((set.groups.len(), set.max_age_hours), (1, 0.5));

    for (name, vars) in [
        (
            "DISCOVERY_SYNC_GROUPS",
            &[("DISCOVERY_SYNC_GROUPS", "stattions")][..],
        ),
        (
            "PIPELINE_MAX_AGE_HOURS",
            &[("PIPELINE_MAX_AGE_HOURS", "six")][..],
        ),
        (
            "PIPELINE_MAX_AGE_HOURS",
            &[("PIPELINE_MAX_AGE_HOURS", "NaN")][..],
        ),
        (
            "PIPELINE_MAX_AGE_HOURS",
            &[("PIPELINE_MAX_AGE_HOURS", "-1")][..],
        ),
    ] {
        let error = parse(vars).unwrap_err();
        assert!(error.starts_with(name), "{error}");
    }
}
