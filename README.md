# Astrea Space Domain Awareness (SDA) API

An HTTP API in Rust (Axum) for satellite catalogue data and orbital computations: SGP4 propagation, ground-station
passes, look angles, Doppler shift, ground tracks, relative motion, conjunction screening and decay watch. Element
sets can be synchronised from CelesTrak.

[API reference](https://mgwedd.github.io/astrea-sda-api/) ·
[OpenAPI document](https://mgwedd.github.io/astrea-sda-api/openapi.json) ·
[Formulas and tolerances](ASTRODYNAMICS_FORMULAS.md) ·
[Deployment](docs/DEPLOYMENT.md) · [Containers](DOCKER.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

Results come from public two-line element sets and SGP4. They carry the errors of both and are not a substitute for
operational conjunction or re-entry warnings.

## Quick start

You need a Rust toolchain (CI and the Docker image use 1.98.1), Docker with Compose, `make`, `openssl`, Node.js with
npm, and `curl` and `jq` for the examples.

```bash
git clone https://github.com/mgwedd/astrea-sda-api.git
cd astrea-sda-api
make install-dev
```

`make install-dev` creates a signing key pair in `.keys/` and random passwords in `.env` (both ignored by git),
enables the git hooks, and installs `cargo-watch` and commitlint.

| Command | What runs | Address |
| :--- | :--- | :--- |
| `make ui` | API on the host, in-memory storage | `http://localhost:8080` |
| `make dev-hot` | API on the host, rebuilt on change; PostgreSQL, Redis and Caddy in Docker | `https://sda.localtest.me:8443`, `http://localhost:8080` |
| `make dev` | Everything in Docker, rebuilt on change | `https://sda.localtest.me:8443`, `http://localhost:8880` |
| `make prod-run` | The release image in production mode, with PostgreSQL, Redis and Caddy | `https://sda.localtest.me:8443`, `http://localhost:8880` |

`cargo run` on its own starts in production mode and stops with an error until storage and keys are configured; use
`ASTREA_ENV=development cargo run` for in-memory storage.

`*.localtest.me` resolves to `127.0.0.1` in public DNS, so `/etc/hosts` needs no entry. The HTTPS certificate comes from
Caddy's own local authority; [caddy/README.md](caddy/README.md) shows how to trust it. The examples below use plain HTTP
on the loopback interface instead.

### First requests

```bash
API=http://localhost:8080          # http://localhost:8880 for make dev and make prod-run
TOKEN=$(./scripts/make-jwt.sh -q)  # an admin token signed with .keys/, valid for one hour

# Five satellites from the catalogue
curl -s -H "Authorization: Bearer $TOKEN" "$API/v1/satellites?limit=5" | jq

# The satellite highest above San Francisco now
curl -s -H "Authorization: Bearer $TOKEN" \
  "$API/v1/satellites/overhead?lat=37.7749&lon=-122.4194&alt=150" | jq
```

The catalogue is filled by the background synchronisation, so it can take a moment after the first start and needs
access to celestrak.org.

To log in with an account instead, call `POST /v1/auth/login`:

| Setup | Accounts |
| :--- | :--- |
| `make ui` (in-memory storage) | `admin@astrea.local`, `editor@astrea.local`, `viewer@astrea.local`, all with the password `password123` |
| `make prod-run` | `BOOTSTRAP_ADMIN_EMAIL` and `BOOTSTRAP_ADMIN_PASSWORD` from `.env` |
| `make dev`, `make dev-hot` | None at first. `POST /v1/auth/signup` creates viewer accounts |

## Endpoints

Everything under `/v1` needs a bearer token, except login, signup and token exchange.

| Path | Purpose |
| :--- | :--- |
| `/v1/auth/login`, `/signup`, `/token`, `/me` | Accounts, machine clients, current identity |
| `/v1/satellites`, `/v1/satellites/{id}` | Catalogue: list, read, create, change, delete |
| `/v1/satellites/overhead` | Highest satellite above an observer |
| `/v1/satellites/{id}/passes`, `/next-visible` | Passes over a ground station |
| `/v1/satellites/{id}/state`, `/groundtrack` | State vectors and elements; ground track, also as GeoJSON or CZML |
| `/v1/satellites/{id}/doppler`, `/illumination` | Doppler shift; sunlight and visibility |
| `/v1/satellites/{id}/relative-motion` | Relative motion in the radial, in-track, cross-track frame |
| `/v1/satellites/{id}/maneuvers`, `/detect-anomalies` | Changes between element sets of different epochs |
| `/v1/satellites/{id}/decay-risk`, `/v1/satellites/decay-watch` | Perigee-based decay screening |
| `/v1/satellites/transforms/elements`, `/frames` | Element and reference-frame conversion |
| `/v1/conjunctions/search`, `/collision-probability` | Close approaches; two-dimensional collision probability |
| `/v1/transits/solar`, `/lunar` | Transits across the Sun and the Moon |
| `/v1/sensors/passes`, `/schedule` | Passes and schedules for several sensors |
| `/v1/scenes` | Several layers combined in one CZML document |
| `/v1/pipelines/sync` | Start a CelesTrak synchronisation (admin) |
| `/health`, `/ready` | Liveness; readiness (503 while storage is unreachable) |
| `/swagger-ui`, `/docs`, `/api-docs/openapi.json` | Interactive API, reference, OpenAPI document |
| `/viewer` | CesiumJS globe, see [docs/VIEWER.md](docs/VIEWER.md) |

`/docs` redirects to the self-hosted Swagger UI. The pages above work without internet access. The Docker image bundles Cesium for `/viewer`.

Observer altitude is in metres (`alt` on queries, `observerAltM` when a response echoes it). Satellite altitude stays in kilometres. Pass and next-visible responses include `bestVisibleTime` and do not include a visual magnitude. Conjunction search returns at most `limit` minima and sets `isTruncated` when more existed. A compute job that runs longer than 25 seconds is answered with 504.

More examples, with `ID` and `TARGET` set to satellite ids from the list:

```bash
# Passes over Austin in the next seven days, above 10 degrees
curl -s -H "Authorization: Bearer $TOKEN" \
  "$API/v1/satellites/$ID/passes?lat=30.2672&lon=-97.7431&threshold_deg=10&duration_days=7" | jq

# Motion of TARGET relative to ID over one hour
curl -s -H "Authorization: Bearer $TOKEN" \
  "$API/v1/satellites/$ID/relative-motion?target_id=$TARGET&duration_minutes=60&step_seconds=60" | jq

# Ground track as GeoJSON
curl -s -H "Authorization: Bearer $TOKEN" \
  "$API/v1/satellites/$ID/groundtrack?duration_minutes=90&step_seconds=30&format=geojson" | jq

# Collision probability for an encounter
curl -s -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"missDistanceKm": 0.05, "relativeVelocityKms": 14.2, "hardBodyRadiusM": 10, "sigma1M": 50, "sigma2M": 50}' \
  "$API/v1/conjunctions/collision-probability" | jq
```

## Authentication

Access tokens are RS256 JWTs. The API checks the signature and requires `sub`, `exp`, `nbf`, and `iss` and `aud` equal to
`astrea-sda-api`.

| Role | May |
| :--- | :--- |
| `viewer` | Read the catalogue and run computations |
| `editor` | Also create and change satellites |
| `admin` | Also delete satellites and start a synchronisation |

A request needs both the role and the matching scope in the token (`read:satellites`, `write:satellites`,
`admin:satellites`).

**Accounts.** Signup always creates a `viewer` and is off in production unless `AUTH_ALLOW_SIGNUP=true`. Passwords have
12 to 128 characters and are stored as argon2id hashes. With PostgreSQL, the account named by `BOOTSTRAP_ADMIN_EMAIL` is
created at startup.

**Machine clients** (RFC 7523) are listed in the JSON file `M2M_CLIENTS_FILE` names. Without it, `/v1/auth/token` rejects
every request.

```json
[
  {
    "clientId": "ground-station-7",
    "publicKeyPem": "-----BEGIN PUBLIC KEY-----\n...\n-----END PUBLIC KEY-----\n",
    "role": "viewer"
  }
]
```

The client signs an assertion with its own RSA key: `iss` and `sub` are its client id, `aud` is `astrea-sda-api`, `jti` is
new for every request, and `exp` is at most 300 seconds after `iat`. The same assertion is accepted once. It exchanges the assertion for an access token:

```bash
curl -s -X POST "$API/v1/auth/token" -H "Content-Type: application/json" -d '{
  "grantType": "client_credentials",
  "clientAssertionType": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
  "clientAssertion": "<signed assertion>"
}' | jq
```

**Certificate-bound tokens** (RFC 8705) need a proxy that terminates mutual TLS and reports the certificate thumbprint.
[caddy/README.md](caddy/README.md#client-certificates-rfc-8705) describes what that proxy must do. A registered client
gets bound tokens when its entry has a `certThumbprint`.

## Configuration

The API reads its environment only; it does not load `.env` (Docker Compose does). An empty value counts as unset. An
invalid value stops startup, except where the table says otherwise. Booleans accept `true`, `1`, `yes`, `on` and their
opposites.

### Mode and storage

| Variable | Default | Meaning |
| :--- | :--- | :--- |
| `ASTREA_ENV` | `production` | `production` or `development`. Production requires storage and signing keys. Development allows in-memory storage with built-in accounts, `.keys/` and temporary keys |
| `POSTGRES_URI` | | PostgreSQL connection string. The API applies its schema migrations at startup |
| `DATABASE_URL` | | Used when `POSTGRES_URI` is unset |
| `SUPABASE_URL`, `SUPABASE_ANON_KEY` | | Supabase instead of a direct connection; takes precedence over PostgreSQL. `https` is required in production. See [DOCKER.md](DOCKER.md#supabase) for its limits |
| `SUPABASE_SERVICE_ROLE_KEY` | | Key for catalogue data in Supabase. Without it the shipped policies allow reading only. Bypasses row-level security: keep it secret |
| `REDIS_URL` | | Shared cache and rate limits. Unset: both are kept per process |

### HTTP server

| Variable | Default | Meaning |
| :--- | :--- | :--- |
| `HOST` | `0.0.0.0` | IP address to listen on |
| `PORT` | `8080` | Port to listen on |
| `CORS_ALLOWED_ORIGINS` | | Origins of web pages that may call the API, comma-separated (`https://ops.example.com`); `*` allows any. Unset: same origin only |
| `REQUEST_TIMEOUT_SECS` | `60` | Longer requests are answered with 504 |
| `MAX_REQUEST_BODY_BYTES` | `1048576` | Largest request body |
| `SHUTDOWN_GRACE_SECS` | `25` | Time running requests get after SIGTERM |
| `VIEWER_ASSETS_DIR` | | Directory with the CesiumJS bundle. The Docker image sets it; without it `/viewer` reports that Cesium is missing |
| `RUST_LOG` | `astrea_sda_api=info,tower_http=info` | Log filter. Audit records (target `astrea::audit`) are written whatever the filter says. An invalid filter is replaced by the default |
| `LOG_FORMAT` | `text` | `text`, or `json` for one JSON object per line |

### Authentication

| Variable | Default | Meaning |
| :--- | :--- | :--- |
| `RSA_PRIVATE_KEY`, `RSA_PUBLIC_KEY` | | Signing key pair as PEM text, at least 2048 bits |
| `RSA_PRIVATE_KEY_FILE`, `RSA_PUBLIC_KEY_FILE` | | The same as file paths. Set either the text or the file of a key, not both |
| `LOCAL_DEV_RSA_PRIVATE_KEY_FILE`, `LOCAL_DEV_RSA_PUBLIC_KEY_FILE` | `.keys/rsa_private.pem`, `.keys/rsa_public.pem` | Development mode only: key files used when none of the above is set |
| `ACCESS_TOKEN_TTL_SECS` | `3600` | Lifetime of issued tokens, 60 to 86400 |
| `AUTH_ALLOW_SIGNUP` | `false`; `true` in development | Whether anyone may create a viewer account |
| `BOOTSTRAP_ADMIN_EMAIL`, `BOOTSTRAP_ADMIN_PASSWORD` | | Administrator for PostgreSQL. Set both or neither. Role and password are applied again at every start |
| `M2M_CLIENTS_FILE` | | JSON file with the machine clients |
| `MTLS_TRUSTED_CERT_HEADER` | `false` | Trust `X-Client-Cert-Fingerprint`. Enable it only behind a proxy that overwrites that header |

### Compute and rate limits

| Variable | Default | Meaning |
| :--- | :--- | :--- |
| `MAX_EXPRESS_CORES` | `3` | Threads for short computations |
| `MAX_HEAVY_CORES` | `1` | Threads for long computations |
| `COMPUTE_JOB_QUOTA_BY_ROLE` | `default=5,admin=50` | Computations one user may have running, by role. More are answered with 429 |
| `RATE_LIMIT_ALGORITHM` | `SLIDING_WINDOW` | `SLIDING_WINDOW` or `TOKEN_BUCKET` |
| `RATE_LIMIT_MAX` | `100` | Requests per window |
| `RATE_LIMIT_WINDOW_SECS` | `60` | Length of the window |
| `RATE_LIMIT_REFILL_RATE` | `RATE_LIMIT_MAX` / `RATE_LIMIT_WINDOW_SECS` | Tokens per second for `TOKEN_BUCKET` |
| `RATE_LIMIT_AUTH_MAX` | `10` | Requests per window to login, signup and token exchange |
| `RATE_LIMIT_AUTH_WINDOW_SECS` | `60` | Length of that window |
| `RATE_LIMIT_TRUSTED_PROXY_HOPS` | `0` | Proxies of yours in front of the API. `0` ignores `X-Forwarded-For`. The compose files and `make dev-hot` set `1`, because Caddy appends one address. A direct caller of the loopback API port can still set the header |
| `RATE_LIMIT_REDIS_TIMEOUT_MS` | `250` | Wait for Redis before falling back to limits per process |
| `RATE_LIMIT_PREFIX` | `rl:` | Prefix of the Redis keys |

### CelesTrak synchronisation

| Variable | Default | Meaning |
| :--- | :--- | :--- |
| `ENABLE_DISCOVERY_PIPELINE` | `true` | Synchronise in the background, at startup and every six hours |
| `DISCOVERY_SYNC_GROUPS` | `curated` | Comma-separated CelesTrak groups. `curated` is `stations,visual,last-30-days`. Unknown names stop startup |
| `PIPELINE_MAX_AGE_HOURS` | `6` | Skip a group synchronised more recently than this |
| `DISCOVERY_FEED_URL` | CelesTrak | Another HTTP(S) source, such as a mirror |
| `DISCOVERY_FEED_DIR` | | Read the element sets from this directory instead, for networks without internet access. Set at most one of the two |

## Development

`make` lists every target. The ones used most:

| Command | Purpose |
| :--- | :--- |
| `make fmt`, `make lint`, `make test` | Format; Clippy with warnings as errors; offline test suite |
| `make openapi` | Check that `api-docs/openapi.json` matches the code |
| `make openapi-update` | Rewrite `api-docs/openapi.json` from the code |
| `make deny` | Check dependencies for advisories, licences and sources |
| `make smoke` | Read-only check of a running API (`API_URL`, `TOKEN`) |
| `make qa`, `make qa-all` | End-to-end checks, see [docs/QA_TESTING_PLAN.md](docs/QA_TESTING_PLAN.md) |
| `make build` | Build the production image |
| `make stop` | Stop the containers of every stack |

[CONTRIBUTING.md](CONTRIBUTING.md) describes the pull-request process and [AGENTS.md](AGENTS.md) the rules for coding
agents.

## Client SDKs

[Fern](https://buildwithfern.com/) generates TypeScript, Python, Go, Java and Rust clients from the OpenAPI document. The
generators run in Docker:

```bash
make sdk           # all languages, into sdks/
make sdk-python    # one language: sdk-ts, sdk-python, sdk-go, sdk-java, sdk-rust
```

The generated code is not committed and has no tests in this repository.

The examples below show the shape of a machine-client call: exchange an RFC 7523 assertion at `POST /v1/auth/token`, then call the API. Method names follow the Fern client for that language. `make sdk` writes the clients into `sdks/`; they are not committed.

#### TypeScript / Node.js

```typescript
import { AstreaSdaApiClient } from "./sdks/typescript";

// 1. Fetch dynamic token via PK JWTCA
const { token } = await fetch("https://sda.localtest.me:8443/v1/auth/token", {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({
    grantType: "client_credentials",
    clientAssertionType: "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
    clientAssertion: process.env.ASTREA_CLIENT_ASSERTION // Signed RS256 assertion
  })
}).then(res => res.json());

// 2. Initialize SDK client & 3. First call
const client = new AstreaSdaApiClient({ environment: "https://sda.localtest.me:8443", token });
const satellites = await client.satellites.listSatellites({ limit: 5 });
```

#### Python

```python
import os, requests
from sdks.python import AstreaSdaApiClient

# 1. Fetch dynamic token via PK JWTCA
res = requests.post("https://sda.localtest.me:8443/v1/auth/token", json={
    "grantType": "client_credentials",
    "clientAssertionType": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
    "clientAssertion": os.environ["ASTREA_CLIENT_ASSERTION"]
}).json()

# 2. Initialize SDK client & 3. First call
client = AstreaSdaApiClient(base_url="https://sda.localtest.me:8443", token=res["token"])
satellites = client.satellites.list_satellites(limit=5)
```

#### Go

```go
package main

import (
    "bytes"
    "context"
    "encoding/json"
    "net/http"
    "os"
    "sdks/go/client"
)

func main() {
    // 1. Fetch dynamic token via PK JWTCA
    payload, _ := json.Marshal(map[string]string{
        "grantType":           "client_credentials",
        "clientAssertionType": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        "clientAssertion":     os.Getenv("ASTREA_CLIENT_ASSERTION"),
    })
    resp, _ := http.Post("https://sda.localtest.me:8443/v1/auth/token", "application/json", bytes.NewBuffer(payload))
    var auth struct{ Token string `json:"token"` }
    json.NewDecoder(resp.Body).Decode(&auth)

    // 2. Initialize SDK client & 3. First call
    sdk := client.NewClient(client.WithBaseURL("https://sda.localtest.me:8443"), client.WithToken(auth.Token))
    limit := 5
    satellites, _ := sdk.Satellites.ListSatellites(context.Background(), &client.ListSatellitesRequest{Limit: &limit})
}
```

#### Java

```java
import com.astrea.sda.AstreaSdaApiClient;
import java.net.URI;
import java.net.http.*;
import com.fasterxml.jackson.databind.ObjectMapper;

public class Main {
    public static void main(String[] args) throws Exception {
        // 1. Fetch dynamic token via PK JWTCA
        String body = """
            {"grantType":"client_credentials","clientAssertionType":"urn:ietf:params:oauth:client-assertion-type:jwt-bearer","clientAssertion":"%s"}
            """.formatted(System.getenv("ASTREA_CLIENT_ASSERTION"));

        HttpClient http = HttpClient.newHttpClient();
        HttpRequest req = HttpRequest.newBuilder().uri(URI.create("https://sda.localtest.me:8443/v1/auth/token"))
            .header("Content-Type", "application/json").POST(HttpRequest.BodyPublishers.ofString(body)).build();
        String token = new ObjectMapper().readTree(http.send(req, HttpResponse.BodyHandlers.ofString()).body()).get("token").asText();

        // 2. Initialize SDK client & 3. First call
        AstreaSdaApiClient client = AstreaSdaApiClient.builder().url("https://sda.localtest.me:8443").token(token).build();
        var satellites = client.satellites().listSatellites();
    }
}
```

#### Rust

```rust
use astrea_sda_api_sdk::AstreaSdaApiClient;
use serde_json::Value;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Fetch dynamic token via PK JWTCA
    let auth: Value = reqwest::Client::new()
        .post("https://sda.localtest.me:8443/v1/auth/token")
        .json(&serde_json::json!({
            "grantType": "client_credentials",
            "clientAssertionType": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
            "clientAssertion": std::env::var("ASTREA_CLIENT_ASSERTION")?
        }))
        .send().await?.json().await?;

    // 2. Initialize SDK client & 3. First call
    let client = AstreaSdaApiClient::builder()
        .base_url("https://sda.localtest.me:8443")
        .bearer_token(auth["token"].as_str().ok_or("missing token")?)
        .build()?;
    let satellites = client.satellites().list_satellites().limit(5).send().await?;
    Ok(())
}
```

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) is the pull-request process. Also see [DOCKER.md](DOCKER.md), [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md), [AGENTS.md](AGENTS.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) and [SECURITY.md](SECURITY.md).

## License

Dual-licensed under [Apache License 2.0](LICENSE-APACHE) ([http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0)) or [MIT](LICENSE-MIT) ([http://opensource.org/licenses/MIT](http://opensource.org/licenses/MIT)), at your option.
