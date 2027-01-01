# Helm chart: astrea-sda-api

The one definition of the service on Kubernetes. The Terraform roots, k3s/RKE2 and local clusters all
install it; they differ only in values. `values.yaml` documents every setting.

| File | Use |
| --- | --- |
| `values.yaml` | Production defaults: 2 replicas, external PostgreSQL and Redis |
| `values-ha.yaml` | Overlay: autoscaling from 3 replicas, spread over nodes |
| `values-airgap.yaml` | Overlay: one site, bundled PostgreSQL and Redis, catalogue from files |
| `values-dev.yaml` | Overlay: local cluster, development mode, in-memory data |

## Install

```sh
kubectl create namespace astrea
kubectl label namespace astrea pod-security.kubernetes.io/enforce=restricted

umask 077; dir=$(mktemp -d)
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out "$dir/rsa-private.pem"
openssl pkey -in "$dir/rsa-private.pem" -pubout -out "$dir/rsa-public.pem"
printf '%s' 'postgres://USER:PASSWORD@db.example.internal:5432/astrea_sda?sslmode=verify-full' > "$dir/database-url"
printf '%s' 'rediss://:PASSWORD@redis.example.internal:6379/0' > "$dir/redis-url"
printf '%s' 'admin@example.com' > "$dir/bootstrap-admin-email"
openssl rand -hex 24 | tr -d '\n' > "$dir/bootstrap-admin-password"
kubectl -n astrea create secret generic astrea-sda-api --from-file="$dir"
# Store the directory's content in your vault, then delete it.

helm upgrade --install astrea deploy/helm/astrea-sda-api -n astrea \
  --set image.registry=registry.example.internal --set image.digest=sha256:... \
  -f my-values.yaml
helm -n astrea test astrea
```

`my-values.yaml` must at least say how traffic arrives: `ingress` (or `httpRoute`) and
`networkPolicy.ingressFrom`. Leave `config.RATE_LIMIT_TRUSTED_PROXY_HOPS` at `0` until you
have counted the proxies that append to `X-Forwarded-For` (see below).

## Secret keys

| Key | Needed when |
| --- | --- |
| `rsa-private.pem`, `rsa-public.pem` | always (production) |
| `database-url` | `postgres.mode=external` |
| `redis-url` | `redis.mode=external` |
| `postgres-password`, `redis-password` | the matching `bundled` mode; letters, digits and `-_.~` only |
| `bootstrap-admin-email`, `bootstrap-admin-password` | first start; remove afterwards, because they reset that account on every start |
| `supabase-anon-key` | `postgres.mode=none` in production, as `secretEnv.SUPABASE_ANON_KEY`. Also set `config.SUPABASE_URL` |
| `supabase-service-role-key` | The same installs, as `secretEnv.SUPABASE_SERVICE_ROLE_KEY`, when the catalogue must be written. It bypasses row-level security |

## Client addresses

`RATE_LIMIT_TRUSTED_PROXY_HOPS` is how many proxies append to `X-Forwarded-For`. `0` (the default)
ignores that header and `X-Real-IP`, so every client shares the pod's peer address. Any other
count takes the client that many entries from the right. Entries further left are whatever the
caller sent and are never read. `RATE_LIMIT_TRUST_FORWARDED_FOR` and `TRUST_FORWARDED_FOR` stop
startup. `LOG_FORMAT` is `text` or `json`.

Set the hop count to the number of proxies that append, including one that replaces the header
with a single client address. The Compose Caddyfile does that, so its stack sets `1`. AWS, Google
Cloud, Azure and Traefik append; count each of them. A count that is too high lets a caller choose
the rate-limit key. Audit events include the client address used for the limit.

`externalTrafficPolicy: Local` makes the proxy see the client as its TCP peer. The API pod still
sees the proxy, unless the header rule above is met. Audit events do not include the client address.

## Behaviour to know

- **Migrations** run when a pod starts. Take a database backup before an upgrade; `helm rollback`
  does not undo a schema change.
- **Changing the Secret** does not restart pods. Set `secrets.revision` to a new value.
- **Redis** is retried in the background. While it is down, cache and rate limits stay in the process. Assertions use Postgres when that is the account store.
- **Bundled PostgreSQL** reads its password only when the volume is first created. To rotate it, run
  `ALTER ROLE astrea PASSWORD '...'` in the pod, then update the Secret and restart.
- **Bundled stores** use plain TCP inside the cluster, limited by NetworkPolicy. Where encryption in
  transit is mandatory, use external stores with TLS or a CNI that encrypts pod traffic.
- **NetworkPolicy** needs a CNI that enforces it. k3s and RKE2 do; kind's default CNI does since v0.24.
- The service has no metrics endpoint, so there is no `ServiceMonitor`.
