# Changelog

Notable changes to the Astrea SDA API. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and versions
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The versions below are git tags. Each one also has generated notes on the
[releases page](https://github.com/mgwedd/astrea-sda-api/releases). The version in `Cargo.toml` and
`api-docs/openapi.json` does not follow the tags yet.

---

## Unreleased

Security hardening. [DOCKER.md](DOCKER.md#upgrading-to-the-hardened-version) lists what to do when upgrading.

### Breaking
- Production is the default mode (`ASTREA_ENV`). The API no longer starts without durable storage and signing keys, or with an invalid
  setting. In-memory storage, built-in accounts and temporary keys need `ASTREA_ENV=development`.
- Tokens must carry `iss`, `aud`, `exp` and `nbf`. Issued tokens last one hour instead of 24.
- Signup no longer accepts a role, always creates a viewer, and is off in production by default.
- Passwords are stored as argon2id hashes and have 12 to 128 characters. Accounts with plain-text passwords cannot log in.
- Token exchange accepts only machine clients registered in `M2M_CLIENTS_FILE`, each with its own key.
- `X-Client-Cert-Fingerprint` is ignored unless `MTLS_TRUSTED_CERT_HEADER=true`.
- Cross-origin requests are refused unless `CORS_ALLOWED_ORIGINS` allows the origin.
- `RATE_LIMIT_TRUSTED_PROXY_HOPS` replaces `RATE_LIMIT_TRUST_FORWARDED_FOR` and `TRUST_FORWARDED_FOR`.
- Satellites are unique by catalogue number.
- Element sets more than 365 days from the requested time are refused with 422.
- `GET /v1/satellites/overhead` answers 200 with `satellite: null` for an empty sky, and lists the objects it could not evaluate in `skipped`.
- GeoJSON heights are in metres, as RFC 7946 requires.
- `DISCOVERY_SYNC_GROUPS` and `PIPELINE_MAX_AGE_HOURS` stop startup when invalid. `POST /v1/pipelines/sync` uses the same defaults (6 hours, was 12).
- Compose files read their passwords from `.env`. Existing volumes keep the old password.
- Make targets removed: `prod-up`, `build-dev`, `build-prod`, `sdk-all`, `sdk-py`, `sdk-typescript`. `make jwt` takes `SUBJECT=` instead of `USER=`.

### Added
- `GET /health` and `GET /ready`, used by the Docker, Compose and Railway health checks.
- `BOOTSTRAP_ADMIN_EMAIL` and `BOOTSTRAP_ADMIN_PASSWORD` create the first administrator.
- Graceful shutdown, a request timeout and a request size limit.
- `make deny` and a CI job check dependencies for advisories, licences and sources.
- `make qa-all` runs the end-to-end checks against PostgreSQL and Redis.
- `SUPABASE_SERVICE_ROLE_KEY` for data writes, and `LOG_FORMAT=json`.
- `rejectedCount` in pipeline sync results: element sets that failed validation.
- Catalogue numbers from 100000 to 339999, in Alpha-5 form (`A0057` is 100057). Feed records above 99999 used to be dropped.

### Changed
- Container base images, GitHub Actions and downloaded tools are pinned. Containers run read-only, without capabilities, and publish
  their ports on `127.0.0.1` only. Redis requires a password.
- A failing test fails the image build; it used to be retried.
- CI jobs have read-only access unless they publish. Pull requests cannot release or deploy.
- `make smoke` only reads.
- Redis calls have a time limit, so a slow cache no longer holds up requests.
- `jsonwebtoken` 10 with aws-lc-rs (not the FIPS feature) signs and verifies tokens. Other dependencies with known advisories are updated.
- A compute job waits at most 25 seconds and then answers 504. Waiting for a lane is a separate 30 second limit and answers 503.
- Pass and next-visible responses include `bestVisibleTime`, the highest optically visible instant. They no longer include `visualMagnitude`; magnitude is not computed.
- Observer altitude is metres (`alt` on the query, `observerAltM` on pass responses). Doppler used to take `alt_km`. Satellite heights stay in kilometres.
- Conjunction search takes `limit` and sets `isTruncated` when more minima were found than are returned. A missing miss angle is no longer treated as 0 when the two covariance axes differ.
- The viewer opens a conjunction scene at the closest approach. The marker packet carries `closestApproachTime` and `missDistanceKm`. The sphere is a miss-distance scale, not a keep-out volume.

### Fixed
- Conjunction screening, passes, transits and look angles return errors where they used to substitute defaults.
  [ASTRODYNAMICS_FORMULAS.md](ASTRODYNAMICS_FORMULAS.md) describes the corrected calculations.
- The viewer no longer renders satellite names as HTML (stored cross-site scripting).
- Callers who share a cached computation are no longer refused because another user's quota is exhausted.
- `make openapi` fails when `api-docs/openapi.json` is out of date; it used to rewrite the file and pass. `make openapi-update` rewrites it.
- The Caddy gateway no longer passes on client-certificate headers sent by the caller.
- README, DOCKER, SECURITY and the QA plan described features and defaults the API did not have.

---

## Released versions since v0.1.1

| Version | Date | Changes |
| :--- | :--- | :--- |
| v0.11.0 | 2026-10-24 | Sensor schedules (#84) |
| v0.10.1 | 2026-10-24 | Fix for untracked rate limits (#82) |
| v0.10.0 | 2026-10-24 | Viewer: compare mode and deep links (#80) |
| v0.9.1 | 2026-10-24 | View benchmarks (#81) |
| v0.9.0 | 2026-10-24 | More CZML layers (#79) |
| v0.8.0 | 2026-10-24 | `POST /v1/scenes` (#77), compute refactoring (#78) |
| v0.7.0 | 2026-10-12 | `/viewer` (#76) |
| v0.6.0 | 2026-10-07 | CZML output (#72) |
| v0.5.0 | 2026-10-04 | Equinoctial elements and frame conversion (#66) |
| v0.4.1 to v0.4.4 | 2026-10-04 | Formula specification (#64, #68), CI fix (#67), `/v1/astrodynamics/overhead` alias removed (#69) |
| v0.4.0 | 2026-10-04 | Pass schedules, relative motion, decay watch, collision probability (#63) |

---

## v0.2.0 and v0.3.0 - 2026-10-04

### Added
- **CelesTrak Anti-Spam & Timestamp Freshness Gating**: Implemented `max_age_hours` (configurable limit e.g. 6h, 12h, 7 days) and `force` flags on `POST /v1/pipelines/sync` with persistent sync timestamp tracking in Postgres (`pipeline_sync_history`), in-memory data provider, and Redis/TieredCache. Outbound CelesTrak requests are automatically skipped if local data was synced within the freshness window, protecting upstream CelesTrak infrastructure from rate-limiting and redundant polling.
- **Intuitive Pipeline Sync Defaults & Multi-Group Support**: Enhanced `POST /v1/pipelines/sync` to default to `curated` (syncing `stations`, `visual`, and `last-30-days`), support `all` or comma-separated groups (`?group=stations,visual`), return per-group sync breakdowns with available group listings, and dynamically configure background ingestion via `DISCOVERY_SYNC_GROUPS`.
- **Strict Pipeline Group Validation**: Added 400 Bad Request error handling with helpful error messaging when unsupported or misspelled group names are provided (preventing silent fallback to space stations).
- **Manual Release Dispatch (`workflow_dispatch`)**: Added manual release workflow in GitHub Actions with mandatory explicit consent checkbox for Major breaking releases.
- **Selective SDK Generation**: Automatically skips Fern SDK compilation and distribution on purely `chore:` or `docs:` releases to reduce CI compute and artifact noise.
- **Pre-EA Risk Test Suite**: Comprehensive automated test suite in `tests/pre_ea_risk_remediation_tests.rs` auditing all 5 critical risk remediations.
- **Root CHANGELOG.md**: Automated changelog synchronization tracking all SemVer API and SDK releases.
- **Automated Commitlint & PR Title Validation**: Enforced Conventional Commits on git commits and pull request titles with automated GitHub Actions verification.
- **`make deploy-check`**: Lints `deploy/helm/astrea-sda-api` and checks `terraform fmt` under `deploy/terraform`.

### Fixed
- **PostgreSQL Multi-Statement Query Execution**: Isolated schema migrations in `PostgresDataProvider::connect` into discrete DDL commands to prevent prepared statement protocol errors.
- **M2M PK JWTCA Assertion Deserialization**: Added `#[serde(default)]` to `role` on `Claims` so standard RFC 7523 client assertions without a `role` field decode cleanly and default to `editor`.
- **Tooling & Script Sanitation**: Added `-q` quiet flag and stderr log routing in `scripts/make-jwt.sh` for clean 3-part RS256 token capture.
- **HTTP Error Status Mapping**: Standardized SGP4 parsing errors strictly to 422 Unprocessable Entity and missing lookups to 404 Not Found.

### Security
- **Authentication**: Enforced Bearer JWT authentication across all operational satellite, astrodynamics, and pipeline endpoints with granular RBAC enforcement (`viewer` for queries, `editor` for writes, `admin` for deletions and pipeline sync).
- **Strict Defense-in-Depth Auth**: Enforced Bearer JWT authentication across all 18 operational satellite, astrodynamics, and pipeline endpoints with granular RBAC enforcement (`viewer` for queries, `editor` for writes, `admin` for deletions and pipeline sync).
- **Deployment configuration**: Production install files live under `deploy/`. The settings the current process reads are in Unreleased above, including `RATE_LIMIT_TRUSTED_PROXY_HOPS`, `LOG_FORMAT` and `SUPABASE_SERVICE_ROLE_KEY`.

---

## v0.1.1 - 2026-10-02

### Added
- **Distributed Redis Rate Limiter**: Implemented sliding window and token bucket rate limiting algorithms with fallback `NoOpLimiter` when Redis is disconnected.
- **Compute Complexity Gatekeeper**: Added express vs heavy compute swimlanes to prioritize low-latency queries while preventing thread pool exhaustion on long-interval propagation.
- **L1/L2 Tiered Cache**: Integrated single-flight coalescing funnel with in-memory Moka L1 cache and optional Redis L2 cache.
- **Open-Source Caddy Gateway**: Integrated OSS reverse proxy with automatic local HTTPS and TLS termination.
- **End-to-End QA Testing Suite & Plan**: Comprehensive verification suite covering all 20 OpenAPI endpoints, auth flows, and edge cases (`docs/QA_TESTING_PLAN.md`).

### Fixed
- **SQLx 0.8.6 Upgrade**: Upgraded `sqlx` dependency to resolve Rust future incompatibility warnings.

---

## v0.1.0 - 2026-10-01

### Added
- **SGP4 Orbit Propagation Engine**: Pure Rust astrodynamics engine for satellite state vector calculations, look angles, and next-pass visibility.
- **Satellite Ground Track & GeoJSON Streaming**: Endpoints for satellite subpoints, footprints, and Cesium/Leaflet GeoJSON visualizations.
- **RF Doppler Shift & Illumination Analysis**: RF carrier frequency shift estimation and solar eclipse / twilight state detection.
- **Satellite Conjunction & Transit Search**: Orbital conjunction detection (CPA) and solar/lunar transit predictions.
- **Modular Authentication Architecture**: RS256 asymmetric JWT verification, RFC 7523 M2M PK JWTCA assertion exchanges, and RFC 8705 certificate-bound access tokens.
- **PostgreSQL & In-Memory Repositories**: Dual persistence drivers supporting standalone in-memory execution and PostgreSQL / Supabase storage.
- **OpenAPI 3.0 & Fern SDK Generation**: Fully documented OpenAPI 3.0 specification with automated Fern client generator for TypeScript, Python, Go, Java, and Rust.
