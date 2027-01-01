//! The Supabase provider against a loopback PostgREST stand-in.

mod common;

use astrea_sda_api::{
    error::AppError,
    models::Satellite,
    repository::{DataProvider, ElementSet, NamedElementSet, Provenance, SupabaseDataProvider},
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use common::tle_lines;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Rows per page, below what the provider asks for, as a server-side `max-rows` does.
const SERVER_PAGE: usize = 2;

type Rows = Arc<Mutex<Vec<Value>>>;
type Params = Query<HashMap<String, String>>;

fn matches(row: &Value, params: &HashMap<String, String>) -> bool {
    let text = |column: &str| match &row[column] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    params.iter().all(|(column, filter)| {
        let Some((op, value)) = filter.split_once('.') else {
            return true;
        };
        let time = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
        match (column.as_str(), op) {
            ("order" | "limit" | "select", _) => true,
            (_, "eq") => text(column) == value,
            (_, "gt") => text(column).as_str() > value,
            (_, "lte") => time(&text(column)) <= time(value),
            (_, "in") => value
                .trim_matches(['(', ')'])
                .split(',')
                .any(|v| v.trim_matches('"') == text(column)),
            _ => panic!("unexpected filter {column}={filter}"),
        }
    })
}

async fn select(State(rows): State<Rows>, Query(params): Params) -> Json<Vec<Value>> {
    let mut found: Vec<Value> = rows.lock().unwrap().clone();
    found.retain(|row| matches(row, &params));
    found.sort_by_key(|row| row["id"].as_str().unwrap().to_string());
    found.truncate(SERVER_PAGE);
    Json(found)
}

async fn insert(State(rows): State<Rows>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let new = match body {
        Value::Array(new) => new,
        one => vec![one],
    };
    rows.lock().unwrap().extend(new.clone());
    (StatusCode::CREATED, Json(Value::from(new)))
}

async fn update(
    State(rows): State<Rows>,
    Query(params): Params,
    Json(body): Json<Value>,
) -> Json<Vec<Value>> {
    let mut changed = Vec::new();
    for row in rows.lock().unwrap().iter_mut() {
        if matches(row, &params) {
            *row = body.clone();
            changed.push(row.clone());
        }
    }
    Json(changed)
}

async fn serve(app: Router) -> SupabaseDataProvider {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    SupabaseDataProvider::new(url, "key".to_string())
}

fn record(norad: u32, epoch: &str) -> NamedElementSet {
    let (one, two) = tle_lines(norad, epoch, 15.6);
    NamedElementSet {
        name: Some(format!("SAT {norad}")),
        elements: ElementSet::parse(&one, &two).unwrap(),
    }
}

#[tokio::test]
async fn an_outage_is_an_error_not_an_empty_or_missing_result() {
    let failing = Router::new().fallback(|| async {
        (
            StatusCode::BAD_GATEWAY,
            "upstream secret: relation not found",
        )
    });
    let provider = serve(failing).await;
    let prov = Provenance::now("test");
    let id = Uuid::new_v4();
    let elements = record(5, "21239.50000000").elements;

    let errors: Vec<AppError> = vec![
        provider.list_satellites().await.unwrap_err(),
        provider.get_satellite(id).await.unwrap_err(),
        provider.list_tle_history(id).await.unwrap_err(),
        provider.delete_satellite(id).await.unwrap_err(),
        provider
            .create_satellite("SAT".to_string(), elements.clone(), &prov)
            .await
            .unwrap_err(),
        provider
            .add_tle_history(id, elements, &prov)
            .await
            .unwrap_err(),
        provider
            .batch_upsert_satellites(vec![record(5, "21239.50000000")], &prov)
            .await
            .unwrap_err(),
    ];
    for error in errors {
        assert!(
            matches!(&error, AppError::ServiceUnavailable(m) if !m.contains("secret")),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn lists_past_the_server_page_and_upserts_by_catalogue_number() {
    let rows = Rows::default();
    let history = Rows::default();
    let app = Router::new()
        .route(
            "/rest/v1/satellites",
            get(select)
                .post(insert)
                .patch(update)
                .with_state(rows.clone()),
        )
        .route(
            "/rest/v1/tle_history",
            get(select).post(insert).with_state(history.clone()),
        );
    let provider = serve(app).await;
    let prov = Provenance::now("test");
    let upsert = |records| provider.batch_upsert_satellites(records, &prov);

    // The same object twice in one feed is stored once, with its newest epoch.
    let mut feed: Vec<_> = (1..=5).map(|n| record(n, "21239.50000000")).collect();
    feed.push(record(3, "21240.50000000"));
    assert_eq!(upsert(feed).await.unwrap().inserted, 5);
    let all: Vec<Satellite> = provider.list_satellites().await.unwrap();
    assert_eq!(all.len(), 5);
    let get = |all: &[Satellite], norad| {
        all.iter()
            .find(|s| s.norad_cat_id == norad)
            .unwrap()
            .clone()
    };
    assert_eq!(get(&all, 3).tle, record(3, "21240.50000000").elements.tle);

    let outcome = upsert(vec![
        record(1, "21241.50000000"),
        record(3, "21239.50000000"),
    ])
    .await
    .unwrap();
    assert_eq!((outcome.updated, outcome.stale), (1, 1));
    assert_eq!(outcome.changed_ids, [get(&all, 1).id]);
    let after = provider.list_satellites().await.unwrap();
    assert_eq!(after.len(), 5);
    assert!(get(&after, 1).tle_epoch > get(&all, 1).tle_epoch);
    assert_eq!(get(&after, 3), get(&all, 3));
    assert_eq!(
        history.lock().unwrap()[0]["satellite_id"],
        json!(get(&all, 3).id)
    );

    let duplicate = provider
        .create_satellite("COPY".into(), record(2, "21241.50000000").elements, &prov)
        .await;
    assert!(matches!(duplicate, Err(AppError::BadRequest(_))));
}
