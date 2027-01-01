# QA plan

Four layers check the API. The first three run in CI on every pull request; the smoke test also runs there, against the built image.

| Layer | Command | What it covers |
| :--- | :--- | :--- |
| Tests | `make fmt`, `make lint`, `make test` | Units, handlers, physics against independent references, OpenAPI document |
| End to end | `make qa`, `make qa-all` | A real process: startup rules, accounts, tokens, roles, catalogue, computations |
| Dependencies | `make deny` | Advisories, licences, sources |
| Smoke test | `make smoke` | A running deployment, without changing its data |

## Tests

`make test` runs offline and needs no services. Physics tests compare with independent references (Vallado, Skyfield or closed-form
geometry), never with the formula under test. [ASTRODYNAMICS_FORMULAS.md](../ASTRODYNAMICS_FORMULAS.md) has the tolerances. `make openapi`
runs only the check that `api-docs/openapi.json` matches the code.

## End to end

`scripts/run_e2e_qa.py` builds the API, starts it on ports 8081 to 8083 with a clean environment, and calls it over HTTP. It needs Python
with the `cryptography` package.

```bash
make qa        # in-memory storage, no Docker needed

make keys
docker compose -f docker-compose.dev-hot.yml up -d --wait postgres redis
make qa-all    # the same, and again with PostgreSQL and Redis

python3 scripts/run_e2e_qa.py --profile all --network   # also synchronises one group from CelesTrak
```

With PostgreSQL it leaves its test accounts in the development database. It deletes the satellite it creates.

| Area | Checked |
| :--- | :--- |
| Startup | Refuses to start in production without storage, when `ASTREA_ENV` is unset without storage, and with invalid settings |
| Rate limit | 429 with `Retry-After` above the limit |
| Accounts | Signup always gives `viewer`; short passwords and duplicates are refused; a wrong password gets 401 |
| Tokens | Wrong or missing `iss` or `aud`, an expired token, another signing key or `alg: none` gets 401 |
| Machine clients | Only registered clients, with their own key, a new `jti` and a short lifetime |
| Certificate binding | A bound token works only with its certificate, and never when the header is not trusted |
| Roles | Viewer reads, editor creates and changes, admin deletes and synchronises; 403 otherwise |
| Catalogue | Create, read, list, change, delete; wrong TLE checksum refused; a deleted satellite gives 404 |
| Computations | The main read endpoints answer 200 with the expected field; invalid latitude gives 400 |

It checks that computations answer in the right shape. Whether the numbers are right is the job of the physics tests.

## Smoke test

```bash
make smoke                                           # http://localhost:8080
API_URL=http://localhost:8880 make smoke             # make dev, make prod-run
API_URL=https://sda.example.com TOKEN="$TOKEN" make smoke
```

For a local address the script signs its own viewer token with `.keys/`. Any other address needs a `TOKEN`. For the local HTTPS gateway set
`CURL_CA_BUNDLE` as described in [caddy/README.md](../caddy/README.md).

## By hand

No script covers these. Check them before a release that touches the area.

- **Viewer.** Open `/viewer`, sign in, load a ground track, scrub the timeline, and reload: the sign-in must be gone.
- **Documentation pages.** `/swagger-ui` and `/docs` load, and "Authorize" in Swagger UI accepts a token.
- **Loss of a dependency.** With `make prod-run`, stop PostgreSQL: `/ready` answers 503 and `/health` still 200. Start it again: `/ready`
  recovers without a restart. Stop Redis: requests are still answered.
- **Shutdown.** Send SIGTERM during a long request: the request completes and the process exits.
- **Upgrade.** Start the new version on a copy of the production database and look at `element_set_quarantine`.
- **Restore.** Restore the latest backup into an empty database and run the smoke test against it.

## Release

A release needs all CI jobs green and no open defect of the first two levels.

| Severity | Meaning |
| :--- | :--- |
| Critical | Authentication or authorization bypass, data loss, wrong physics presented as valid |
| High | An endpoint or startup path does not work, with no workaround |
| Medium | Wrong behaviour with a workaround |
| Low | Wording, layout, diagnostics |
