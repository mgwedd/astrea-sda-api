# Hardening audit — defense / industrial readiness

Baseline: commit `648b342` (2026-12-23). Five independent read-only reviews covered auth and HTTP
security, the request path, astrodynamics correctness, the data layer and ingestion, and
build/deploy/supply chain/tests/docs.

How to read this:

- Findings were established by reading code. `[N]` marks a number that was also checked with an
  independent throwaway calculation. Nothing here was reproduced against a running server unless
  the status section says so.
- Severity is the reviewers' rating: **C**ritical, **H**igh, **M**edium, **L**ow.
- IDs are stable. The status section at the end records what this branch fixed.

Baseline gate before any change: `cargo fmt --check`, `cargo clippy --all-targets --all-features
--offline -- -D warnings` and `cargo test --offline` all passed (30 test binaries, 0 failures).
The suite passing is not evidence of readiness: several tests assert the defects below.

## 1. Authentication and HTTP security (SEC)

| ID | Sev | Finding | Where |
|---|---|---|---|
| SEC-1 | C | Public signup honours a caller-chosen `role`, including `admin`, in all three providers | `src/auth/provider.rs:69-80, 259-270, 479-490`; `src/auth/dto.rs:15` |
| SEC-2 | C | With no database URL (or a bad one) auth silently falls back to built-in accounts `admin/editor/viewer@astrea.local` / `password123`, published in the README | `src/auth/provider.rs:30-46`; `src/lib.rs:162-182` |
| SEC-3 | C | Postgres stores and compares passwords in plaintext | `src/auth/provider.rs:500, 559` |
| SEC-4 | C | The "RFC 7523" exchange verifies the assertion with the server's own key: no client registry, no `aud`/`iss`/`jti`/lifetime check. Any access token renews itself for 24 h forever; a certificate-bound token exchanges for an unbound one; an empty role becomes `editor`; the caller picks `scope` | `src/auth/provider.rs:175-205, 410-435, 600-625` |
| SEC-5 | C | The mTLS thumbprint is read from a client-supplied header; the bundled Caddy config forwards the caller's own value and never requests a client certificate | `src/auth/mtls.rs:26-33`; `caddy/Caddyfile:14-18, 28-32` |
| SEC-6 | H | No brute-force protection on login; rate limiting is off without Redis, stays off if Redis is down at boot, and fails open on Redis errors | `src/services/ratelimit/mod.rs:208-258`; `middleware.rs:130-185` |
| SEC-7 | H | Missing signing keys silently become a per-process ephemeral key pair (each key resolved independently, so half a pair gives a mismatch); keys are re-read and re-parsed on every request | `src/auth/keys.rs:54-109`; `src/auth/jwt.rs:43, 103` |
| SEC-8 | H | `iss`, `aud` and `nbf` are never validated | `src/auth/jwt.rs:107-109` |
| SEC-9 | H | 24 h tokens carrying the role, no revocation, no `jti`, no `kid`, no rotation window | `src/auth/provider.rs`; `src/auth/keys.rs` |
| SEC-10 | H | `X-Forwarded-For` trust takes the spoofable leftmost value; without trust every client behind a load balancer shares one bucket | `src/services/ratelimit/middleware.rs:31-41` |
| SEC-11 | M | Redis URL with credentials logged at info | `src/cache/mod.rs:38`; `src/services/ratelimit/mod.rs:227` |
| SEC-12 | M | Internal error text (sqlx, Supabase) returned to clients and not logged | `src/error.rs:53-60`; `src/auth/provider.rs:291-295, 508-511` |
| SEC-13 | M | User enumeration at signup; login returns early for unknown users (a timing oracle once hashing exists) | `src/auth/provider.rs:87-90, 133-136, 548-559` |
| SEC-14 | M | Scopes are issued but `has_scope` has no caller | `src/auth/claims.rs` |
| SEC-15 | M | `POST /v1/scenes` has no role check | `src/handlers/satellite_handler.rs:1537-1543` |
| SEC-16 | M | Supabase auth does not fit: its tokens cannot pass local RS256 verification, role is read from user-editable `user_metadata`, no HTTP timeout, email-confirmation signups return 500 | `src/auth/provider.rs:250, 450-452` |
| SEC-17 | M | `users` table created at runtime has no RLS; on Supabase the anon key may read it | `src/repository/data_provider.rs:320-329` |
| SEC-18 | M | No request timeout, header-read timeout or concurrency cap; Redis calls have no timeout, so a hung Redis stalls every request before auth | `src/main.rs:50-55`; `src/lib.rs:293-305` |
| SEC-19 | M | Viewer inserts satellite names and entity ids with `innerHTML` | `viewer/app.js:199-210` |
| SEC-20 | M | No HSTS / nosniff / frame protection / CSP outside `/viewer`; token responses lack `Cache-Control: no-store`; CORS is fully permissive | `src/lib.rs:293-305` |
| SEC-21 | M | `VIEWER_ASSETS_DIR=""` would serve the working directory (including `.env`, `.keys/`) | `src/lib.rs:297-301` |
| SEC-22 | M | No security audit trail: login, signup, token issue, 401/403 and mutations leave no usable record | `src/auth/`; `src/handlers/satellite_handler.rs:206-350` |
| SEC-23 | M | Any editor can alter any satellite; no ownership model | `src/handlers/satellite_handler.rs:200-293` |
| SEC-24 | M | Password policy: 6 characters, no maximum | `src/auth/provider.rs:63, 473` |
| SEC-25 | M | Hard-coded `astreadbpass`, Redis without auth, dev compose publishes both on all interfaces | `docker-compose*.yml`; `.env.example:18` |
| SEC-26 | L | 60 s default expiry leeway; `cnf` not normalised, empty header binds to `""`, non-constant-time compare | `src/auth/jwt.rs:107`; `src/auth/mtls.rs`; `src/auth/claims.rs:151` |
| SEC-27 | L | `/auth/token` takes camelCase JSON, not the OAuth form encoding | `src/auth/dto.rs` |
| SEC-28 | L | Secret-bearing DTOs derive `Debug`; emails logged as `sub`; `.env.*` not git-ignored | `src/auth/dto.rs`; `.gitignore` |

