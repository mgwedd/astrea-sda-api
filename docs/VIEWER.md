# Viewer (`/viewer`)

A static CesiumJS client served by the API. It holds no server state and calls the same `/v1` JSON API as any other client. Everything it draws comes from the API, except the observer marker, which shows the coordinates you typed.

## Run it

```bash
./scripts/fetch-cesium.sh                      # pinned, SHA-512-verified CesiumJS -> .viewer-assets/cesium (~22 MB)
VIEWER_ASSETS_DIR=.viewer-assets/cesium cargo run
# open http://localhost:8080/viewer
```

The Docker image bundles Cesium and sets `VIEWER_ASSETS_DIR=/app/viewer/cesium`. If the variable is unset, empty, or names a directory without `Cesium.js`, nothing is served under `/viewer/cesium` and the page says Cesium is missing.

**Isolated network.** The page makes no request to another origin. To install Cesium without a registry, copy `cesium-1.146.0.tgz` across and run `CESIUM_TARBALL=/path/to/cesium-1.146.0.tgz ./scripts/fetch-cesium.sh`; the same hash check applies. To upgrade, change `VERSION` and `SHA512` in the script together and retest the CSP.

## Use it

1. **Sign in** with email and password, or paste a bearer token.
2. **Choose satellites.** The first 100 load at sign-in; "Load all" fetches the rest. The filter matches name or NORAD ID. Tick **Compare** to add satellite B.
3. **Choose a layer** and press **Compose scene**, which calls `POST /v1/scenes`.

| Layer | Satellites | Shows |
|---|---|---|
| Orbit track | A, optionally B | 3D track in the Earth-fixed frame |
| Illumination | A, optionally B | Track coloured by sunlight, penumbra, umbra |
| Passes | A, optionally B | Track, with passes over the observer drawn thicker |
| Conjunction | A and B | Both tracks, and the closest approach if it is within the given distance. The scene opens at that moment; select "TCA" in the list to zoom in to scale. Whole hours only, because the API screens in whole hours |
| Relative motion | A and B | Both tracks, and range and RTN values at the scene start (they do not follow the clock) |

A is cyan and B is orange. The Scene panel lists the time window, each TLE's epoch and its distance from the scene start, dropped samples, and every entity. Selecting an entity in the list or on the globe opens the inspector, which reads `/v1/satellites/{id}/state` at the current scene time. The bar at the bottom plays, scrubs and resets the view.

## Links

"Copy link" encodes the scene on the globe in the URL fragment (`#scene=<base64 JSON>`): satellite IDs, layer, minutes, miss distance and start time. The start time is fixed when the scene is composed, so the link reopens the same window. The satellites' TLEs are not in the link, so a later TLE update changes the result.

A link never contains a token or the observer location; someone opening a passes link enters their own observer. Every field is validated before use and unknown fields are dropped. A bad link shows an error and loads nothing.

## Sign-in and token handling

The JWT is held in JavaScript memory only: never in `localStorage`, `sessionStorage`, a cookie, or the URL. Reloading the page signs you out. When the token expires, or the API answers 401, the viewer clears the scene and returns to sign-in; signing in again reopens the scene from its link. "Sign out" also clears the form and the link. API errors, timeouts (45 s) and network failures appear in the status line.

## Security headers

Every `/viewer` response carries the CSP, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff` and `Cross-Origin-Opener-Policy: same-origin`. The page and its scripts are `no-store`; Cesium's files are `no-cache` (stored, revalidated). The CSP starts from `default-src 'none'` and allows same-origin sources plus:

| Directive | Why |
|---|---|
| `script-src 'wasm-unsafe-eval'` | Cesium's WebAssembly modules |
| `style-src 'unsafe-inline'` | Cesium injects `<style>` elements and sets `style` attributes |
| `img-src data: blob:` | Cesium decodes images through these URLs |

`unsafe-eval` and `blob:` scripts are not allowed. Two things make that possible:

- `cesium-shim.js` answers the single `(0, eval)("this")` that Cesium's bundled Knockout runs while loading. The viewer uses `CesiumWidget` and its own controls, because Cesium's `Viewer` toolbar needs Knockout bindings, which do need `unsafe-eval`.
- `app.js` deletes `CESIUM_WORKERS`, so Cesium loads workers from `/viewer/cesium/Workers` instead of `blob:` URLs.

Names and IDs are inserted as text nodes, never as HTML.

## Tests

`cargo test --test viewer_tests` checks headers, asset serving, and that every element the script uses exists. It also runs `viewer/tests/scene.test.mjs` (links, validation, request building) when Node is installed, and requires Node when `CI` is set. No automated test drives a browser; after changing Cesium or the CSP, open the viewer and check the console.
