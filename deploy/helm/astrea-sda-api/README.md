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
`networkPolicy.ingressFrom`. Leave `config.RATE_LIMIT_TRUST_FORWARDED_FOR` false unless the
proxy replaces `X-Forwarded-For` (see below).

## Secret keys

| Key | Needed when |
| --- | --- |
| `rsa-private.pem`, `rsa-public.pem` | always (production) |
| `database-url` | `postgres.mode=external` |
| `redis-url` | `redis.mode=external` |
| `postgres-password`, `redis-password` | the matching `bundled` mode; letters, digits and `-_.~` only |
| `bootstrap-admin-email`, `bootstrap-admin-password` | first start; remove afterwards, because they reset that account on every start |
| `supabase-anon-key` | `postgres.mode=none` in production, as `secretEnv.SUPABASE_ANON_KEY`. Also set `config.SUPABASE_URL`. The service does not read `SUPABASE_SERVICE_ROLE_KEY` |

## Client addresses

`RATE_LIMIT_TRUST_FORWARDED_FOR` is a boolean. Unset or `false` (the default) ignores
`X-Forwarded-For` and `X-Real-IP`, so every client shares the pod's peer address. `true` uses
the first address in `X-Forwarded-For`. The service does not count proxy hops, and it does not
read `RATE_LIMIT_TRUSTED_PROXY_HOPS` or `LOG_FORMAT`.

Set `true` only when the proxy deletes any client-supplied `X-Forwarded-For` and writes the real
client address. The Compose Caddyfile does that. AWS, Google Cloud, Azure and Traefik append, so
`true` lets a caller choose its rate-limit key. Leave it `false` there.

`externalTrafficPolicy: Local` makes the proxy see the client as its TCP peer. The API pod still
sees the proxy, unless the header rule above is met. Audit events do not include the client address.

## Behaviour to know

- **Migrations** run when a pod starts. Take a database backup before an upgrade; `helm rollback`
  does not undo a schema change.
- **Changing the Secret** does not restart pods. Set `secrets.revision` to a new value.
- **Redis** is contacted once at startup. If it was down then, restart the pods when it is back.
- **Bundled PostgreSQL** reads its password only when the volume is first created. To rotate it, run
  `ALTER ROLE astrea PASSWORD '...'` in the pod, then update the Secret and restart.
- **Bundled stores** use plain TCP inside the cluster, limited by NetworkPolicy. Where encryption in
  transit is mandatory, use external stores with TLS or a CNI that encrypts pod traffic.
- **NetworkPolicy** needs a CNI that enforces it. k3s and RKE2 do; kind's default CNI does since v0.24.
- The service has no metrics endpoint, so there is no `ServiceMonitor`.