## 2. Request path, validation and resource limits (REQ)

| ID | Sev | Finding | Where |
|---|---|---|---|
| REQ-1 | C | A panic in a compute job aborts the whole process (Rayon pools have no panic handler, no `catch_unwind`). A viewer can trigger one: `groundtrack?start_time=+262142-12-31T23:59:59Z` overflows a chrono addition | `src/services/compute.rs:67-81, 209`; `src/services/ephemeris.rs:126` |
| REQ-2 | C | `duration_hours<=0` makes the conjunction cost estimate 0, bypassing the gate; the search then clamps the window up to 1 h and runs all pairs on the express lane | `src/handlers/satellite_handler.rs:758-783`; `astrodynamics.rs:838` |
| REQ-3 | C | Compute permits live in the request future, not the job: a timed-out or disconnected job keeps running with its quota released. Most routes ignore the cancel token | `src/services/compute.rs:191-218`; handler lines 481, 546, 710, 789, 1012, 1065, 1235, 1289, 1342, 1398 |
| REQ-4 | C | Sensor `name` and scene `label` are unbounded and cloned into every pass/handover: a small body amplifies to gigabytes | `src/handlers/sensor_handler.rs:15-20`; `src/services/sensor.rs:391-484`; `czml/mod.rs:261, 409` |
| REQ-5 | H | Supabase data provider returns `Ok([])` on any non-2xx (an outage reads as an empty catalogue and is cached), turns upstream failures into 404, and never pages | `src/repository/data_provider.rs:803-929` |
| REQ-6 | H | Cached results carry no TLE revision; conjunctions and decay-watch key on the satellite *count*; batch upsert never invalidates `satellite:{id}` | handler 465, 533, 693, 761, 856, 1125, 1211, 1279, 1382; `satellite_repo.rs:198-215` |
| REQ-7 | H | Observer latitude/longitude/altitude and float inputs are unvalidated on overhead, next-visible, passes, illumination, doppler, transits, frames, scenes (`lat=95` → wrong answer with 200; NaN → 500 or 404) | `src/handlers/satellite_handler.rs` |
| REQ-8 | H | `max_distance_km` unbounded: returns and caches every pair | conjunction search handler |
| REQ-9 | H | Conjunction search returns 500 at about 646 satellites with defaults: the cost check's 422 is remapped to 500, and there is no apogee/perigee pair prefilter | handler 771-784; `compute.rs:127` |
| REQ-10 | H | CZML passes return 500 for GEO/long HEO passes (sample cap hit, 400 remapped to 500) | `czml/mod.rs:137-141`; handler 162-181 |
| REQ-11 | H | Far-future epochs make deep-space propagation take ~10^8 integration steps per call, uninterruptible | `src/services/ephemeris.rs:61-66` |
| REQ-12 | H | L1 cache bounded by entry count, not bytes (10,000 × ~1 MB groundtracks) | `src/cache/mod.rs:24-27` |
| REQ-13 | M | Scene sample count off by one (2001 samples → 500) | scene request check |
| REQ-14 | M | `duration_minutes * 60` wraps in release | handler 603, 1223; `astrodynamics.rs:550` |
| REQ-15 | M | Horizon mask re-sorted on every elevation check; not in the cost estimate | `src/services/sensor.rs:20-36` |
| REQ-16 | M | One bad TLE fails a whole sensor schedule or scene | `src/services/sensor.rs:448` |
| REQ-17 | M | Full catalogue deserialised on the reactor for every catalogue route and list page | `satellite_repo.rs` |
| REQ-18 | M | Errors flattened to strings through the cache: `BadRequest` and "cancelled" become 500; substring "not found" turns DB errors into 404 | handler 162-181; `satellite_repo.rs:163` |
| REQ-19 | M | "No result" reported as 404 "Satellite not found" (next-visible, overhead) | handlers |
| REQ-20 | M | Silent clamping of out-of-range inputs (relative-motion, pass days, transit days, decay limit, elevation threshold) | handlers; `astrodynamics.rs` |
| REQ-21 | M | Unknown query names ignored (`duration_days` vs `durationDays`); doppler takes `alt_km` where every other route takes metres | handlers |
| REQ-22 | M | One user's quota (5) exceeds the lane size (3 express, 1 heavy) | `src/config.rs`; `compute.rs` |
| REQ-23 | L | OpenAPI omits 400/403/422/429/503/504 on most routes; extractor rejections are not `ErrorResponse`; no `Retry-After` | handlers |
| REQ-24 | L | Coalesced callers receive the first caller's error (another user's 429); quota keyed on `(sub, quota)` | `compute.rs` |
| REQ-25 | L | Unknown `format` silently defaults; duplicate ids accepted in sensor schedules; mask azimuth range unchecked | handlers |
| REQ-26 | L | `execute_compute` is test-only dead code | `compute.rs` |
| REQ-27 | L | Collision-probability route runs 20,000 quadrature steps on the reactor with no quota | handler 1431-1461 |

