# Security policy

## Reporting a vulnerability

Do not open a public issue. Write to **michael@astrealabs.com** with:

1. a description of the vulnerability and its impact;
2. the steps or a script that reproduce it;
3. the affected version or commit, and a proposed fix if you have one.

Fixes are made on `main` and published with the next release. There are no maintenance branches for older releases.

## What the API does

**Startup.** Production is the default mode. The API refuses to start without durable storage, without a matching pair of RSA
keys of at least 2048 bits, or with an invalid security setting. Accounts with known passwords, in-memory storage and temporary
keys exist only with `ASTREA_ENV=development`. Never use that setting on a reachable system.

**Access tokens.** Every endpoint under `/v1` needs an RS256 token, except login, signup and token exchange. Other algorithms are
rejected, which rules out the HS256/RS256 confusion attack ([`src/auth/jwt.rs`](src/auth/jwt.rs)). `iss`, `aud`, `exp` and `nbf` are
required and checked. Tokens last one hour by default. They cannot be revoked one by one; replacing the signing key invalidates
all of them.

**Authorization.** A request needs the role and the scope for its action. Signup always creates a viewer.

**Passwords.** They are stored as argon2id hashes. Ten failed logins from one client address lock that pair for 15 minutes. Thirty
failures across addresses slow that account by two seconds; the right password still works. The count is kept in each API process,
keyed by the account and the client address. A correct login clears that pair and the account-wide count, not other addresses.

**Machine clients.** Only clients registered by the operator can exchange an assertion for a token. Each one signs with its own key.
An assertion is spent once in Postgres when that is the account store, otherwise in Redis when `REDIS_URL` is set, and in the API
process only when neither is configured. If that shared store is configured and unreachable, token exchange fails rather than
accepting the assertion again.

**Certificate-bound tokens.** The API relies on the TLS-terminating proxy to report the client certificate, and only when
`MTLS_TRUSTED_CERT_HEADER=true`. If callers can reach the API without passing that proxy, they can forge the header.

**Load.** Requests are rate-limited per client, with a stricter limit for login, signup and token exchange. Computations are limited by
size, by thread pool and per user. Requests have a time and a size limit. The listener closes a connection that sends no complete request
head within 75 seconds and accepts at most 256 connections. Completed requests are logged at info with the status and the latency.

**Browsers.** Cross-origin calls are refused unless `CORS_ALLOWED_ORIGINS` allows the origin. The viewer keeps its token in memory only.
Its content security policy allows `wasm-unsafe-eval` for CesiumJS, but not `unsafe-eval` ([docs/VIEWER.md](docs/VIEWER.md)).

**Audit.** Authentication decisions are always logged, with the target `astrea::audit`
([DOCKER.md](DOCKER.md#checklist)).

## What the operator does

TLS, network isolation, database encryption and backups, secret storage and log retention are outside the API.
[DOCKER.md](DOCKER.md#checklist) has the checklist.

- Never commit keys or `.env`. Git ignores `.keys/` and `.env`, and the Docker build context excludes them.
- Do not use the development keys from `.keys/` in a deployment.
- `/docs` redirects to the self-hosted Swagger UI. Block that path at the proxy where a public API document is not acceptable.

## Supply chain

`Cargo.lock` fixes all Rust dependencies; base images and GitHub Actions are pinned by digest or commit. CI checks dependencies against
the RustSec advisory database, a licence list and the allowed sources. [`deny.toml`](deny.toml) lists every accepted advisory with
the reason. Images and releases are not signed, and no SBOM is published.

This repository contains no external audit report or security certification, and claims none.

### Rate limiting and compute shielding

Heavy astrodynamics compute endpoints are protected by static complexity evaluation (an O(1) gatekeeper), global concurrency semaphores, and per-user identity quotas (`DashMap<String, Arc<Semaphore>>`).

### Deployment and compliance

Production install files are in [`deploy/`](deploy/). [`docs/COMPLIANCE.md`](docs/COMPLIANCE.md) records what those files configure and which FedRAMP and DoD controls they do not meet. Nothing in that note is an authorization. Token signing uses `jsonwebtoken` 10 with `aws-lc-rs` and without its FIPS feature, so this build is not a FIPS-validated module.
