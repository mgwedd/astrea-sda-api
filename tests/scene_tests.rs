//! Tests for `POST /v1/scenes` (Phase 3 of Issue #65).
//! Validates composable multi-layer CZML scene generation, clock synchronization,
//! fixed ECEF frame output, degree-5 Lagrange interpolation, input caps, and format handling.

use astrea_sda_api::{
    create_router,
    models::{SceneLayer, SceneRequest},
    repository::SatelliteRepository,
    services::czml::{check_scene_request, MAX_SCENE_LAYERS},
};
use axum::{body::Body, http::Request};
use chrono::{Duration, TimeZone, Utc};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

#[test]
fn unit_check_scene_request_validation() {
    // Empty layers rejected
    let req = SceneRequest {
        start: None,
        duration_hours: Some(6.0),
        step_seconds: Some(30),
        layers: vec![],
    };
    assert!(check_scene_request(&req).is_err());

    // Exceeding 20 layers rejected
    let too_many_layers: Vec<SceneLayer> = (0..MAX_SCENE_LAYERS + 1)
        .map(|_| SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        })
        .collect();
    let req = SceneRequest {
        start: None,
        duration_hours: Some(6.0),
        step_seconds: Some(30),
        layers: too_many_layers,
    };
    assert!(check_scene_request(&req).is_err());

    // Duration <= 0 or > 24 h rejected
    let req = SceneRequest {
        start: None,
        duration_hours: Some(0.0),
        step_seconds: Some(30),
        layers: vec![SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        }],
    };
    assert!(check_scene_request(&req).is_err());

    let req = SceneRequest {
        start: None,
        duration_hours: Some(25.0),
        step_seconds: Some(30),
        layers: vec![SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        }],
    };
    assert!(check_scene_request(&req).is_err());

    // Step > 120 s rejected
    let req = SceneRequest {
        start: None,
        duration_hours: Some(6.0),
        step_seconds: Some(150),
        layers: vec![SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        }],
    };
    assert!(check_scene_request(&req).is_err());

    // Samples > 2000 per track rejected (e.g. 24 h @ 10 s = 8640 samples)
    let req = SceneRequest {
        start: None,
        duration_hours: Some(24.0),
        step_seconds: Some(10),
        layers: vec![SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        }],
    };
    assert!(check_scene_request(&req).is_err());

    // Valid request accepted
    let req = SceneRequest {
        start: None,
        duration_hours: Some(6.0),
        step_seconds: Some(30),
        layers: vec![SceneLayer::Groundtrack {
            satellite_id: Uuid::new_v4(),
            label: None,
            rgba: None,
        }],
    };
    assert!(check_scene_request(&req).is_ok());
}

async fn call(app: &axum::Router, req: Request<Body>) -> (u16, axum::http::HeaderMap, Value) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, headers, body)
}

async fn setup_app() -> (axum::Router, String, String, String) {
    let app = create_router(SatelliteRepository::new(None).await);

    // Login as admin
    let login_req = Request::builder()
        .method("POST")
        .uri("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"email": "admin@astrea.local", "password": "password123"}).to_string(),
        ))
        .unwrap();
    let (_, _, login_body) = call(&app, login_req).await;
    let token = login_body["token"].as_str().unwrap().to_string();

    // Create Satellite 1: ISS
    let iss_req = Request::builder()
        .method("POST")
        .uri("/v1/satellites")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "name": "ISS (ZARYA)",
                "tleLineOne": "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996",
                "tleLineTwo": "2 25544  51.6416 195.9189 0004543  98.7845 261.3938 15.49814442445012"
            })
            .to_string(),
        ))
        .unwrap();
    let (_, _, iss_body) = call(&app, iss_req).await;
    let iss_id = iss_body["id"].as_str().unwrap().to_string();

    // Create Satellite 2: Tiangong
    let tiangong_req = Request::builder()
        .method("POST")
        .uri("/v1/satellites")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "name": "CSS (TIANGONG)",
                "tleLineOne": "1 48274U 21035A   24083.91428787  .00021345  00000+0  22143-3 0  9998",
                "tleLineTwo": "2 48274  41.4728 112.5843 0004928  64.2185 295.9537 15.60271542164426"
            })
            .to_string(),
        ))
        .unwrap();
    let (_, _, tiangong_body) = call(&app, tiangong_req).await;
    let tiangong_id = tiangong_body["id"].as_str().unwrap().to_string();

    (app, token, iss_id, tiangong_id)
}