## 3. Astrodynamics correctness (PHY)

Core frame mathematics was checked and found sound: GMST82, TEME→PEF with velocity transport,
azimuth convention, range-rate and Doppler signs, same frame and epoch in conjunction/phase/LVLH
code, conical shadow geometry, Brouwer SMA recovery, equinoctial transforms, rejection of unbound
orbits. The risk is wrong or incomplete answers returned as 200 with a reassuring label.

| ID | Sev | Finding | Where |
|---|---|---|---|
| PHY-1 | C | Failed screening reads as "no conjunction"/"Safe": objects with unparseable TLEs or failed propagation vanish via `.ok()`. Same silent drop in overhead, transits, decay-watch, relative motion | `astrodynamics.rs:264, 862-892, 1128, 1554, 1853`; `czml/mod.rs:340-351` |
| PHY-2 | C | Collision probability gives false all-clears: (a) dilution — σ=100 km, miss 100 m, R=10 m → 5e-9 "Negligible" while max Pc over covariance scale ≈ 3.7e-3 `[N]`; (b) huge miss → NaN → "Negligible"; (c) negative miss clamped to 0; (d) angle defaults to 0, swapping σ changes Pc by 20 orders `[N]`; (e) short-encounter model applied at ~0 km/s | `astrodynamics.rs:785-816`; handler 1431-1455 |
| PHY-3 | C | SGP4 can return a sub-surface or non-finite state as valid; the crate has no "decayed" check | `src/services/ephemeris.rs:62-85` |
| PHY-4 | C | No TLE age guard and no staleness field: `/state?epoch=2050` on a 2024 TLE returns a full-precision state | `src/services/ephemeris.rs:62-67` |
| PHY-5 | H | TCA refinement stops at a 0.1 s bracket: at 15 km/s a true 0.100 km miss can report 0.757 km `[N]`; time truncated to 1 ms | `astrodynamics.rs:917-936` |
| PHY-6 | H | Only one conjunction per pair over up to 72 h | `astrodynamics.rs:865-958` |
| PHY-7 | H | `/maneuvers` and `/detect-anomalies` pass only the current TLE: always "0 detected" / `InsufficientData`. Violates the explicit-error rule | handler 925, 973 |
| PHY-8 | H | Transit search samples a 60 s grid (a LEO transit lasts ~1 s) with a 0.5° threshold (~2× disc radius) | `astrodynamics.rs:1167-1187` |
| PHY-9 | H | Lunar position drops terms up to 1.27° (error near 2° vs 0.5° threshold); comment claims Meeus ch. 47 | `astrodynamics.rs:1080-1107` |
| PHY-10 | H | Pass schedules do not refine peaks between samples; sensor passes under 10 s silently dropped | `astrodynamics.rs:1285-1292`; `sensor.rs:206-273` |
| PHY-11 | H | Decay status asserts lifetimes ("< 48 hrs") that nothing computes; score is discontinuous at 150 km (149.9 → 95, 150.0 → 100); `decaying_satellites_found` counted after truncation | `astrodynamics.rs:1804-1869` |
| PHY-12 | H | Visual magnitude uses one fixed M0=2.5 for every object (synthetic data) | `astrodynamics.rs:201-209, 1381-1392`; `sensor.rs:372-384` |
| PHY-13 | H | Optical visibility judged only at peak elevation; illumination errors become `false` | `astrodynamics.rs:1376-1394`; `sensor.rs:361-387` |
| PHY-14 | H | Mount feasibility overstated near zenith: true peak azimuth rate 126°/s can sample as 4°/s `[N]`; singularity returns 0.0 | `sensor.rs:102-115, 308-340` |
| PHY-15 | H | Terrain obstructions between 60 s samples missed | `sensor.rs:239-251` |
| PHY-16 | M | SGP4 runs with WGS-84 constants; TLEs are fit with WGS-72 (≈2 m LEO, 11 m GEO, plus drift) | `src/services/ephemeris.rs:39` |
| PHY-17 | M | Foster quadrature collapses for σ ≪ R (true Pc≈1 → 2.4e-5 at σ=0.1 mm) `[N]`; HBR silently floored to 0.1 m and defaulted to 10 m | `astrodynamics.rs:749-786` |
| PHY-18 | M | Unclamped `asin` at zenith/zero range → NaN; defaults used in place of errors (90-min period, footprint 0.0, Umbra for r<1 km, FullSunlight for NaN) | `astrodynamics.rs:146, 541, 561, 666, 681-694` |
| PHY-19 | M | Handover overlap wrong for nested passes (reports 480 s, truth 180 s) | `sensor.rs:475` |
| PHY-20 | M | Maneuver thresholds have no noise basis: natural GEO inclination drift is flagged; with <3 prior rates the baseline is 0 | `src/services/maneuver.rs:47-110` |
| PHY-21 | M | Relative motion: velocity rounded to 0.1 m/s; "Docking Box" asserted from TLEs; next-visible checks geometry only; "TCA" in pass schedules is max elevation | `astrodynamics.rs:1547-1580` |
| PHY-22 | M | GeoJSON altitude in km (RFC 7946: metres), clockwise ring; "altitude above sea level" is ellipsoidal height | `astrodynamics.rs:554` |
| PHY-23 | L | Single-pass Bowring geodetic error 160 mm at 10,000 km, 309 mm at GEO `[N]`; ΔAT fixed at 37 s; no refraction; solar radius labelled IAU but is not the IAU nominal | `astrodynamics.rs` |
| PHY-24 | L | `ASTRODYNAMICS_FORMULAS.md` disagrees with the code in 18 places (WGS-72 claim, geodetic accuracy, zenith rate, 37 footprint vertices, twilight boundaries, ρ₀ units, TCA accuracy, …) | `ASTRODYNAMICS_FORMULAS.md` |

