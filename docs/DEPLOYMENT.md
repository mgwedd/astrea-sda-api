# Deployment

## Choose a target

| Target | Files | Command |
| --- | --- | --- |
| AWS, GovCloud | [terraform/envs/aws](../deploy/terraform/README.md) | `terraform apply` |
| Google Cloud, Assured Workloads | [terraform/envs/gcp](../deploy/terraform/README.md) | `terraform apply` |
| Azure, Azure Government | [terraform/envs/azure](../deploy/terraform/README.md) | `terraform apply` |
| A Kubernetes cluster you have | [helm](../deploy/helm/astrea-sda-api/README.md), or `terraform/envs/existing-cluster` | `helm upgrade --install` |
| Your own Linux machines, with or without internet | [k3s](../deploy/k3s/README.md): RKE2 or k3s | `install-node.sh`, `install-app.sh` |
| One macOS, Windows or Linux machine | [compose](../deploy/compose/README.md) | `docker compose up -d --build --wait` |
| Linux without containers | [systemd](../deploy/systemd/README.md) | `systemctl enable --now` |
| Local Kubernetes, for trying the chart | [below](#local-kubernetes) | `helm upgrade --install` |

For government or defence use, read [COMPLIANCE.md](COMPLIANCE.md) first.

**Status:** all of this has been checked statically (schemas, linters, `terraform validate`). None of it has been applied to a
cloud account, cluster or host yet. Rehearse in a test environment.

## Prerequisites

| Target | Tools | You provide |
| --- | --- | --- |
| Clouds | Terraform 1.12+, Docker, the cloud's CLI (Azure: also `kubelogin`) | Account with admin rights, DNS name, certificate |
| Existing cluster | Helm 3 or 4, `kubectl`, Kubernetes 1.30+ | PostgreSQL 16, Redis, image registry, ingress controller or gateway |
| RKE2, k3s | Docker 28+ on a connected machine | Linux hosts with systemd, DNS name, certificate |
| Compose | Docker Desktop, or Docker Engine with Compose | 2 cores and 4 GB free |
| systemd | systemd 250+ | PostgreSQL 16, TLS proxy |

## What the service checks at startup

In production mode it refuses to start:

- without PostgreSQL or Supabase, or when the database cannot be reached;
- without a matching pair of RSA signing keys of at least 2048 bits;
- with an invalid value in a security setting, or both `DISCOVERY_FEED_URL` and `DISCOVERY_FEED_DIR`.

It cannot detect the following. **Check them yourself:**

- [ ] `ASTREA_ENV` is not `development`. That mode has demo accounts with known passwords.
- [ ] Only the proxy or load balancer can reach port 8080, and it accepts TLS 1.2 or later only.
- [ ] `RATE_LIMIT_TRUSTED_PROXY_HOPS` equals the number of proxies that append to `X-Forwarded-For` ([client addresses](../deploy/helm/astrea-sda-api/README.md#client-addresses)). `0` ignores the header. `RATE_LIMIT_TRUST_FORWARDED_FOR` stops startup.
- [ ] `MTLS_TRUSTED_CERT_HEADER` is `false`, unless the proxy verifies client certificates and overwrites the headers.
- [ ] The database connection uses `sslmode=verify-full` when it leaves the host or cluster.
- [ ] The first administrator's entries were removed after the first start.
- [ ] Logs are shipped to a store you retain. Audit events have the target `astrea::audit`.
- [ ] The proxy blocks `/docs` and `/swagger-ui` where a public API document is not acceptable. Both are served by the process; `/docs` redirects to Swagger UI.
- [ ] The image is pinned by digest and was scanned.
- [ ] Backups run, and you have restored one.

## Secrets

Every install needs an RSA key pair, a database password and a first administrator. All replicas use the same key pair.
Terraform, `install-app.sh` and the Compose setup scripts generate them. For your own cluster and systemd, the READMEs have
the commands. Keep a copy in your vault: nothing can recover a lost signing key or password.

- **New signing key:** ends every session at once. There is no overlap period.
- **New database password:** change it in PostgreSQL and in the secret together, then restart.

### Accounts

The API has no endpoint for managing accounts. For now:

- **Another administrator, or a lost password:** set the two `BOOTSTRAP_ADMIN_*` values to that address and a new password, restart,
  and remove them again.
- **Other users:** with `AUTH_ALLOW_SIGNUP=true` anyone who can reach the service may create a `viewer`. Change a role or remove an
  account in PostgreSQL:

```sql
UPDATE users SET role = 'editor' WHERE email = 'user@example.com';
DELETE FROM users WHERE email = 'user@example.com';
```

Tokens already issued keep their role until they expire (`ACCESS_TOKEN_TTL_SECS`).

## Upgrade and roll back

Migrations run when the new version starts, and an older version does not undo them.

1. Back up the database. Record the current image digest.
2. Read the changelog. From v0.11.0 or earlier, follow [DOCKER.md](../DOCKER.md) first.
3. Deploy the new image: `image_digest` (Terraform), `image.digest` (Helm), a new bundle (k3s, RKE2), `ASTREA_IMAGE` (Compose) or
   the binary (systemd).
4. Check `/ready`, sign in, and query a satellite. With Helm: `helm -n astrea test astrea`.

To roll back, deploy the previous image. If it fails on the new schema, restore the backup as well.

## Back up and restore PostgreSQL

Redis holds only cached data and counters. The database and the secrets are all you need to back up.

**Managed databases** back up daily with point-in-time recovery (`db_backup_retention_days`: 30 days by default, 35 on Azure). Restoring creates a new
instance: point `database-url` at it, then bring the Terraform state in line.

**Bundled PostgreSQL:** schedule this yourself, and copy the result to another machine, encrypted.

```sh
# Kubernetes
kubectl -n astrea exec astrea-astrea-sda-api-postgres-0 -- sh -c \
  'PGPASSWORD="$POSTGRES_PASSWORD" pg_dump -h 127.0.0.1 -U astrea -Fc astrea_sda' > astrea.dump

# Compose, in deploy/compose. In Windows PowerShell wrap it as: cmd /c "docker compose ... > astrea.dump"
docker compose exec -T postgres pg_dump -U astrea -Fc astrea_sda > astrea.dump
```

Restoring replaces the database. Stop the API first:

```sh
# Kubernetes
kubectl -n astrea scale deployment -l 'app.kubernetes.io/component in (api,pipeline)' --replicas=0
kubectl -n astrea exec -i astrea-astrea-sda-api-postgres-0 -- sh -ec '
  export PGPASSWORD="$POSTGRES_PASSWORD" PGHOST=127.0.0.1 PGUSER=astrea
  dropdb --force --maintenance-db=postgres astrea_sda
  createdb --maintenance-db=postgres astrea_sda
  pg_restore --exit-on-error -d astrea_sda' < astrea.dump
kubectl -n astrea scale deployment -l 'app.kubernetes.io/component in (api,pipeline)' --replicas=1
# then repeat your helm upgrade (or install-app.sh) to get the configured replica count back

# Compose
docker compose stop api
docker compose exec -T postgres sh -ec '
  export PGUSER=astrea
  dropdb --force --maintenance-db=postgres astrea_sda
  createdb --maintenance-db=postgres astrea_sda
  pg_restore --exit-on-error -d astrea_sda' < astrea.dump
docker compose up -d --wait
```

## Air-gapped sites

The service needs no internet access at run time. Two features change without it:

- **Catalogue:** copy CelesTrak files into the feed directory, one per group: `stations`, `visual` and `last-30-days` by default, with the
  extension `.json`, `.tle` or `.txt`. They are read at startup and every six hours. Element sets age: replace the files as often as
  your accuracy needs require.
- **`/docs`:** redirects to `/swagger-ui`, which the service serves itself. No script is loaded from a CDN.

[deploy/k3s](../deploy/k3s/README.md) has the full procedure, from the bundle on a connected machine to checksums on the target. For
Compose, move the images with `docker save` and `docker load`. For your own registry, set `image.registry`, and the same under
`postgres.bundled` and `redis.bundled` if you use those.

A hardened base image from an accredited registry is your option: change the `FROM` lines of the `Dockerfile` and keep uid 10001,
`/app/astrea-sda-api` and port 8080. Compose also needs `sh` and `wget` in the image.

## Sizing

No load tests back these numbers. They are starting points; measure with your own queries.

| | Replicas | CPU, memory per replica | PostgreSQL |
| --- | --- | --- | --- |
| Trial, one team | 1 | 2-3 cores, 1 GB | Bundled, 1 core, 1 GB |
| Production | 2-3 | 5 cores, 1 GB | 2 cores, 8 GB, with a standby |
| Heavy conjunction or pass searches | 3 or more | `MAX_HEAVY_CORES` 2-4, CPU to match | As above |

Give each replica `MAX_EXPRESS_CORES` + `MAX_HEAVY_CORES` + 1 cores. With more than one replica, use Redis and run the catalogue sync
once (`discovery.mode: dedicated`).

## Monitoring

Use `/health` for liveness and `/ready` for traffic. Never restart on `/ready`: a database outage would restart every replica. The service has
no metrics endpoint, so alert on readiness, restarts, the load balancer's 5xx rate and `astrea::audit` failures in the logs.

## Local Kubernetes

One pod in development mode: demo accounts, data in memory. From the repository root:

```sh
docker build -t astrea-sda-api:0.1.0 .
kind create cluster --name astrea                             # Docker Desktop: skip both kind commands
kind load docker-image astrea-sda-api:0.1.0 --name astrea
helm upgrade --install astrea deploy/helm/astrea-sda-api -n astrea --create-namespace \
  -f deploy/helm/astrea-sda-api/values-dev.yaml --wait
kubectl -n astrea port-forward svc/astrea-astrea-sda-api 8080:80
```

Then open `http://localhost:8080/health`. Docker Desktop's `kubeadm` cluster uses local images directly; its `kind` cluster may need a registry.
`kind delete cluster --name astrea` removes everything.