#[tokio::test]
async fn test_scene_composition_multi_layer() {
    let (app, token, iss_id, tiangong_id) = setup_app().await;
    let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();

    let scene_req = json!({
        "start": t0.to_rfc3339(),
        "durationHours": 4.0,
        "stepSeconds": 60,
        "layers": [
            {
                "type": "groundtrack",
                "satelliteId": iss_id,
                "label": "ISS Orbit",
                "rgba": [0, 200, 255, 255]
            },
            {
                "type": "passes",
                "satelliteId": tiangong_id,
                "label": "Tiangong Passes",
                "observer": {
                    "lat": 28.5,
                    "lon": -80.5,
                    "altM": 10.0
                },
                "minElevation": 10.0
            }
        ]
    });

    let post_req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(scene_req.to_string()))
        .unwrap();

    let (status, _, body) = call(&app, post_req).await;
    assert_eq!(status, 200, "Scene generation response: {body}");

    assert_eq!(body["layerCount"], 2);
    assert_eq!(body["droppedSamples"], 0);

    let czml = body["czml"].as_array().expect("czml must be a JSON array");
    assert!(!czml.is_empty(), "CZML document must contain packets");

    // Packet 0: Root document with synchronized clock
    let doc_packet = &czml[0];
    assert_eq!(doc_packet["id"], "document");
    assert_eq!(doc_packet["version"], "1.0");
    assert_eq!(
        doc_packet["clock"]["currentTime"],
        "2024-03-25T00:00:00.000Z"
    );
    let expected_interval = format!(
        "2024-03-25T00:00:00.000Z/{}",
        (t0 + Duration::hours(4)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    assert_eq!(doc_packet["clock"]["interval"], expected_interval);

    // Layer 0 Groundtrack entity verification
    let iss_track = czml
        .iter()
        .find(|p| p["id"] == format!("{iss_id}-layer-0"))
        .expect("ISS groundtrack entity packet must exist");
    assert_eq!(iss_track["name"], "ISS Orbit");
    assert_eq!(iss_track["position"]["referenceFrame"], "FIXED");
    assert_eq!(iss_track["position"]["interpolationAlgorithm"], "LAGRANGE");
    assert_eq!(iss_track["position"]["interpolationDegree"], 5);
    assert_eq!(
        iss_track["path"]["material"]["solidColor"]["color"]["rgba"],
        json!([0, 200, 255, 255])
    );
}

#[tokio::test]
async fn test_scene_raw_czml_format() {
    let (app, token, iss_id, _) = setup_app().await;
    let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 12, 0, 0).unwrap();

    let scene_req = json!({
        "start": t0.to_rfc3339(),
        "durationHours": 2.0,
        "stepSeconds": 60,
        "layers": [
            {
                "type": "groundtrack",
                "satelliteId": iss_id
            }
        ]
    });

    let post_req = Request::builder()
        .method("POST")
        .uri("/v1/scenes?format=czml")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(scene_req.to_string()))
        .unwrap();

    let (status, headers, body) = call(&app, post_req).await;
    assert_eq!(status, 200, "Raw CZML response: {body}");

    // Content-Type must be application/vnd.cesium+json
    let content_type = headers["content-type"].to_str().unwrap();
    assert!(
        content_type.contains("application/vnd.cesium+json"),
        "Content-Type: {content_type}"
    );

    // Response body is the raw CZML array directly
    let czml = body.as_array().expect("Body must be raw CZML JSON array");
    assert_eq!(czml[0]["id"], "document");
    assert_eq!(czml[1]["id"], format!("{iss_id}-layer-0"));
}

#[tokio::test]
async fn test_scene_input_validation_and_caps() {
    let (app, token, iss_id, _) = setup_app().await;

    // Case 1: Empty layers
    let req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "layers": [] }).to_string()))
        .unwrap();
    let (status, _, body) = call(&app, req).await;
    assert_eq!(status, 400, "Empty layers: {body}");

    // Case 2: Duration > 24 hours
    let req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "durationHours": 25.0,
                "layers": [{ "type": "groundtrack", "satelliteId": iss_id }]
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(&app, req).await;
    assert_eq!(status, 400, "Duration > 24h: {body}");

    // Case 3: Step > 120 seconds
    let req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "stepSeconds": 180,
                "layers": [{ "type": "groundtrack", "satelliteId": iss_id }]
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(&app, req).await;
    assert_eq!(status, 400, "Step > 120s: {body}");

    // Case 4: Samples > 2000 per track (24h @ 10s = 8640 samples)
    let req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "durationHours": 24.0,
                "stepSeconds": 10,
                "layers": [{ "type": "groundtrack", "satelliteId": iss_id }]
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = call(&app, req).await;
    assert_eq!(status, 400, "Samples > 2000: {body}");
}