Routines with no independent oracle: lunar position, transits, pass-schedule AOS/TCA/LOS, mask
clipping, handover duration, LVLH axis signs, decay bands, penumbra, footprint geometry, OMM→TLE
field values. SGP4 itself is only checked to 0.05° near epoch.

## 4. Data layer and ingestion (DATA)

| ID | Sev | Finding | Where |
|---|---|---|---|
| DATA-1 | C | A Postgres connect failure at startup silently swaps in an empty in-memory catalogue | `src/repository/satellite_repo.rs:55-68` |
| DATA-2 | C | A memory-mode node poisons replicas through shared Redis keys | `satellite_repo.rs`; `src/cache/mod.rs` |
| DATA-3 | C | Upsert identity is the satellite name, not the NORAD id: all "COSMOS 2251 DEB" objects collapse into one record | `data_provider.rs:216, 601, 1010` |
| DATA-4 | C | Catalogue numbers ≥ 100000 are stored `% 100000` (a different real object); a missing id becomes 0; a test asserts the truncation | `src/services/pipeline.rs:161-163, 241`; `tests/pipeline_tests.rs:61` |
| DATA-5 | H | A feed that parses to zero records is recorded as a successful sync, and the freshness gate then blocks retries | `pipeline.rs:327-349, 428-449` |
| DATA-6 | H | No element-set validation: bad epoch becomes fabricated `26000.00000000`, missing B* becomes 0, one bad record discards the batch; create/update accept any strings | `pipeline.rs:177-291`; handler 200-294 |
| DATA-7 | H | An older element set can replace a newer one | `data_provider.rs:226-231, 611-621` |
| DATA-8 | H | "6-hour" refresh is effectively ~12 h with an immediate double pass; worker can die silently; byte slicing panics on non-ASCII | `pipeline.rs:169, 272, 288, 479-518` |
| DATA-9 | H | Concurrent syncs create duplicates; no provenance (source, fetch time, TLE epoch); `last_modified_date` bumped every sync | `data_provider.rs` |
| DATA-10 | H | TLE history stores ingest time as epoch, duplicates rows, grows without bound | `data_provider.rs:393-402, 512-521, 640-649` |
| DATA-11 | H | No air-gapped ingestion: CelesTrak is the only source | `pipeline.rs:295-299` |
| DATA-12 | H | PATCH can splice line 1 and line 2 from two element sets | `data_provider.rs:138-145, 494-510, 871-889` |
| DATA-13 | H | Cache invalidation is racy and replica-local; Redis failure at boot is permanent; Redis calls can hang | `src/cache/mod.rs:33-129` |
| DATA-14 | H | `migrations/` is never run; the ad hoc `CREATE TABLE IF NOT EXISTS` schema differs from it (no indexes/RLS; `pipeline_sync_history` only inline); schema errors are warnings | `data_provider.rs:296-372` |
| DATA-15 | H | Postgres TLS optional and unverified; plain `redis://` accepted | config |
| DATA-16 | M | Multi-statement writes are not transactional; group sync not atomic | `data_provider.rs:377-404` |
| DATA-17 | M | TLE formatting corrupts edge values: B* 5e-11 encodes as 0.5; 2-line files misparsed | `pipeline.rs:197-225, 363-378` |
| DATA-18 | M | No retry/backoff, no response size cap, redirects followed (including to HTTP) | `pipeline.rs:303-325` |
| DATA-19 | M | Undecodable cached value → 500 instead of a miss; `set_raw` ignores TTL in L1 | `src/cache/mod.rs:87-149` |
| DATA-20 | M | Hard deletes cascade history with no audit; fixed pool, no statement timeout | `data_provider.rs` |
| DATA-21 | M | Tests read ambient `POSTGRES_URI`/`REDIS_URL`/`SUPABASE_*` and could write to a real database | `tests/` |
| DATA-22 | L | Dead or misplaced dependencies: `tiered-cache`, empty `postgres` feature, `deadpool-redis` (test-only path), `cargo-husky` | `Cargo.toml` |

