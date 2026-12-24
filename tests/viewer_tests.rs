//! `/viewer` shell: security headers on every response, and Cesium served only when configured.
use astrea_sda_api::viewer;
use axum::{body::Body, http::Request};
use tower::ServiceExt;

async fn get(app: axum::Router, path: &str) -> axum::response::Response {
    app.oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn shell_pages_carry_strict_security_headers() {
    for path in [
        "/viewer",
        "/viewer/app.js",
        "/viewer/scene.js",
        "/viewer/cesium-shim.js",
        "/viewer/app.css",
    ] {
        let res = get(viewer::router(None), path).await;
        assert_eq!(res.status(), 200, "{path}");
        let h = res.headers();
        let csp = h["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("default-src 'none'"), "{path}: {csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
        let script_src = csp
            .split(';')
            .find(|d| d.trim_start().starts_with("script-src"))
            .unwrap();
        assert!(!script_src.contains("unsafe-inline"), "{path}: {csp}");
        assert!(!csp.contains("'unsafe-eval'"), "{path}: {csp}");
        assert!(!script_src.contains("blob:"), "{path}: {csp}");
        assert!(
            !csp.contains("http"),
            "{path}: no third-party origin: {csp}"
        );
        assert_eq!(h["referrer-policy"], "no-referrer", "{path}");
        assert_eq!(h["cache-control"], "no-store", "{path}");
        assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
    }
}

#[tokio::test]
async fn cesium_is_served_only_from_the_configured_dir() {
    assert_eq!(
        get(viewer::router(None), "/viewer/cesium/Cesium.js")
            .await
            .status(),
        404
    );

    let dir = std::env::temp_dir().join(format!("astrea-viewer-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Cesium.js"), "var Cesium={};").unwrap();
    let res = get(
        viewer::router(Some(dir.clone())),
        "/viewer/cesium/Cesium.js",
    )
    .await;
    assert_eq!(res.status(), 200);
    assert!(res.headers().contains_key("content-security-policy"));
    // Traversal must not escape the assets dir.
    let res = get(
        viewer::router(Some(dir.clone())),
        "/viewer/cesium/..%2F..%2Fetc%2Fpasswd",
    )
    .await;
    assert_ne!(res.status(), 200);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn token_is_never_persisted_by_the_client() {
    let js = concat!(
        include_str!("../viewer/app.js"),
        include_str!("../viewer/scene.js")
    );
    for banned in [
        "localStorage",
        "sessionStorage",
        "document.cookie",
        "location.search",
    ] {
        assert!(!js.contains(banned), "app.js must not use {banned}");
    }
}

/// The deep-link, request-building and error-text rules live in `viewer/scene.js` and are tested
/// by behaviour in `viewer/tests/scene.test.mjs`. Node is required in CI; elsewhere (for example
/// the image build stage, which has none) the run is skipped with a message.
#[test]
fn scene_module_behaviour() {
    let out = std::process::Command::new("node")
        .args(["--test", "viewer/tests/scene.test.mjs"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output();
    match out {
        Ok(out) => assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) if std::env::var_os("CI").is_none() => {
            eprintln!("SKIPPED viewer/tests/scene.test.mjs: node not available ({e})")
        }
        Err(e) => panic!("node is required in CI: {e}"),
    }
}

#[test]
fn client_never_builds_markup_from_strings() {
    for (file, js) in [
        ("app.js", include_str!("../viewer/app.js")),
        ("scene.js", include_str!("../viewer/scene.js")),
    ] {
        for banned in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "new Function",
        ] {
            assert!(!js.contains(banned), "{file} must not use {banned}");
        }
    }
}

#[test]
fn every_element_the_client_looks_up_exists_once() {
    let html = include_str!("../viewer/index.html");
    let js = include_str!("../viewer/app.js");
    let ids: std::collections::BTreeSet<&str> = js
        .split("$(\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(ids.len() > 20, "id scan found only {ids:?}");
    for id in ids {
        let n = html.matches(&format!("id=\"{id}\"")).count();
        assert_eq!(n, 1, "#{id} appears {n} times in index.html");
    }
}

#[test]
fn page_loads_nothing_from_another_origin() {
    for (file, text) in [
        ("index.html", include_str!("../viewer/index.html")),
        ("app.css", include_str!("../viewer/app.css")),
        ("app.js", include_str!("../viewer/app.js")),
        ("scene.js", include_str!("../viewer/scene.js")),
    ] {
        for banned in ["http://", "https://", "\"//"] {
            assert!(!text.contains(banned), "{file} refers to {banned}");
        }
    }
}

#[tokio::test]
async fn assets_dir_without_cesium_is_not_served() {
    // `VIEWER_ASSETS_DIR=""` resolves to the working directory, which holds Cargo.toml here.
    let res = get(viewer::router(Some("".into())), "/viewer/cesium/Cargo.toml").await;
    assert_eq!(res.status(), 404);
    let res = get(
        viewer::router(Some(env!("CARGO_MANIFEST_DIR").into())),
        "/viewer/cesium/Cargo.toml",
    )
    .await;
    assert_eq!(res.status(), 404);
}