#[tokio::test]
async fn test_scene_missing_satellite_returns_404() {
    let (app, token, _, _) = setup_app().await;
    let missing_id = Uuid::new_v4();

    let req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({
                "layers": [{ "type": "groundtrack", "satelliteId": missing_id }]
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, _) = call(&app, req).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn test_scene_conjunction_layer() {
    let (app, token, iss_id, tiangong_id) = setup_app().await;
    let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();

    let scene_req = json!({
        "start": t0.to_rfc3339(),
        "durationHours": 6.0,
        "stepSeconds": 60,
        "layers": [
            {
                "type": "conjunction",
                "primaryId": iss_id,
                "secondaryId": tiangong_id,
                "maxDistanceKm": 5000.0,
                "label": "ISS-Tiangong Proximity"
            }
        ]
    });

    let post_req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(scene_req.to_string()))
        .unwrap();

    let (status, _, body) = call(&app, post_req).await;
    assert_eq!(status, 200, "Conjunction scene response: {body}");

    let czml = body["czml"].as_array().expect("czml must be an array");
    assert!(!czml.is_empty());

    // Root document packet
    assert_eq!(czml[0]["id"], "document");

    // Check for either a TCA encounter set (marker, link, volume) or the screening status
    let has_tca = czml.iter().any(|p| {
        p["id"]
            .as_str()
            .is_some_and(|id| id.contains("-tca-") && p.get("point").is_some())
    });
    let has_status = czml
        .iter()
        .any(|p| p["id"].as_str().is_some_and(|id| id.contains("-status")));

    assert!(
        has_tca || has_status,
        "CZML must contain either TCA conjunction geometry or a screening status packet"
    );

    if has_tca {
        // Verify link polyline primitive
        let link_pkt = czml
            .iter()
            .find(|p| {
                p["id"]
                    .as_str()
                    .is_some_and(|id| id.contains("-link-") && p.get("polyline").is_some())
            })
            .expect("TCA link polyline packet must exist");
        assert_eq!(link_pkt["polyline"]["positions"]["referenceFrame"], "FIXED");

        // Verify ellipsoid volume primitive
        let volume_pkt = czml
            .iter()
            .find(|p| {
                p["id"]
                    .as_str()
                    .is_some_and(|id| id.contains("-volume-") && p.get("ellipsoid").is_some())
            })
            .expect("TCA ellipsoid volume packet must exist");
        let tca_pkt = czml
            .iter()
            .find(|p| p["id"].as_str().is_some_and(|id| id.contains("-tca-")))
            .unwrap();
        let miss_km = tca_pkt["properties"]["missDistanceKm"].as_f64().unwrap();
        let radius_m = volume_pkt["ellipsoid"]["radii"]["cartesian"][0]
            .as_f64()
            .unwrap();
        assert!(
            (radius_m - miss_km * 1000.0).abs() < 1e-3,
            "{radius_m} m for a {miss_km} km miss"
        );
        let tca = tca_pkt["properties"]["closestApproachTime"]
            .as_str()
            .unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(tca).is_ok(), "{tca}");
        assert_eq!(volume_pkt["position"]["referenceFrame"], "FIXED");
    }
}