## 5. Build, deploy, supply chain, observability, tests, docs (OPS)

| ID | Sev | Finding | Where |
|---|---|---|---|
| OPS-1 | H | Railway health check targets `/health`, which has no route; Docker/compose checks fetch `/swagger-ui` | `railway.toml:6`; `Dockerfile:72`; `docker-compose.yml:72` |
| OPS-2 | H | `/docs` runs `redoc@latest` from a CDN on the API origin with no integrity hash; fails on isolated networks | `src/lib.rs:278-295` |
| OPS-3 | H | `utoipa-swagger-ui` build script downloads Swagger UI with `curl` unverified; air-gapped builds fail | `Cargo.toml:36` |
| OPS-4 | H | CI actions pinned by tag in a `contents: write` job; unpinned toolchain and npm tools | `.github/workflows/ci.yml` |
| OPS-5 | H | Deployed artifact is rebuilt from source, not the tested one; no SBOM, signature or provenance | `ci.yml:291-322` |
| OPS-6 | H | No dependency vulnerability or licence gate (`cargo audit`/`cargo deny`) | — |
| OPS-7 | M | Set-but-invalid settings silently default (`PORT`, cores, rate limits, `ENABLE_DISCOVERY_PIPELINE=TRUE` disables ingestion); default port 3000 vs documented 8080 | `src/config.rs`; `ratelimit/mod.rs` |
| OPS-8 | M | No graceful shutdown | `src/main.rs:51-55` |
| OPS-9 | M | No JSON logs, request ids, metrics or version endpoint; no access log at default level | — |
| OPS-10 | M | Floating base image tags; image build retries failing tests; no `.dockerignore`; no compose hardening (`read_only`, `cap_drop`) | `Dockerfile`; compose files |
| OPS-11 | M | CI: no `--locked`, default token permissions, shell injection via `custom_version`, no approval gate on production deploy, release job runs on PRs, no Postgres/Redis service | `ci.yml` |
| OPS-12 | M | Three TLS stacks (native-tls, rustls 0.21, rustls 0.23); advisories to confirm with a scanner: rsa 0.9 (RUSTSEC-2023-0071), jsonwebtoken 9 | `Cargo.lock` |
| OPS-13 | M | Cesium download has no hash check | `scripts/fetch-cesium.sh` |
| OPS-14 | L | No `rust-version`, toolchain file or release profile; version drift (tags v0.9.1, `Cargo.toml` 0.1.0) | `Cargo.toml` |
| OPS-15 | M | Tests that do not guard what they claim: OpenAPI sync test rewrites the file instead of failing; doppler test recomputes the implementation's formula; transit tests pass on zero results; Postgres/TLE-checksum tests check code pasted into the test; four Redis tests pass without Redis | `tests/` |
| OPS-16 | M | Documentation claims the code does not support: "SQLite fallback", port, `.env` loading, core defaults, "Defense-Grade Authentication", `SECURITY.md` key and write-auth statements, `CHANGELOG` stops at v0.1.1 | `README.md`; `SECURITY.md`; `DOCKER.md`; `CHANGELOG.md` |

## 6. Decisions that are the owner's

1. Whether self-registration should exist at all in production (this branch turns it off by default).
2. Who the machine-to-machine clients are and how their public keys are registered (SEC-4).
3. Which proxy terminates mTLS in production and from which addresses its header is trusted (SEC-5).
4. The migration replaces a password that is not an argon2id hash with `!` (SEC-3). A backup taken afterwards does not keep the old
   secret. A backup or replica from before it still does, and those accounts cannot log in until an operator sets a new hash.
5. Maximum TLE age a state may be served from (PHY-4).

## 7. Status

Read from the tree after the security merge (`cf302c5`), the physics merge (`3130b35`) and the deployment merge. Each line was
checked against the code named in the finding, or against the module that replaced it. Nothing in this section was reproduced on
a running server. "Fixed" means the defect described above is not what the code does now. "Partial" means a stated part remains.
"Open" means the finding still describes the code, or the behaviour was left as a product limit.

### Authentication and HTTP (SEC)

