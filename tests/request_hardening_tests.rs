//! No viewer request may crash the process, dodge a cost gate, or get a 500/404 for what is
//! really bad input or an empty result.
mod common;

use astrea_sda_api::{
    auth::jwt::create_jwt_token, create_router, models::CreateSatelliteDto,
    repository::SatelliteRepository,
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use chrono::{Datelike, Timelike, Utc};
use serde_json::{json, Value};
use tower::ServiceExt;

const LINE_1: &str = "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996";
const LINE_2: &str = "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012";
/// A newer element set of the same satellite: one revolution (1 / 15.49814442 day) later and,
/// with `LINE_2_MOVED`, half a revolution further along, so every result at `EPOCH` changes.
const LINE_1_LATER: &str = "1 25544U 98067A   24083.96131509  .00014815  00000+0  26815-3 0  9996";
const LINE_2_MOVED: &str = "2 25544  51.6416 195.9189 0004543  98.7845  81.3938 15.49814442445012";
const EPOCH: &str = "2024-03-24T12:00:00Z";
/// Overflows chrono if anything is added to it.
const LAST_INSTANT: &str = "%2B262142-12-31T23:59:59Z";

fn with_checksum(line: &str) -> String {
    let body = &line[..68];
    let sum: u32 = body
        .chars()
        .map(|c| c.to_digit(10).unwrap_or(u32::from(c == '-')))
        .sum();
    format!("{body}{}", sum % 10)
}

/// `LINE_1` with today's epoch, for routes that always start from the current time.
fn line_1_now() -> String {
    let now = Utc::now();
    let day = f64::from(now.ordinal()) + f64::from(now.num_seconds_from_midnight()) / 86_400.0;
    with_checksum(&format!(
        "{}{:02}{day:012.8}{}",
        &LINE_1[..18],
        now.year() % 100,
        &LINE_1[32..]
    ))
}

struct Api {
    app: Router,
    repo: SatelliteRepository,
    token: String,
}

impl Api {
    async fn new(role: &str) -> Self {
        let repo = SatelliteRepository::new(None).await;
        Self {
            app: create_router(repo.clone()),
            repo,
            token: create_jwt_token("hardening-user", role, 3600).unwrap().0,
        }
    }

    async fn add(&self, name: &str, line_one: &str) -> String {
        let satellite = self
            .repo
            .create_satellite(CreateSatelliteDto {
                name: name.into(),
                line_one: line_one.into(),
                line_two: LINE_2.into(),
            })
            .await
            .unwrap();
        satellite.id.to_string()
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.call("GET", uri, None).await
    }

    async fn assert_all_bad(&self, uris: &[String]) {
        let mut wrong = vec![];
        for uri in uris {
            let (status, body) = self.get(uri).await;
            if status != StatusCode::BAD_REQUEST {
                wrong.push(format!("{status} {uri}: {:.120}", body.to_string()));
            }
        }
        assert!(wrong.is_empty(), "expected 400:\n{}", wrong.join("\n"));
    }
}

#[tokio::test]
async fn timestamps_outside_the_sane_window_are_400() {
    let api = Api::new("viewer").await;
    let id = api.add("ISS", LINE_1).await;
    let sat = format!("/v1/satellites/{id}");
    let at = "lat=0&lon=0";
    let mut uris = vec![];
    for t in [LAST_INSTANT, "1956-12-31T23:59:59Z", "2200-01-01T00:00:00Z"] {
        uris.extend([
            format!("{sat}/groundtrack?start_time={t}"),
            format!("{sat}/passes?{at}&start_time={t}"),
            format!("{sat}/illumination?{at}&time={t}"),
            format!("{sat}/doppler?{at}&center_freq_hz=1e9&time={t}"),
            format!("{sat}/relative-motion?target_id={id}&time={t}"),
            format!("{sat}/state?epoch={t}"),
            format!("/v1/satellites/overhead?{at}&time={t}"),
        ]);
    }
    api.assert_all_bad(&uris).await;
}

#[tokio::test]
async fn every_observer_route_rejects_bad_coordinates() {
    let api = Api::new("viewer").await;
    let id = api.add("ISS", LINE_1).await;
    let sat = format!("/v1/satellites/{id}");
    let mut uris = vec![];
    for (lat, lon, alt_m) in [
        ("90.1", "0", "0"),
        ("NaN", "0", "0"),
        ("0", "-180.1", "0"),
        ("0", "inf", "0"),
        ("0", "0", "NaN"),
        ("0", "0", "100001"),
        ("0", "0", "-501"),
    ] {
        let at = format!("lat={lat}&lon={lon}");
        uris.extend([
            format!("/v1/satellites/overhead?{at}&alt={alt_m}"),
            format!("{sat}/next-visible?{at}&alt={alt_m}"),
            format!("{sat}/passes?{at}&alt={alt_m}"),
            format!("{sat}/illumination?{at}&alt={alt_m}"),
            format!("{sat}/doppler?{at}&center_freq_hz=1e9&alt={alt_m}"),
            format!("/v1/transits/solar?{at}&alt={alt_m}"),
            format!("/v1/transits/lunar?{at}&alt={alt_m}"),
        ]);
    }
    api.assert_all_bad(&uris).await;

    for observer in [
        json!({"observerLatDeg": 91.0, "observerLonDeg": 0.0}),
        json!({"observerLatDeg": 0.0, "observerLonDeg": 181.0}),
        json!({"observerLatDeg": 0.0, "observerLonDeg": 0.0, "observerAltM": 1e9}),
    ] {
        let mut body = json!({
            "sourceFrame": "ECEF_WGS84", "targetFrame": "TOPOCENTRIC_SEZ", "epoch": EPOCH,
            "position": [7000.0, 0.0, 0.0],
        });
        let frames = api
            .call(
                "POST",
                "/v1/satellites/transforms/frames",
                Some(body.clone()),
            )
            .await;
        // Guards the test itself: a 422 would mean the payload no longer parses.
        assert_ne!(frames.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", frames.1);
        body.as_object_mut()
            .unwrap()
            .extend(observer.as_object().unwrap().clone());
        let (status, reply) = api
            .call("POST", "/v1/satellites/transforms/frames", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{observer}: {reply}");
    }
}

#[tokio::test]
async fn out_of_range_and_unknown_parameters_are_400_not_clamped_or_ignored() {
    let api = Api::new("viewer").await;
    let id = api.add("ISS", LINE_1).await;
    let sat = format!("/v1/satellites/{id}");
    let at = "lat=0&lon=0";
    let uris = [
        // Cost gate
        "/v1/conjunctions/search?duration_hours=0".into(),
        "/v1/conjunctions/search?duration_hours=-5".into(),
        "/v1/conjunctions/search?duration_hours=73".into(),
        "/v1/conjunctions/search?max_distance_km=1e9".into(),
        "/v1/conjunctions/search?max_distance_km=inf".into(),
        "/v1/conjunctions/search?max_distance_km=NaN".into(),
        "/v1/conjunctions/search?max_distance_km=0".into(),
        // 307445734561825861 * 60 wraps to 44 s in 64-bit arithmetic
        format!("{sat}/groundtrack?duration_minutes=307445734561825861"),
        format!("{sat}/groundtrack?step_seconds=301"),
        format!("{sat}/relative-motion?target_id={id}&duration_minutes=307445734561825861"),
        format!("{sat}/relative-motion?target_id={id}&duration_minutes=1441"),
        format!("{sat}/relative-motion?target_id={id}&duration_minutes=5&step_seconds=1"),
        format!("{sat}/passes?{at}&duration_days=15"),
        format!("{sat}/passes?{at}&duration_days=0"),
        format!("{sat}/passes?{at}&threshold_deg=90"),
        format!("{sat}/next-visible?{at}&threshold_deg=NaN"),
        format!("{sat}/doppler?{at}&center_freq_hz=inf"),
        format!("/v1/transits/solar?{at}&durationDays=31"),
        format!("/v1/transits/lunar?{at}&maxAngularSeparationDeg=NaN"),
        "/v1/satellites/decay-watch?limit=501".into(),
        "/v1/satellites/decay-watch?limit=0".into(),
        "/v1/satellites/decay-watch?max_perigee_km=NaN".into(),
        // Unknown names and formats
        format!("/v1/transits/solar?{at}&duration_days=1"),
        format!("{sat}/passes?{at}&durationDays=1"),
        // `alt` is metres and 100 is in range. The retired name must not be accepted.
        format!("{sat}/doppler?{at}&center_freq_hz=1e9&time={EPOCH}&alt_km=100"),
        format!("{sat}/groundtrack?format=kml"),
        format!("{sat}/passes?{at}&format=geojson"),
    ];
    api.assert_all_bad(&uris).await;
}

#[tokio::test]
async fn conjunction_search_over_the_cost_limit_is_422_naming_the_limit() {
    let api = Api::new("viewer").await;
    // One catalogue entry per object, so every satellite needs its own number.
    for i in 0..1600 {
        let number =
            |line: &str| with_checksum(&format!("{}{:05}{}", &line[..2], 40_000 + i, &line[7..]));
        let dto = CreateSatelliteDto {
            name: format!("S{i}"),
            line_one: number(LINE_1),
            line_two: number(LINE_2),
        };
        api.repo.create_satellite(dto).await.unwrap();
    }
    let (status, body) = api.get("/v1/conjunctions/search").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("20000ms"),
        "{body}"
    );
}

#[tokio::test]
async fn no_pass_and_nothing_overhead_are_200_with_nulls() {
    let api = Api::new("viewer").await;
    let nothing = json!({"satellite": null, "elevation": null, "skipped": []});

    let uri = format!("/v1/satellites/overhead?lat=0&lon=0&time={EPOCH}");
    assert_eq!(api.get(&uri).await, (StatusCode::OK, nothing.clone()));

    // A 51.6 degree orbit at ~420 km never rises at the pole.
    let id = api.add("ISS", &line_1_now()).await;
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    let uri = format!("/v1/satellites/overhead?lat=90&lon=0&time={now}");
    assert_eq!(api.get(&uri).await, (StatusCode::OK, nothing));

    let (status, body) = api
        .get(&format!("/v1/satellites/{id}/next-visible?lat=90&lon=0"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["satelliteId"], json!(id));
    for key in [
        "passTime",
        "bestVisibleTime",
        "elevationDeg",
        "azimuthDeg",
        "rangeKm",
    ] {
        assert!(body[key].is_null(), "{key} in {body}");
    }

    // A 51.6 degree orbit does rise at latitude 40, but optical visibility depends on the
    // date. This route always starts at the current time, so the assertion is the response
    // shape: a pass and its best instant are present together or not at all.
    let (status, body) = api
        .get(&format!("/v1/satellites/{id}/next-visible?lat=40&lon=0"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["passTime"].is_null(),
        body["bestVisibleTime"].is_null(),
        "{body}"
    );
}

fn scene(layer: Value) -> Value {
    json!({"start": EPOCH, "durationHours": 1.0, "stepSeconds": 60, "layers": [layer]})
}

#[tokio::test]
async fn scenes_validate_layers_format_and_sample_count() {
    let api = Api::new("viewer").await;
    let id = api.add("ISS", LINE_1).await;
    let track = |label: String| json!({"type": "groundtrack", "satelliteId": id, "label": label});
    let passes = |lat: f64, min_elevation: f64| {
        json!({"type": "passes", "satelliteId": id, "minElevation": min_elevation,
               "observer": {"lat": lat, "lon": 0.0}})
    };
    let conjunction = |km: f64| json!({"type": "conjunction", "primaryId": id, "secondaryId": id, "maxDistanceKm": km});

    let (status, body) = api
        .call("POST", "/v1/scenes", Some(scene(track("x".repeat(128)))))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 20 h at 36 s is 2,000 steps but 2,001 samples, one more than the engine takes.
    let mut one_too_many = scene(track("ISS".into()));
    one_too_many["durationHours"] = json!(20.0);
    one_too_many["stepSeconds"] = json!(36);
    let mut far_future = scene(track("ISS".into()));
    far_future["start"] = json!("+262142-12-31T23:59:59Z");

    for (uri, body) in [
        ("/v1/scenes", scene(track("x".repeat(129)))),
        ("/v1/scenes", scene(passes(91.0, 10.0))),
        ("/v1/scenes", scene(passes(0.0, 90.0))),
        ("/v1/scenes", scene(conjunction(1e9))),
        ("/v1/scenes", scene(conjunction(-1.0))),
        ("/v1/scenes", one_too_many),
        ("/v1/scenes", far_future),
        ("/v1/scenes?format=gltf", scene(track("ISS".into()))),
    ] {
        let (status, reply) = api.call("POST", uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body}: {reply}");
    }
}

#[tokio::test]
async fn scenes_require_the_viewer_role() {
    let api = Api::new("guest").await;
    let id = api.add("ISS", LINE_1).await;
    let body = scene(json!({"type": "groundtrack", "satelliteId": id}));
    let (status, reply) = api.call("POST", "/v1/scenes", Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
}

#[tokio::test]
async fn sensor_requests_are_bounded_and_repeated_satellites_count_once() {
    let api = Api::new("viewer").await;
    let id = api.add("ISS", LINE_1).await;
    let sensor = |extra: Value| {
        let mut s = json!({"name": "S", "lat": 40.0, "lon": 0.0, "altM": 0.0});
        s.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        s
    };
    let schedule = |sensors: Vec<Value>, ids: Vec<&str>| json!({"sensors": sensors, "satelliteIds": ids, "start": EPOCH, "durationDays": 1.0});
    let sensor_id = "00000000-0000-0000-0000-000000000001";

    for sensors in [
        vec![sensor(json!({"name": "x".repeat(129)}))],
        vec![sensor(
            json!({"horizonMask": [{"azimuthDeg": 361.0, "elevationDeg": 5.0}]}),
        )],
        vec![sensor(
            json!({"horizonMask": [{"azimuthDeg": -1.0, "elevationDeg": 5.0}]}),
        )],
        vec![sensor(json!({"altM": 1e6}))],
        vec![
            sensor(json!({"id": sensor_id})),
            sensor(json!({"id": sensor_id})),
        ],
    ] {
        let (status, reply) = api
            .call(
                "POST",
                "/v1/sensors/schedule",
                Some(schedule(sensors, vec![&id])),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    }
    for uri in ["/v1/sensors/schedule", "/v1/sensors/passes"] {
        let mut body = schedule(vec![sensor(json!({}))], vec![&id]);
        body["sensor"] = sensor(json!({}));
        body["satelliteId"] = json!(id);
        body["start"] = json!("+262142-12-31T23:59:59Z");
        let (status, reply) = api.call("POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {reply}");
    }

    // 20 satellites over 10 masked sensors for 14 days is more work than one job may take.
    let mut ids = Vec::new();
    for i in 0..20 {
        let (line_one, line_two) = common::tle_lines(40_000 + i, "24083.50000000", 15.5);
        let satellite = CreateSatelliteDto {
            name: format!("S{i}"),
            line_one,
            line_two,
        };
        ids.push(
            api.repo
                .create_satellite(satellite)
                .await
                .unwrap()
                .id
                .to_string(),
        );
    }
    let masked = json!({"horizonMask": [{"azimuthDeg": 0.0, "elevationDeg": 5.0}]});
    let mut heavy = schedule(
        vec![sensor(masked); 10],
        ids.iter().map(String::as_str).collect(),
    );
    heavy["durationDays"] = json!(14.0);
    let (status, reply) = api.call("POST", "/v1/sensors/schedule", Some(heavy)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");

    let once = schedule(vec![sensor(json!({}))], vec![&id]);
    let thrice = schedule(vec![sensor(json!({}))], vec![&id, &id, &id]);
    let (status, once) = api.call("POST", "/v1/sensors/schedule", Some(once)).await;
    assert_eq!(status, StatusCode::OK, "{once}");
    let (_, thrice) = api.call("POST", "/v1/sensors/schedule", Some(thrice)).await;
    assert!(once["totalPasses"].as_u64().unwrap() > 0);
    assert_eq!(once["totalPasses"], thrice["totalPasses"]);
}

#[tokio::test]
async fn collision_probability_rejects_absurd_input_and_still_answers() {
    let api = Api::new("viewer").await;
    let uri = "/v1/conjunctions/collision-probability";
    let request = |miss_km: f64, sigma: f64| {
        json!({"missDistanceKm": miss_km, "relativeVelocityKms": 10.0,
               "sigma1M": sigma, "sigma2M": sigma})
    };
    let (status, body) = api.call("POST", uri, Some(request(0.1, 100.0))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for bad in [
        request(-1.0, 100.0),
        request(1e300, 100.0),
        request(0.1, 1e-300),
    ] {
        let (status, body) = api.call("POST", uri, Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn updating_a_tle_never_serves_results_cached_for_the_old_one() {
    let api = Api::new("editor").await;
    let id = api.add("ISS", LINE_1).await;
    let sat = format!("/v1/satellites/{id}");
    let uris = [
        format!("{sat}/state?epoch={EPOCH}"),
        format!("{sat}/groundtrack?duration_minutes=5&start_time={EPOCH}"),
        format!("{sat}/passes?lat=40&lon=0&duration_days=1&start_time={EPOCH}"),
        format!("{sat}/illumination?lat=40&lon=0&time={EPOCH}"),
        format!("{sat}/doppler?lat=40&lon=0&center_freq_hz=1e9&time={EPOCH}"),
    ];
    let mut before = vec![];
    for uri in &uris {
        before.push(api.get(uri).await);
    }
    let (status, reply) = api
        .call(
            "PATCH",
            &sat,
            Some(json!({"tleLineOne": with_checksum(LINE_1_LATER), "tleLineTwo": with_checksum(LINE_2_MOVED)})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    for (uri, old) in uris.iter().zip(before) {
        assert_eq!(old.0, StatusCode::OK, "{uri}: {}", old.1);
        let new = api.get(uri).await;
        assert_eq!(new.0, StatusCode::OK, "{uri}: {}", new.1);
        assert_ne!(old.1, new.1, "stale result from {uri}");
    }
}

#[tokio::test]
async fn catalogue_results_follow_a_change_that_keeps_the_satellite_count() {
    let api = Api::new("editor").await;
    let id = api.add("OLD-NAME", LINE_1).await;
    let uri = "/v1/satellites/decay-watch?max_perigee_km=100000";
    let (status, body) = api.get(uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("OLD-NAME"), "{body}");

    let rename = Some(json!({"name": "NEW-NAME"}));
    let (status, _) = api
        .call("PATCH", &format!("/v1/satellites/{id}"), rename)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = api.get(uri).await;
    assert!(body.to_string().contains("NEW-NAME"), "{body}");
}
