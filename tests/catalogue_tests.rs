//! Identity, ordering and history rules of the catalogue. Every rule runs against the in-memory
//! provider, and against PostgreSQL when `ASTREA_TEST_POSTGRES_URL` names a scratch database
//! (`cargo test --test catalogue_tests -- --ignored`). That database is modified.

mod common;

use astrea_sda_api::{
    auth::create_jwt_token,
    cache::TieredCache,
    create_router,
    error::AppError,
    models::{CreateSatelliteDto, Satellite, UpdateSatelliteDto},
    repository::{
        ElementSet, MemoryDataProvider, NamedElementSet, PostgresDataProvider, Provenance,
        SatelliteRepository, UpsertOutcome,
    },
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::tle_lines;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

const DAY_1: &str = "21239.50000000";
const DAY_2: &str = "21240.50000000";
const DAY_3: &str = "21241.50000000";

async fn repository(
    provider: Arc<dyn astrea_sda_api::repository::DataProvider>,
) -> SatelliteRepository {
    SatelliteRepository::with_provider(
        provider,
        TieredCache::new(None, Duration::from_secs(300)).await,
    )
}

async fn memory() -> SatelliteRepository {
    repository(Arc::new(MemoryDataProvider::new())).await
}

fn record(name: Option<&str>, norad: u32, epoch: &str, mean_motion: f64) -> NamedElementSet {
    let (one, two) = tle_lines(norad, epoch, mean_motion);
    NamedElementSet {
        name: name.map(String::from),
        elements: ElementSet::parse(&one, &two).unwrap(),
    }
}

async fn upsert(repo: &SatelliteRepository, records: Vec<NamedElementSet>) -> UpsertOutcome {
    repo.batch_upsert_satellites(records, &Provenance::now("feed"), 500)
        .await
        .unwrap()
}

async fn find(repo: &SatelliteRepository, norad: u32) -> Satellite {
    let all = repo.list_satellites().await.unwrap();
    let mut matching = all.iter().filter(|s| s.norad_cat_id == norad);
    let satellite = matching
        .next()
        .expect("object is not in the catalogue")
        .clone();
    assert!(matching.next().is_none(), "object {norad} is stored twice");
    satellite
}

fn dto(name: &str, norad: u32, epoch: &str) -> CreateSatelliteDto {
    let (line_one, line_two) = tle_lines(norad, epoch, 15.6);
    CreateSatelliteDto {
        name: name.to_string(),
        line_one,
        line_two,
    }
}

fn patch(name: Option<&str>, one: Option<&str>, two: Option<&str>) -> UpdateSatelliteDto {
    UpdateSatelliteDto {
        name: name.map(String::from),
        line_one: one.map(String::from),
        line_two: two.map(String::from),
    }
}

/// Objects sharing a name stay separate, and a renamed object stays the same object.
async fn identity_is_the_catalogue_number(repo: &SatelliteRepository, base: u32) {
    let debris = |norad| record(Some("FENGYUN 1C DEB"), norad, DAY_1, 15.6);
    let outcome = upsert(repo, vec![debris(base), debris(base + 1)]).await;
    assert_eq!(outcome.inserted, 2);
    let first = find(repo, base).await;
    assert_ne!(first.id, find(repo, base + 1).await.id);
    assert_eq!(first.tle_source, "feed");

    let renamed = record(Some("RENAMED"), base, DAY_2, 15.6);
    assert_eq!(upsert(repo, vec![renamed]).await.updated, 1);
    let after = find(repo, base).await;
    assert_eq!((after.id, after.name.as_str()), (first.id, "RENAMED"));

    // A two-line feed has no name to offer and must not erase the stored one.
    assert_eq!(
        upsert(repo, vec![record(None, base, DAY_3, 15.6)])
            .await
            .updated,
        1
    );
    assert_eq!(find(repo, base).await.name, "RENAMED");
    upsert(repo, vec![record(None, base + 2, DAY_1, 15.6)]).await;
    assert_eq!(
        find(repo, base + 2).await.name,
        format!("NORAD {}", base + 2)
    );

    assert!(matches!(
        repo.create_satellite(dto("COPY", base, DAY_1)).await,
        Err(AppError::BadRequest(_))
    ));
}

/// Older element sets never become current, and repeats change nothing.
async fn newest_epoch_wins(repo: &SatelliteRepository, norad: u32) {
    let old = || record(Some("SAT"), norad, DAY_1, 15.6);
    let new = || record(Some("SAT"), norad, DAY_2, 15.7);
    assert_eq!(upsert(repo, vec![new()]).await.inserted, 1);
    let stored = find(repo, norad).await;

    let outcome = upsert(repo, vec![old()]).await;
    assert_eq!((outcome.stale, outcome.changed()), (1, 0));
    assert_eq!(find(repo, norad).await, stored);

    let outcome = upsert(repo, vec![new()]).await;
    assert_eq!((outcome.unchanged, outcome.changed()), (1, 0));
    assert_eq!(repo.get_satellite_by_id(stored.id).await.unwrap(), stored);

    // The older set was still worth keeping, once per epoch and in epoch order.
    upsert(repo, vec![old()]).await;
    assert_eq!(
        repo.list_tle_history(stored.id).await.unwrap(),
        [old().elements.tle, new().elements.tle]
    );

    // A correction for the same epoch replaces the element set and its history row.
    let corrected = || record(Some("SAT"), norad, DAY_2, 15.71);
    assert_eq!(upsert(repo, vec![corrected()]).await.updated, 1);
    assert_eq!(
        repo.list_tle_history(stored.id).await.unwrap(),
        [old().elements.tle, corrected().elements.tle]
    );
    assert_eq!(
        repo.get_satellite_by_id(stored.id).await.unwrap().tle,
        corrected().elements.tle,
        "cached satellite survived the batch"
    );
}

async fn updates_take_whole_matching_element_sets(repo: &SatelliteRepository, norad: u32) {
    let created = repo
        .create_satellite(dto("SAT", norad, DAY_2))
        .await
        .unwrap();
    assert_eq!(
        (created.norad_cat_id, created.tle_source.as_str()),
        (norad, "api")
    );
    let (stored_one, stored_two) = tle_lines(norad, DAY_2, 15.6);
    let (one, two) = tle_lines(norad, DAY_3, 15.7);
    let (older_one, older_two) = tle_lines(norad, DAY_1, 15.6);
    let (other_one, other_two) = tle_lines(norad + 1, DAY_3, 15.7);

    for (line_one, line_two, why) in [
        (Some(&one), None, "line 1 alone"),
        (None, Some(&two), "line 2 alone"),
        (
            Some(&one),
            Some(&stored_two),
            "new line 1 with stored line 2",
        ),
        (
            Some(&stored_one),
            Some(&two),
            "stored line 1 with new line 2",
        ),
        (Some(&one), Some(&other_two), "two objects"),
        (Some(&other_one), Some(&other_two), "another object"),
        (Some(&older_one), Some(&older_two), "older epoch"),
    ] {
        let dto = patch(
            None,
            line_one.map(String::as_str),
            line_two.map(String::as_str),
        );
        let result = repo.update_satellite_by_id(created.id, dto).await;
        assert!(
            matches!(result, Err(AppError::BadRequest(_))),
            "{why}: {result:?}"
        );
    }
    assert_eq!(repo.get_satellite_by_id(created.id).await.unwrap(), created);

    let same = patch(Some("SAT"), Some(&stored_one), Some(&stored_two));
    let unchanged = repo.update_satellite_by_id(created.id, same).await.unwrap();
    assert_eq!(unchanged, created);

    let renamed = repo
        .update_satellite_by_id(created.id, patch(Some("NEW NAME"), None, None))
        .await
        .unwrap();
    assert_eq!(
        (renamed.name.as_str(), &renamed.tle),
        ("NEW NAME", &created.tle)
    );

    let updated = repo
        .update_satellite_by_id(created.id, patch(None, Some(&one), Some(&two)))
        .await
        .unwrap();
    assert!(updated.tle_epoch > created.tle_epoch);
    assert_eq!(repo.get_satellite_by_id(created.id).await.unwrap(), updated);
    assert_eq!(repo.list_tle_history(created.id).await.unwrap().len(), 2);

    let missing = repo
        .update_satellite_by_id(Uuid::new_v4(), patch(Some("X"), None, None))
        .await;
    assert!(matches!(missing, Err(AppError::NotFound)));
}

async fn deletion_removes_object_and_history(repo: &SatelliteRepository, norad: u32) {
    let created = repo
        .create_satellite(dto("SAT", norad, DAY_1))
        .await
        .unwrap();
    repo.delete_satellite_by_id(created.id).await.unwrap();
    assert!(matches!(
        repo.get_satellite_by_id(created.id).await,
        Err(AppError::NotFound)
    ));
    assert!(repo.list_tle_history(created.id).await.is_err());
    repo.create_satellite(dto("SAT", norad, DAY_1))
        .await
        .unwrap();
}

/// Overlapping syncs in opposite orders neither duplicate objects nor lose the newest epoch.
async fn concurrent_syncs_agree(repo: &SatelliteRepository, base: u32) {
    let epochs = [DAY_1, DAY_3, DAY_2, DAY_3, DAY_1, DAY_2];
    let syncs: Vec<_> = epochs
        .into_iter()
        .enumerate()
        .map(|(i, epoch)| {
            let repo = repo.clone();
            tokio::spawn(async move {
                let mut records: Vec<_> = (base..base + 50)
                    .map(|norad| record(Some("SAT"), norad, epoch, 15.6))
                    .collect();
                if i % 2 == 1 {
                    records.reverse();
                }
                upsert(&repo, records).await
            })
        })
        .collect();
    let mut inserted = 0;
    for sync in syncs {
        inserted += sync.await.unwrap().inserted;
    }
    assert_eq!(inserted, 50);

    let newest = ElementSet::parse(
        &tle_lines(base, DAY_3, 15.6).0,
        &tle_lines(base, DAY_3, 15.6).1,
    )
    .unwrap()
    .epoch;
    for norad in base..base + 50 {
        let satellite = find(repo, norad).await;
        assert_eq!(satellite.tle_epoch, newest);
        assert_eq!(repo.list_tle_history(satellite.id).await.unwrap().len(), 3);
    }
}

#[tokio::test]
async fn memory_identity() {
    identity_is_the_catalogue_number(&memory().await, 100).await;
}

#[tokio::test]
async fn memory_ordering() {
    newest_epoch_wins(&memory().await, 100).await;
}

#[tokio::test]
async fn memory_updates() {
    updates_take_whole_matching_element_sets(&memory().await, 100).await;
}

#[tokio::test]
async fn memory_deletion() {
    deletion_removes_object_and_history(&memory().await, 100).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_concurrency() {
    concurrent_syncs_agree(&memory().await, 100).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs ASTREA_TEST_POSTGRES_URL"]
async fn postgres_follows_the_same_rules() {
    let url = std::env::var("ASTREA_TEST_POSTGRES_URL").expect("ASTREA_TEST_POSTGRES_URL");
    // Starting twice proves that applied migrations are recognised.
    PostgresDataProvider::connect(&url).await.unwrap();
    let provider = Arc::new(PostgresDataProvider::connect(&url).await.unwrap());
    sqlx::query("TRUNCATE satellites CASCADE")
        .execute(&sqlx::PgPool::connect(&url).await.unwrap())
        .await
        .unwrap();

    let repo = repository(provider).await;
    identity_is_the_catalogue_number(&repo, 100).await;
    newest_epoch_wins(&repo, 200).await;
    updates_take_whole_matching_element_sets(&repo, 300).await;
    deletion_removes_object_and_history(&repo, 400).await;
    concurrent_syncs_agree(&repo, 500).await;
    schema_failure_is_an_error(&url).await;
}

async fn schema_failure_is_an_error(url: &str) {
    let pool = sqlx::PgPool::connect(url).await.unwrap();
    // A checksum that differs from the shipped file stands for a schema this build does not know.
    let tamper = "UPDATE _sqlx_migrations SET checksum = sha384(checksum) WHERE version = $1";
    let (version, checksum): (i64, Vec<u8>) = sqlx::query_as(
        "SELECT version, checksum FROM _sqlx_migrations ORDER BY version DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(tamper)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    let result = PostgresDataProvider::connect(url).await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $2 WHERE version = $1")
        .bind(version)
        .bind(checksum)
        .execute(&pool)
        .await
        .unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn invalid_element_sets_are_not_created() {
    let repo = memory().await;
    let valid = dto("SAT", 100, DAY_1);
    let with = |f: &dyn Fn(&mut CreateSatelliteDto)| {
        let mut dto = dto("SAT", 100, DAY_1);
        f(&mut dto);
        dto
    };
    for (bad, why) in [
        (with(&|d| d.name = "  ".into()), "blank name"),
        (with(&|d| d.line_one = String::new()), "empty line"),
        (with(&|d| d.line_one = "é".repeat(40)), "non-ASCII line"),
        (with(&|d| d.line_two.truncate(68)), "missing checksum"),
        (
            with(&|d| d.line_two.replace_range(68..69, "x")),
            "bad checksum",
        ),
        (with(&|d| d.line_two = dto_line_two(101)), "two objects"),
        (dto("SAT", 0, DAY_1), "catalogue number 0"),
        (dto("SAT", 100, "55001.00000000"), "future epoch"),
    ] {
        let result = repo.create_satellite(bad).await;
        assert!(
            matches!(result, Err(AppError::BadRequest(_))),
            "{why}: {result:?}"
        );
    }
    assert!(repo.list_satellites().await.unwrap().is_empty());
    repo.create_satellite(valid).await.unwrap();
}

fn dto_line_two(norad: u32) -> String {
    tle_lines(norad, DAY_1, 15.6).1
}

async fn call(
    repo: &SatelliteRepository,
    method: &str,
    uri: String,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let (token, _) = create_jwt_token("tester", "editor", 600).unwrap();
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = create_router(repo.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Element sets whose mean motion steps from 15.6 to 15.5 rev/day, an 18 km raise.
#[tokio::test]
async fn maneuver_endpoints_use_the_stored_history() {
    let repo = memory().await;
    upsert(&repo, vec![record(Some("SAT"), 100, DAY_1, 15.6)]).await;
    let id = find(&repo, 100).await.id;
    let maneuvers = format!("/v1/satellites/{id}/maneuvers");
    let anomalies = format!("/v1/satellites/{id}/detect-anomalies");

    for (method, uri) in [("GET", &maneuvers), ("POST", &anomalies)] {
        let (status, body) = call(&repo, method, uri.clone(), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {body}");
        assert!(body.to_string().contains("two epochs"), "{body}");
    }

    upsert(&repo, vec![record(Some("SAT"), 100, DAY_2, 15.5)]).await;
    let (status, body) = call(&repo, "GET", maneuvers, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tleEpochsAnalyzed"], 2);
    // Two epochs cannot separate drag from a burn, so the 18 km raise is undetermined.
    assert_eq!(body["totalManeuversDetected"], 0);
    assert_eq!(body["maneuvers"].as_array().unwrap().len(), 0);
    let undetermined = body["undeterminedWindows"].as_array().unwrap();
    assert_eq!(undetermined.len(), 1);
    assert!(
        undetermined[0]["semiMajorAxisChangeKm"]
            .as_f64()
            .unwrap()
            .abs()
            > 1.0,
        "{body}"
    );
    let (status, body) = call(&repo, "POST", anomalies, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["residualHistory"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn satellite_responses_expose_identity_and_provenance() {
    let repo = memory().await;
    upsert(&repo, vec![record(Some("SAT"), 100, DAY_1, 15.6)]).await;
    let id = find(&repo, 100).await.id;
    let (status, body) = call(&repo, "GET", format!("/v1/satellites/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["noradCatId"], 100);
    assert_eq!(body["tleEpoch"], "2021-08-27T12:00:00Z");
    assert_eq!(body["tleSource"], "feed");
    assert!(body["tleFetchedAt"].is_string());

    let one_line = serde_json::json!({ "tleLineOne": tle_lines(100, DAY_2, 15.6).0 });
    let (status, body) = call(
        &repo,
        "PATCH",
        format!("/v1/satellites/{id}"),
        Some(one_line),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