| ID | Status | What the code does now |
|---|---|---|
| SEC-1 | Fixed | Signup ignores any caller role and creates a viewer (`src/auth/handlers.rs`). |
| SEC-2 | Fixed | A missing or unreachable database stops startup. The `password123` accounts exist only with `ASTREA_ENV=development`. |
| SEC-3 | Fixed | Passwords are argon2id. A hash that is not argon2id is stored as `!` and cannot log in. |
| SEC-4 | Fixed | Token exchange accepts only clients in `M2M_CLIENTS_FILE`, each verified with its own key, with `aud`, `iss`, `exp` and a single-use `jti`. |
| SEC-5 | Partial | The certificate header is ignored unless `MTLS_TRUSTED_CERT_HEADER=true`, and the bundled Caddyfile strips it. A proxy that does not overwrite the header is still trusted when the flag is on. |
| SEC-6 | Fixed | Every request is limited in process first. Redis is optional and a Redis failure does not turn the limit off. |
| SEC-7 | Fixed | Production refuses to start without one matching pair of at least 2048 bits. Keys are loaded at startup. |
| SEC-8 | Fixed | `iss`, `aud`, `exp` and `nbf` are required. Leeway is 30 seconds. |
| SEC-9 | Partial | Issued tokens last one hour by default. There is still no revocation list, `jti` on access tokens, `kid` or overlap during key rotation. |
| SEC-10 | Fixed | `RATE_LIMIT_TRUSTED_PROXY_HOPS` counts from the right. The old boolean stops startup. |
| SEC-11 | Fixed | Redis URLs are redacted before they are logged (`src/config.rs` `redact_url`). |
| SEC-12 | Partial | Client responses use `ErrorResponse` and omit upstream URLs. Some internal errors are still one string, not a typed code. |
| SEC-13 | Fixed | Login of an unknown user verifies a dummy argon2id hash. Signup does not say why an address was refused. |
| SEC-14 | Fixed | `has_scope` is called from the role check on each route. |
| SEC-15 | Fixed | `POST /v1/scenes` requires a viewer token. Any authenticated role can still create a scene. |
| SEC-16 | Partial | The role is read from `app_metadata`, not `user_metadata`. Supabase tokens are still not the API's RS256 tokens; the API issues its own. |
| SEC-17 | Open | The `users` table is created by `migrations/`. Row-level security on that table was not re-checked as present. |
| SEC-18 | Fixed | Requests time out (`REQUEST_TIMEOUT_SECS`, default 60). The listener stops a header read after 10 seconds and caps connections at 256. Redis calls time out. |
| SEC-19 | Fixed | The viewer does not use `innerHTML`. |
| SEC-20 | Fixed | Responses set HSTS (one year, this host only), `nosniff`, `X-Frame-Options: DENY`, a CSP and `Cache-Control: no-store`. CORS is off unless `CORS_ALLOWED_ORIGINS` is set. |
| SEC-21 | Fixed | An empty `VIEWER_ASSETS_DIR` does not serve the working directory (`src/viewer.rs`). |
| SEC-22 | Partial | Authentication decisions are logged on `astrea::audit`, with the client address. Catalogue changes are not. |
| SEC-23 | Open | Any editor can change any satellite. There is no ownership model. |
| SEC-24 | Fixed | Passwords are 12 to 128 characters. |
| SEC-25 | Fixed | Compose passwords come from secrets or `.env`, Redis requires a password, and published ports bind `127.0.0.1` on the workstation stacks. |
| SEC-26 | Partial | Leeway is 30 seconds. Certificate binding still depends on the proxy header (SEC-5). |
| SEC-27 | Fixed | `/v1/auth/token` accepts JSON and `application/x-www-form-urlencoded`. |
| SEC-28 | Partial | Password, client-assertion and bearer fields use a handwritten `Debug` that prints `<redacted>` (`debug_output_never_contains_a_secret`). `.env` and `.env.*` are git-ignored, with `.env.example` kept. Signup and login still write the email as the audit `subject`. |

### Request path (REQ)

