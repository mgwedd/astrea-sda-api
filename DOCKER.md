# Containers and deployment

- [Production deployment](#production-deployment)
- [Upgrading to the hardened version](#upgrading-to-the-hardened-version)
- [Local stacks](#local-stacks)

## The image

`Dockerfile` builds an Alpine image with the API binary and the CesiumJS files for `/viewer`. It contains no reverse
proxy: TLS terminates in front of it.

- Base images are pinned by digest, dependencies by `Cargo.lock`.
- The test suite runs during the build, and a failing test fails the build.
- The process runs as uid 10001 and cannot write to its own files. The root file system can be read-only.
- It listens on port 8080. The image's health check calls `/health`.
- `.dockerignore` admits only the files the build needs, so `.env`, `.keys/` and `.git` never reach the build context.

```bash
make build                                         # astrea-sda-api:latest
make build IMAGE=registry.example.com/sda:1.2.3
```

## Production deployment

The API expects a load balancer or ingress that terminates TLS and forwards plain HTTP to port 8080.
`docker-compose.yml` is for a workstation; do not deploy it.

Install files for AWS, Google Cloud, Azure, an existing cluster, k3s, RKE2, Compose, and systemd are in [`deploy/`](deploy/). Start with [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md). The production image stays one unprivileged process. Terminate TLS on the load balancer or on a separate proxy. Do not put Caddy, Nginx, or any other proxy in that image.

A minimal start with keys mounted as secrets:

```bash
docker run --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges \
  --stop-timeout 30 -p 10.0.0.10:8080:8080 \
  -v /etc/astrea/keys:/run/secrets/astrea:ro \
  -e RSA_PRIVATE_KEY_FILE=/run/secrets/astrea/rsa_private.pem \
  -e RSA_PUBLIC_KEY_FILE=/run/secrets/astrea/rsa_public.pem \
  -e POSTGRES_URI -e REDIS_URL -e BOOTSTRAP_ADMIN_EMAIL -e BOOTSTRAP_ADMIN_PASSWORD \
  astrea-sda-api:latest
```

[README.md](README.md#configuration) lists every variable.

### Checklist

**Configuration**

- [ ] `ASTREA_ENV` is unset or `production`.
- [ ] `POSTGRES_URI` uses TLS with certificate verification (`?sslmode=verify-full`) and an account of its own. That
      account owns the schema, because the API applies migrations at startup. For a private CA add `sslrootcert=/path/ca.pem`.
- [ ] The signing key pair was generated for this deployment and is not the one from `.keys/`:
      `openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out rsa_private.pem` and
      `openssl pkey -in rsa_private.pem -pubout -out rsa_public.pem`. The private key comes from a secret store and is
      readable by uid 10001 only.
- [ ] `BOOTSTRAP_ADMIN_EMAIL` and `BOOTSTRAP_ADMIN_PASSWORD` are set for the first start. While they stay set, every
      start resets that account to this password. Remove them if you manage the account another way.
- [ ] `AUTH_ALLOW_SIGNUP` is unset, unless anyone may create a viewer account.
- [ ] `CORS_ALLOWED_ORIGINS` is unset or lists exact origins.
- [ ] `M2M_CLIENTS_FILE` contains only clients in use, each with its own key and the lowest sufficient role.

**Network**

- [ ] Only the load balancer can reach port 8080.
- [ ] The load balancer accepts TLS 1.2 or later and redirects or refuses plain HTTP.
- [ ] `RATE_LIMIT_TRUSTED_PROXY_HOPS` equals the number of your own proxies that append to `X-Forwarded-For`. Too low, and all
      clients behind the proxy share one limit; too high, and clients can choose their own address.
- [ ] `MTLS_TRUSTED_CERT_HEADER` is unset, or the proxy verifies client certificates and overwrites the header as described in
      [caddy/README.md](caddy/README.md#client-certificates-rfc-8705).
- [ ] PostgreSQL and Redis are not reachable from outside. Redis requires a password and shares a
      private network with the API: TLS to Redis (`rediss://`) has not been tested.
- [ ] Outbound HTTPS to `celestrak.org` is allowed, or `DISCOVERY_FEED_URL` or `DISCOVERY_FEED_DIR` names another source, or
      `ENABLE_DISCOVERY_PIPELINE=false`.

**Operation**

- [ ] The orchestrator uses `/health` for liveness and `/ready` for readiness. With `/ready` as a liveness check, a database
      outage would restart every instance.
- [ ] The stop timeout is longer than `SHUTDOWN_GRACE_SECS` (25 seconds).
- [ ] With more than one instance, `REDIS_URL` is set. Without it, every instance counts rate limits on its own. Login lockouts stay
      in each process either way: ten failures from one client address lock that pair for 15 minutes, and thirty failures across
      addresses add a two-second delay. An assertion is spent once in Postgres, or in Redis when that is the configured store, and
      in the process only when neither is.
- [ ] Behind one proxy that appends `X-Forwarded-For` (workstation Caddy does), set `RATE_LIMIT_TRUSTED_PROXY_HOPS=1`. The compose
      files and `scripts/docker-dev-hot.sh` do. The API is also published on `127.0.0.1`. A client that connects there directly can
      set `X-Forwarded-For`. That is accepted because the port is loopback-only.
- [ ] Redis runs with `--maxmemory 256mb --maxmemory-policy noeviction`, so a full instance refuses new keys instead of evicting
      assertion or rate-limit keys.
- [ ] CPU limits leave room for `MAX_EXPRESS_CORES` + `MAX_HEAVY_CORES` threads.
- [ ] Database backups exist and a restore has been tried.
- [ ] Logs are collected. Audit records (logins, lockouts, signups, token exchanges, rejected tokens) use the log target
      `astrea::audit` and are written whatever `RUST_LOG` says. `LOG_FORMAT=json` writes one JSON object per line.
- [ ] The image is deployed by digest, and the previous digest is recorded for a rollback. Migrations are not reversed by
      deploying an older image; restore the backup if it cannot run with the new schema.
- [ ] After the deployment, `API_URL=https://... TOKEN=... make smoke` passes. It only reads.

**Key rotation.** The API verifies tokens with one public key. Replacing the pair ends every session at once, and clients have to
log in again. Do this immediately if the private key may have leaked.

### Railway

`railway.toml` builds the `Dockerfile` and moves traffic to a new version once `/ready` answers. Set the variables of the
checklist in the Railway service first: without storage and keys the new version refuses to start, and the old one keeps running.

CI deploys from `main` after all checks, if the repository secret `RAILWAY_TOKEN` exists. If Railway's own GitHub integration is
connected as well, enable its "Wait for CI" option, or it deploys commits before they are checked. Railway builds the image again
from the tested commit; it does not deploy the image CI tested.

Drain the old version before the migration runs. The migration adds `NOT NULL` columns (`norad_cat_id`, `tle_epoch`, `tle_source`,
`tle_fetched_at`). An old binary's inserts fail once those columns exist, including while it is still serving. `/ready` turning
green on the new version does not order that.

### Supabase

With `SUPABASE_URL` and `SUPABASE_ANON_KEY`, accounts come from Supabase Auth and data from its REST interface.

- The API cannot apply migrations this way. Apply `migrations/` yourself, for example with the Supabase CLI.
- An administrator sets a user's role in `app_metadata.role`. Values in `user_metadata`, which users can change, are ignored.
- Row-level security applies to the anon key, and the policies in `migrations/` let it read `satellites` and `tle_history` but not
  write. That read does not pass through the API, so it skips the API token check. Creating, changing and synchronising satellites
  need `SUPABASE_SERVICE_ROLE_KEY`, which bypasses those policies; the API checks roles itself.

## Upgrading to the hardened version

These changes need action when you upgrade from v0.11.0 or earlier:

1. **Mode.** Unset `ASTREA_ENV` now means production. Provide storage and signing keys, or the API does not start.
2. **Passwords.** The migration replaces a password that is not an argon2id hash with `!`. A backup taken after that migration does
   not contain the old secret. A backup, or a replica restored from one, taken before it still does; treat those passwords as
   exposed. Accounts left with `!` cannot log in, and there is no reset endpoint. Set `BOOTSTRAP_ADMIN_*` to regain an
   administrator; other users need a new password hash or a new account.
3. **Tokens.** Tokens without `iss`, `aud` and `nbf` are rejected. Users log in again.
4. **Machine clients.** Register every client with its own key in `M2M_CLIENTS_FILE`. Assertions signed with the API's key no longer
   work.
5. **Proxies.** `RATE_LIMIT_TRUST_FORWARDED_FOR` and `TRUST_FORWARDED_FOR` stop startup. Use `RATE_LIMIT_TRUSTED_PROXY_HOPS`.
6. **Database.** The migration identifies satellites by catalogue number. Rows it cannot attribute to an object move to
   `element_set_quarantine`. Back up first.
7. **Local volumes.** The compose files used to hard-code the database password `astreadbpass`. PostgreSQL applies a password only
   when it creates the volume, so an existing one still has the old password. Either delete the volume, with its data
   (`docker compose down -v`), or change the password to the one in `.env`:

   ```bash
   make keys
   docker compose up -d postgres
   docker compose exec postgres sh -c \
     'psql -U astrea -d astrea_sda -c "ALTER USER astrea PASSWORD '"'"'$POSTGRES_PASSWORD'"'"'"'
   ```

   For the other stacks add `-f docker-compose.dev.yml` or `-f docker-compose.dev-hot.yml` after `docker compose`.

## Local stacks

`make keys` creates `.keys/` and `.env`, and each command below runs it first. Compose refuses to start without the passwords in
`.env`.

| | `make dev-hot` | `make dev` | `make prod-run` |
| :--- | :--- | :--- | :--- |
| Compose file | `docker-compose.dev-hot.yml` | `docker-compose.dev.yml` | `docker-compose.yml` |
| API | On the host, `cargo watch` | Container, `cargo watch` (`Dockerfile.dev`) | Release image |
| Mode | development | development | production |
| Direct address | `http://localhost:8080` | `http://localhost:8880` | `http://localhost:8880` |
| PostgreSQL | `127.0.0.1:5432` | `127.0.0.1:5433` | Not published |
| Redis | `127.0.0.1:6379` | `127.0.0.1:6380` | Not published |

All three put Caddy in front, at `https://sda.localtest.me:8443` and `http://localhost:8888`
([caddy/README.md](caddy/README.md)). Containers publish their ports on `127.0.0.1` only. On Linux, `make dev-hot` makes the API
itself listen on every interface, because Caddy reaches it over the Docker bridge; use a firewall on untrusted networks.

In `docker-compose.yml` Caddy belongs to the profile `local`, which `make prod-run` enables.

```bash
make logs     # follow the logs of make prod-run
make stop     # stop all stacks, keep the data
make clean    # also delete target/

# Delete the data as well
docker compose --profile local down -v
docker compose -f docker-compose.dev.yml down -v
docker compose -f docker-compose.dev-hot.yml down -v
```

## Production versus development

| Feature | Production container (`Dockerfile`) | Development stack (`Dockerfile.dev`) | Local production stack (`make prod-run`) |
| :--- | :--- | :--- | :--- |
| Image contents | Rust binary `astrea-sda-api` | Rust toolchain and `cargo-watch` | Rust binary `astrea-sda-api` |
| Reverse proxy in the image | None | None | None |
| TLS / edge | Cloud load balancer or ingress | Standalone Caddy container | Standalone Caddy container (`--profile local`) |
| Build | Multi-stage release | Debug, with `cargo-watch` | Multi-stage release |
| Tests | `cargo test` during the image build | Run by the developer | Verified during the image build |
| User | Unprivileged uid 10001 | Developer user | Unprivileged uid 10001 |
| `.keys/` | Not in the image; mount secrets | Mounted from the host | Mounted from the host for the local run |
| Source | Not mounted | Host directory mounted | Not mounted |
| Base image | Alpine, pinned by digest | Rust toolchain image | Alpine, pinned by digest |
