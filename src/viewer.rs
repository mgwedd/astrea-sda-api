//! `/viewer`: static CesiumJS client shell. Holds no state and calls the JSON API from the browser.
//! Cesium itself is not compiled in; it is served from `VIEWER_ASSETS_DIR` (see docs/VIEWER.md).
use axum::{
    http::{header, HeaderName, HeaderValue},
    routing::{get, MethodRouter},
    Router,
};
use std::path::PathBuf;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

/// Relaxations beyond same-origin are the ones Cesium 1.146 measurably needs (docs/VIEWER.md):
/// `wasm-unsafe-eval` for its WebAssembly modules, blob: images, inline styles.
/// `unsafe-eval` is not among them because `cesium-shim.js` answers Knockout's one load-time `eval`.
const CSP: &str =
    "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; \
img-src 'self' data: blob:; worker-src 'self'; connect-src 'self'; \
base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn header_layer(name: HeaderName, value: &'static str) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value))
}

fn asset(content_type: &'static str, body: &'static str) -> MethodRouter {
    get(move || async move { ([(header::CONTENT_TYPE, content_type)], body) })
}

pub fn router(assets_dir: Option<PathBuf>) -> Router {
    const HTML: &str = "text/html; charset=utf-8";
    const JS: &str = "text/javascript; charset=utf-8";
    const CSS: &str = "text/css; charset=utf-8";
    let mut r = Router::new()
        .route("/viewer", asset(HTML, include_str!("../viewer/index.html")))
        .route(
            "/viewer/app.js",
            asset(JS, include_str!("../viewer/app.js")),
        )
        .route(
            "/viewer/scene.js",
            asset(JS, include_str!("../viewer/scene.js")),
        )
        .route(
            "/viewer/cesium-shim.js",
            asset(JS, include_str!("../viewer/cesium-shim.js")),
        )
        .route(
            "/viewer/app.css",
            asset(CSS, include_str!("../viewer/app.css")),
        )
        .layer(header_layer(header::CACHE_CONTROL, "no-store"));
    if let Some(dir) = assets_dir {
        // An empty or wrong path must not publish whatever directory it resolves to.
        if !dir.as_os_str().is_empty() && dir.join("Cesium.js").is_file() {
            // Public files: let browsers keep the 6 MB bundle and revalidate it.
            r = r.merge(
                Router::new()
                    .nest_service("/viewer/cesium", ServeDir::new(dir))
                    .layer(header_layer(header::CACHE_CONTROL, "no-cache")),
            );
        } else {
            tracing::warn!(
                "VIEWER_ASSETS_DIR ({}) does not contain Cesium.js; /viewer will report Cesium missing",
                dir.display()
            );
        }
    }
    r.layer(header_layer(header::CONTENT_SECURITY_POLICY, CSP))
        .layer(header_layer(header::REFERRER_POLICY, "no-referrer"))
        .layer(header_layer(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(header_layer(
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ))
}