| ID | Status | What the code does now |
|---|---|---|
| REQ-1 | Fixed | Rayon jobs use `catch_unwind`. A panic becomes 500 for that job. |
| REQ-2 | Fixed | A non-positive conjunction window is rejected. Cost uses the clamped duration, not zero. |
| REQ-3 | Partial | Cancelling a job, or the 25 second job limit, cancels its token and holds the lane until the job returns. Routes that never poll the token can still run to the next poll. |
| REQ-4 | Partial | Scene labels and sensor names are length-checked before the job. The amplification bound was not re-measured. |
| REQ-5 | Open | Supabase non-2xx handling was not re-read past the service-role warning. Treat an empty catalogue from Supabase as unverified. |
| REQ-6 | Partial | Computed results are keyed by satellite content. Conjunction and decay keys were not re-derived here. |
| REQ-7 | Fixed | Observer latitude, longitude and altitude are range-checked. Altitude is metres, including Doppler (`alt`, not `alt_km`). |
| REQ-8 | Partial | `maxDistanceKm` must be finite and positive, and results are capped by `limit`. A large but legal threshold still screens every pair inside it. |
| REQ-9 | Partial | Over-cost searches return 422. The apogee/perigee shell prefilter exists. The old "500 at 646 satellites" number was not re-run. |
| REQ-10 | Partial | CZML pass sampling widens the step so a pass stays within the sample cap. A cap miss is still an error. |
| REQ-11 | Partial | Propagation more than 365 days from the element-set epoch is refused. Inside that window a deep-space step count was not re-measured. |
| REQ-12 | Fixed | The L1 cache is bounded by bytes (`l1_is_bounded_by_bytes_not_entries`). |
| REQ-13 | Open | The off-by-one sample count was not re-checked. |
| REQ-14 | Partial | Release builds enable overflow checks, so a wrapping duration panics into the job's `catch_unwind` instead of wrapping. |
| REQ-15 | Open | Horizon-mask cost was not re-checked. |
| REQ-16 | Partial | A bad element set is reported in `skipped` on catalogue scans. A sensor schedule that still fails the whole request was not re-checked. |
| REQ-17 | Open | Catalogue routes still load the catalogue for the scan. |
| REQ-18 | Partial | `ErrorResponse` is the HTTP error body. Substring matching of "not found" was not re-checked on every cache path. |
| REQ-19 | Partial | Overhead returns 200 with `satellite: null` and `skipped`. Next-visible returns null pass fields when nothing qualifies. |
| REQ-20 | Partial | Out-of-range observer coordinates are 400. Some search windows are still clamped and the clamp is returned on the response. |
| REQ-21 | Fixed | Doppler takes `alt` in metres, the same unit as the other observer routes. Unknown query names are still ignored by serde. |
| REQ-22 | Partial | The default quota is still 5 against 3 express and 1 heavy lane. One user cannot hold every slot of a lane. |
| REQ-23 | Partial | 429 and 503 carry `Retry-After`. OpenAPI coverage of every status was not re-counted. |
| REQ-24 | Fixed | A cached computation is not refused because another user's quota is exhausted. |
| REQ-25 | Partial | `format` must be one of the listed values. Duplicate sensor ids and mask azimuth were not re-checked. |
| REQ-26 | Open | Whether `execute_compute` is still unused outside tests was not re-checked. |
| REQ-27 | Open | The collision-probability route still runs the quadrature on the compute pool; the step count was not re-counted. |

### Astrodynamics (PHY)

| ID | Status | What the code does now |
|---|---|---|
| PHY-1 | Partial | Catalogue scans list objects they could not evaluate in `skipped` and set `isComplete`. A failure is no longer dropped with `.ok()` on the paths the physics commit rewrote. |
| PHY-2 | Partial | A non-finite probability is an error. Dilution sets `isDiluted` and `maxCollisionProbability` instead of "Negligible". A slow encounter is "Indeterminate". The miss angle is not silently 0 when the axes differ. The short-encounter model itself is unchanged. |
| PHY-3 | Fixed | A non-finite state or a state inside the Earth is an error, including the word "decayed". |
| PHY-4 | Partial | Times more than 365 days from the element-set epoch are 422. There is still no staleness field, and 365 days is a fixed cap, not an operator setting (section 6). |
| PHY-5 | Open | The TCA bracket tolerance was not re-measured against the 0.1 second finding. |
| PHY-6 | Fixed | Screening keeps every local minimum and returns the closest `limit`, with `isTruncated` when more exist. |
| PHY-7 | Fixed | Maneuvers and anomalies read `tle_history`. Fewer than two element sets is an error, not "0 detected". `InsufficientData` is the status when there are not enough residuals for a verdict. |
| PHY-8 | Open | The transit sample grid was not re-measured. |
| PHY-9 | Fixed | Lunar position uses the Meeus truncated series in `src/services/lunar.rs`. The formula note says about 10 arcseconds, not the old 1.27 degree drop. |
| PHY-10 | Partial | Pass edges are bisected. Whether peaks between samples are refined, and whether passes under 10 seconds are kept, was not re-measured. |
| PHY-11 | Open | Decay bands still describe perigee, not a computed lifetime. |
| PHY-12 | Fixed | `visualMagnitude` is gone. Magnitude is not computed. |
| PHY-13 | Partial | Visibility is checked on a grid across the pass, not only at peak elevation, and a geometry failure is an error. |
| PHY-14 | Open | Mount-rate sampling near zenith was not re-measured. |
| PHY-15 | Open | Terrain samples between mask checks were not re-measured. |
| PHY-16 | Open | SGP4 still uses the constants the crate was built with. The WGS-72 versus WGS-84 difference is unchanged. |
| PHY-17 | Open | The Foster quadrature collapse for a tiny sigma was not re-checked. The hard-body radius no longer has a silent default on the request when the caller omits a required sigma. |
| PHY-18 | Partial | Non-finite geometry is an error on the paths the physics commit rewrote. A default footprint or period was not re-searched. |
| PHY-19 | Open | Handover overlap for nested passes was not re-checked. |
| PHY-20 | Partial | Residuals are unset until three prior rates exist. The threshold values were not given a noise basis. |
| PHY-21 | Partial | Relative-motion responses no longer claim a docking box from a single TLE pair in the formula note. The 0.1 m/s rounding was not re-checked. |
| PHY-22 | Fixed | GeoJSON positions use metres. |
| PHY-23 | Open | Bowring, ΔAT and refraction were not changed. |
| PHY-24 | Partial | `ASTRODYNAMICS_FORMULAS.md` was rewritten with the physics fixes. A fresh 18-way diff against the code was not repeated here. |

