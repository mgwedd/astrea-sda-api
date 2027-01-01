# Astrea SDA API & Fern SDK Release Process

This document defines the release lifecycle, versioning policy, and standard operating procedures (SOP) for the **Astrea SDA API** and its generated multi-language **Fern SDKs** (TypeScript, Python, Go, Java, Rust).

---

## 1. Release Philosophy & Governance

Astrea follows [Semantic Versioning 2.0.0 (SemVer)](https://semver.org/):

$$\text{Version} = \text{MAJOR} . \text{MINOR} . \text{PATCH}$$

| Release level | Trigger | Commits since the last tag | SDKs built |
|---|---|---|---|
| **PATCH** | Push to `main` | `fix`, `perf` | Yes, all 5 |
| **MINOR** | Push to `main` | `feat` | Yes, all 5 |
| **None** | Push to `main` | anything else (`docs`, `chore`, `refactor`, ...) | No tag, no release |
| **MAJOR** | Manual `workflow_dispatch`, or a pushed tag | `feat!`, `fix!`, `BREAKING CHANGE:` | Yes, all 5 |

> [!IMPORTANT]
> `scripts/next-version.sh` decides the version. A breaking commit on `main` makes the `version` job fail, so nothing is released
> or deployed until a maintainer runs the workflow by hand and confirms the breaking change.

---

## 2. Automated Routine Releases (Minor & Patch)

Continuous Delivery is fully automated for backward-compatible changes:

1. **Pull request**: commit and title checks, `cargo fmt`, Clippy, the test suite, the end-to-end suite (in memory, and with
   PostgreSQL and Redis), `cargo deny`, the production image, SDK generation, and a comparison of `api-docs/openapi.json` with the
   target branch that fails when a change breaks clients.
2. **Merge to `main`**: the same checks, then a GitHub release with the SDK archives and `SHA256SUMS` when there is something to
   release, the deployment to Railway if `RAILWAY_TOKEN` is set, and the OpenAPI document on GitHub Pages.

`CHANGELOG.md` is written by hand; CI does not commit to `main`.

---

## 3. Major Version Release SOP (Breaking Upgrades)

When releasing a major breaking version (e.g. `v1.0.0` $\rightarrow$ `v2.0.0`), follow this procedure:

### Phase 1: Advance Deprecation in `v1.x`
Before removing or breaking an endpoint or schema:
1. Mark the route/field with `#[deprecated]` and `utoipa(deprecated = true)`.
2. Add RFC 8594 `Deprecation` and `Sunset` HTTP response headers.
3. Allow a minimum 30-day deprecation window for downstream SDK consumers.

### Phase 2: Documentation & Migration Guide
Create `docs/MIGRATION_V1_TO_V2.md` documenting:
- Exact list of removed endpoints, renamed parameters, and altered response types.
- Side-by-side migration code samples in **TypeScript**, **Python**, **Go**, **Java**, and **Rust**.

### Phase 3: Triggering the Major Release
Major version releases can be triggered through either of two authorized paths:

#### Option A: Manual GitHub Actions Cockpit (`workflow_dispatch`)
1. In GitHub, go to **Actions** $\rightarrow$ **CI**.
2. Click **Run workflow** on branch `main`.
3. Configure the inputs:
   - `release_type`: `major`.
   - `custom_version`: for example `2.0.0`; leave it blank to increment the current major version.
   - `confirm_breaking`: check the box.
4. Click **Run workflow**.

*Or trigger via GitHub CLI:*
```bash
gh workflow run ci.yml \
  --ref main \
  -f release_type=major \
  -f confirm_breaking=true
```

> [!WARNING]
> Without `confirm_breaking`, a change of the major version fails the `version` job, and nothing is released.

#### Option B: Annotated Git Tag
Push an annotated git tag directly from an authorized repository maintainer machine:
```bash
git checkout main
git pull origin main
git tag -a v2.0.0 -m "Release v2.0.0 - Major Architecture & API Overhaul"
git push origin v2.0.0
```

---

## 4. Multi-Language SDK Artifacts

Every completed SDK release packages the following archives under GitHub Releases:

| Artifact Name | Language | Target Client Ecosystem |
|---|---|---|
| `astrea-sda-api-sdk-typescript.tar.gz` | TypeScript / JavaScript | Node.js 18+, Bun, Deno, Web |
| `astrea-sda-api-sdk-python.tar.gz` | Python | Python 3.8+ (`pip`, `poetry`, `pdm`) |
| `astrea-sda-api-sdk-go.tar.gz` | Go | Go modules (`go get`) |
| `astrea-sda-api-sdk-java.tar.gz` | Java | JVM 11+, Maven, Gradle |
| `astrea-sda-api-sdk-rust.tar.gz` | Rust | Cargo, `crates.io` |

Downstream package maintainers can download and publish these archives directly to npm, PyPI, crates.io, and Maven Central.