#[tokio::test]
async fn test_scene_illumination_layer() {
    let (app, token, iss_id, _) = setup_app().await;
    let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();

    let scene_req = json!({
        "start": t0.to_rfc3339(),
        "durationHours": 4.0,
        "stepSeconds": 60,
        "layers": [
            {
                "type": "illumination",
                "satelliteId": iss_id,
                "label": "ISS Solar Illumination"
            }
        ]
    });

    let post_req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(scene_req.to_string()))
        .unwrap();

    let (status, _, body) = call(&app, post_req).await;
    assert_eq!(status, 200, "Illumination scene response: {body}");

    let czml = body["czml"].as_array().expect("czml must be an array");
    assert!(!czml.is_empty());

    // Verify presence of illumination segment entities
    let illum_segments: Vec<&Value> = czml
        .iter()
        .filter(|p| p["id"].as_str().is_some_and(|id| id.contains("-illum-")))
        .collect();

    assert!(
        !illum_segments.is_empty(),
        "Illumination layer must emit at least one segment track"
    );

    for seg in &illum_segments {
        assert_eq!(seg["position"]["referenceFrame"], "FIXED");
        assert_eq!(seg["position"]["interpolationAlgorithm"], "LAGRANGE");
        assert!(seg.get("path").is_some());
        assert!(seg.get("availability").is_some());
    }

    // Over a 4-hour LEO orbit (~92 min period), ISS transitions between sunlight and shadow multiple times
    let names: Vec<&str> = illum_segments
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    let has_sunlight = names.iter().any(|n| n.contains("Full Sunlight"));
    let has_shadow = names
        .iter()
        .any(|n| n.contains("Umbra") || n.contains("Penumbra"));
    assert!(has_sunlight, "Must contain sunlight segment: {names:?}");
    assert!(has_shadow, "Must contain eclipse/shadow segment: {names:?}");
}

#[tokio::test]
async fn test_scene_relative_motion_layer() {
    let (app, token, iss_id, tiangong_id) = setup_app().await;
    let t0 = Utc.with_ymd_and_hms(2024, 3, 25, 0, 0, 0).unwrap();

    let scene_req = json!({
        "start": t0.to_rfc3339(),
        "durationHours": 2.0,
        "stepSeconds": 60,
        "layers": [
            {
                "type": "relativeMotion",
                "primaryId": iss_id,
                "targetId": tiangong_id,
                "label": "CSS rel ISS"
            }
        ]
    });

    let post_req = Request::builder()
        .method("POST")
        .uri("/v1/scenes")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(scene_req.to_string()))
        .unwrap();

    let (status, _, body) = call(&app, post_req).await;
    assert_eq!(status, 200, "Relative motion scene response: {body}");

    let czml = body["czml"].as_array().expect("czml must be an array");

    // Target orbit trajectory
    let target_track = czml
        .iter()
        .find(|p| p["id"].as_str().is_some_and(|id| id.contains("-rel-track")))
        .expect("Relative motion target track packet must exist");
    assert_eq!(target_track["position"]["referenceFrame"], "FIXED");
    assert_eq!(
        target_track["position"]["interpolationAlgorithm"],
        "LAGRANGE"
    );

    // The range line follows the two sampled entities, so it moves with the clock.
    let link_pkt = czml
        .iter()
        .find(|p| p["id"].as_str().is_some_and(|id| id.contains("-rel-link")))
        .expect("Relative motion range vector link polyline must exist");
    let references = link_pkt["polyline"]["positions"]["references"]
        .as_array()
        .expect("link positions are entity references");
    let refs: Vec<&str> = references.iter().filter_map(|r| r.as_str()).collect();
    assert!(
        refs.iter().any(|r| r.ends_with("-rel-primary#position"))
            && refs.iter().any(|r| r.ends_with("-rel-track#position")),
        "{refs:?}"
    );
    assert_eq!(link_pkt["polyline"]["arcType"], "NONE");

    // The marker rides the target and its RTN text changes on each sample interval.
    let marker_pkt = czml
        .iter()
        .find(|p| {
            p["id"]
                .as_str()
                .is_some_and(|id| id.contains("-rel-marker"))
        })
        .expect("Relative motion RTN marker packet must exist");
    assert!(
        marker_pkt["position"]["reference"]
            .as_str()
            .is_some_and(|r| r.ends_with("-rel-track#position")),
        "{}",
        marker_pkt["position"]
    );
    assert!(marker_pkt.get("point").is_some());
    let spans = marker_pkt["label"]["text"]
        .as_array()
        .expect("RTN label is a list of clock intervals");
    assert!(
        spans.len() > 1,
        "one RTN string cannot follow the clock: {spans:?}"
    );
    assert!(
        spans.iter().all(|span| {
            span["interval"].is_string()
                && span["string"].as_str().is_some_and(|text| {
                    text.contains("Range:") && text.contains("R:") && text.contains("T:")
                })
        }),
        "{spans:?}"
    );
}