### Data and ingestion (DATA)

| ID | Status | What the code does now |
|---|---|---|
| DATA-1 | Fixed | Postgres or Supabase that cannot be reached stops startup. Memory is development only. |
| DATA-2 | Partial | The catalogue cache is process-local. Shared Redis still holds computed results; a development process pointed at a shared Redis was not re-tested. |
| DATA-3 | Fixed | Satellites are unique by catalogue number. |
| DATA-4 | Fixed | Numbers from 100000 to 339999 are stored in Alpha-5 form and resolved before SGP4. They are not reduced modulo 100000. |
| DATA-5 | Partial | A sync reports `rejectedCount` per group. Whether a zero-record feed is still a successful sync was not re-read. |
| DATA-6 | Partial | Ingest validation rejects element sets and counts them. Create and update validation was not re-read field by field. |
| DATA-7 | Open | Whether an older element set can replace a newer one was not re-read. |
| DATA-8 | Partial | The background interval is six hours. A silent worker death and non-ASCII slicing were not re-checked. |
| DATA-9 | Partial | Element sets record source and fetch time on the migration path described in DOCKER.md. Concurrent sync locking was not re-read. |
| DATA-10 | Open | TLE history is kept. Deleting it would change maneuver and anomaly results. |
| DATA-11 | Fixed | `DISCOVERY_FEED_URL` or `DISCOVERY_FEED_DIR` can replace CelesTrak. |
| DATA-12 | Open | Whether PATCH can splice line 1 and line 2 was not re-read. |
| DATA-13 | Partial | Redis reconnects in the background and calls time out. Invalidation across replicas was not re-tested. |
| DATA-14 | Fixed | Startup applies `migrations/` with sqlx. Supabase still cannot; the operator applies them. |
| DATA-15 | Open | `sslmode` is the operator's string. Plain `redis://` is still accepted. |
| DATA-16 | Partial | Batch upserts are one statement. Group sync atomicity was not re-read. |
| DATA-17 | Open | TLE exponent formatting of edge values was not re-checked. |
| DATA-18 | Open | Redirect and response-size behaviour of the feed client was not re-checked. |
| DATA-19 | Fixed | An undecodable cached value is a miss and is overwritten. |
| DATA-20 | Open | Deletes still cascade history, and there is no statement timeout in the finding's sense. |
| DATA-21 | Open | Whether tests still read ambient `POSTGRES_URI` was not re-checked. |
| DATA-22 | Open | `cargo-husky` is still a dev-dependency. The other named crates were not re-audited. |

### Build, deploy and docs (OPS)

| ID | Status | What the code does now |
|---|---|---|
| OPS-1 | Fixed | `/health` and `/ready` exist and are what the image and Railway check. |
| OPS-2 | Fixed | `/docs` redirects to the self-hosted Swagger UI. Nothing is loaded from a CDN. |
| OPS-3 | Fixed | `utoipa-swagger-ui` is built with the `vendored` feature. |
| OPS-4 | Partial | Actions and tools are pinned in the current CI file. A line-by-line token-permission pass was not repeated. |
| OPS-5 | Open | Railway rebuilds from the Dockerfile. Images are not signed and no SBOM is published. |
| OPS-6 | Fixed | `make deny` and `deny.toml` check advisories, licences and sources. |
| OPS-7 | Fixed | Invalid settings stop startup instead of falling back. The default port is 8080. |
| OPS-8 | Fixed | The process drains for `SHUTDOWN_GRACE_SECS` (default 25) on SIGTERM. |
| OPS-9 | Partial | Each request is logged at info with status and latency, and `LOG_FORMAT=json` exists. There is no metrics endpoint and no version endpoint. |
| OPS-10 | Partial | Base images are pinned by digest, the image build fails on a failing test, and `.dockerignore` exists. Compose hardening of every file was not re-listed. |
| OPS-11 | Partial | CI jobs are read-only unless they publish, and pull requests cannot release. The rest of the finding was not re-walked. |
| OPS-12 | Partial | Token signing moved from jsonwebtoken 9 and `ring` to jsonwebtoken 10 with non-FIPS `aws-lc-rs`. `ring` remains on the rustls path to PostgreSQL. `cargo deny` is the advisory check. |
| OPS-13 | Fixed | The Cesium download is pinned and checked; see the viewer hardening merge. |
| OPS-14 | Open | `Cargo.toml` is still 0.1.0 and does not follow the git tags. |
| OPS-15 | Partial | `make openapi` fails when `api-docs/openapi.json` is stale. The other named tests were not each re-opened. |
| OPS-16 | Partial | README, DOCKER, SECURITY and the deploy notes were rewritten against the code in this integration. A claim that still names `RATE_LIMIT_TRUST_FORWARDED_FOR` as a live setting is a bug. |

Section 6 is unchanged: signup in production, the machine-client list, which proxy may set the certificate header, the plaintext-password migration, and a TLE age below 365 days are still the owner's choices.
