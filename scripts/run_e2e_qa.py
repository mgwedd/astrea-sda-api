#!/usr/bin/env python3
"""End-to-end checks against a real astrea-sda-api process (docs/QA_TESTING_PLAN.md).

Profiles:
  memory       in-memory storage, no Redis; client-certificate header trusted
  distributed  PostgreSQL and Redis from docker-compose.dev-hot.yml; header not trusted

Needs cargo, openssl and the Python package `cryptography`. The server gets a clean environment, so
nothing exported in your shell (a production database URL, for instance) reaches it.
"""

import argparse
import base64
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from contextlib import contextmanager
from pathlib import Path

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding, rsa

ROOT = Path(__file__).resolve().parent.parent
BINARY = ROOT / "target" / "debug" / "astrea-sda-api"
PRIVATE_KEY = ROOT / ".keys" / "rsa_private.pem"
PUBLIC_KEY = ROOT / ".keys" / "rsa_public.pem"

ISSUER = AUDIENCE = "astrea-sda-api"
ASSERTION_TYPE = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
CERT_HEADER = "X-Client-Cert-Fingerprint"
EPOCH = "2021-08-27T16:00:00Z"
SITE = "lat=13.923&lon=177.315"

passed = 0
failures = []


def check(ok, name, detail=""):
    global passed
    if ok:
        passed += 1
        print(f"  PASS  {name}")
    else:
        failures.append(name)
        print(f"  FAIL  {name}: {str(detail)[:400]}")
    return bool(ok)


# --- tokens -------------------------------------------------------------------


def b64url(data):
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


def sign(key, claims):
    header = b64url(b'{"alg":"RS256","typ":"JWT"}')
    signed = f"{header}.{b64url(json.dumps(claims).encode())}"
    signature = key.sign(signed.encode(), padding.PKCS1v15(), hashes.SHA256())
    return f"{signed}.{b64url(signature)}"


def access_claims(**overrides):
    """Claims of a valid viewer token; an override of None removes the claim."""
    now = int(time.time())
    claims = {
        "iss": ISSUER, "aud": AUDIENCE, "sub": "qa", "role": "viewer",
        "scope": "read:satellites", "iat": now, "nbf": now, "exp": now + 300,
    }
    claims.update(overrides)
    return {k: v for k, v in claims.items() if v is not None}


def assertion(key, client_id, **overrides):
    now = int(time.time())
    claims = {
        "iss": client_id, "sub": client_id, "aud": AUDIENCE,
        "jti": str(uuid.uuid4()), "iat": now, "exp": now + 120,
    }
    claims.update(overrides)
    return sign(key, claims)


def local_token(role):
    result = subprocess.run(
        [ROOT / "scripts" / "make-jwt.sh", "-q", f"qa-{role}", role],
        capture_output=True, text=True, check=True,
    )
    return result.stdout.strip()


# --- test data ----------------------------------------------------------------


def checksum(line):
    return sum(int(c) if c.isdigit() else c == "-" for c in line) % 10


def element_set():
    """A valid element set under a random catalogue number, so runs do not collide."""
    norad = 90000 + uuid.uuid4().int % 10000
    one = f"1 {norad:05d}U 63047A   21239.66170074  .00000250  00000-0  20987-4 0  999"
    two = f"2 {norad:05d}  30.3579   8.5616 0584817  14.9507 346.7615 14.0286813289839"
    return f"{one}{checksum(one)}", f"{two}{checksum(two)}"


# --- HTTP and server ----------------------------------------------------------


class Api:
    def __init__(self, base):
        self.base = base

    def __call__(self, method, path, token=None, body=None, headers=None):
        """Returns (status, lower-case headers, parsed JSON or text); status 0 = no answer."""
        headers = dict(headers or {})
        data = None
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(self.base + path, data, headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=90) as response:
                return self._read(response, response.status)
        except urllib.error.HTTPError as error:
            return self._read(error, error.code)
        except OSError as error:
            return 0, {}, str(error)

    @staticmethod
    def _read(response, status):
        text = response.read().decode("utf-8", "replace")
        headers = {k.lower(): v for k, v in response.headers.items()}
        try:
            return status, headers, json.loads(text)
        except ValueError:
            return status, headers, text


def base_env(port, **extra):
    env = {k: os.environ[k] for k in ("PATH", "HOME", "TMPDIR") if k in os.environ}
    env.update(
        ASTREA_ENV="development",
        HOST="127.0.0.1",
        PORT=str(port),
        RSA_PRIVATE_KEY_FILE=str(PRIVATE_KEY),
        RSA_PUBLIC_KEY_FILE=str(PUBLIC_KEY),
        ENABLE_DISCOVERY_PIPELINE="false",
        # The suite sends more than the default limits allow; limits have their own check.
        RATE_LIMIT_MAX="10000",
        RATE_LIMIT_AUTH_MAX="10000",
    )
    env.update(extra)
    return env


@contextmanager
def server(env):
    with tempfile.TemporaryFile("w+") as log:
        process = subprocess.Popen([BINARY], env=env, cwd=ROOT, stdout=log, stderr=log)
        api = Api(f"http://127.0.0.1:{env['PORT']}")
        try:
            for _ in range(60):
                if process.poll() is not None or api("GET", "/ready")[0] == 200:
                    break
                time.sleep(0.5)
            if process.poll() is not None or api("GET", "/ready")[0] != 200:
                log.seek(0)
                raise RuntimeError(f"server did not become ready:\n{log.read()[-4000:]}")
            yield api
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


# --- checks -------------------------------------------------------------------


def check_startup_refusals():
    print("\nStartup refusals")
    cases = {
        "production without storage": {"ASTREA_ENV": "production"},
        "ASTREA_ENV unset means production": {"ASTREA_ENV": ""},
        "invalid setting": {"REQUEST_TIMEOUT_SECS": "soon"},
    }
    for name, extra in cases.items():
        try:
            result = subprocess.run(
                [BINARY], env=base_env(8083, **extra), cwd=ROOT,
                capture_output=True, text=True, timeout=20,
            )
            check(result.returncode != 0, f"refuses to start: {name}", "exit status 0")
        except subprocess.TimeoutExpired:
            check(False, f"refuses to start: {name}", "it kept running")


def check_rate_limit():
    print("\nRate limit")
    with server(base_env(8083, RATE_LIMIT_MAX="5")) as api:
        token = local_token("viewer")
        answers = [api("GET", "/v1/satellites?limit=1", token) for _ in range(12)]
        limited = [headers for status, headers, _ in answers if status == 429]
        check(answers[0][0] == 200, "first request is served", answers[0])
        check(limited, "requests over the limit get 429", [a[0] for a in answers])
        check(limited and "retry-after" in limited[0], "429 carries Retry-After", limited[:1])


def check_public(api):
    print("\nPublic endpoints")
    for path in ("/health", "/ready", "/swagger-ui/", "/docs", "/viewer"):
        status, _, body = api("GET", path)
        check(status == 200, f"GET {path}", (status, body))
    status, _, spec = api("GET", "/api-docs/openapi.json")
    check(status == 200 and "paths" in spec, "GET /api-docs/openapi.json", status)


def check_accounts(api):
    print("\nAccounts")
    email, password = f"qa-{uuid.uuid4().hex}@example.com", "correct horse battery staple"
    account = {"email": email, "password": password}

    status, _, body = api("POST", "/v1/auth/signup", body={**account, "password": "short"})
    check(status == 400, "signup with a short password is refused", (status, body))
    status, _, body = api("POST", "/v1/auth/signup", body=account)
    if check(status == 200, "signup", (status, body)):
        check(body["claims"]["role"] == "viewer", "signup gives the viewer role", body["claims"])

    escalation = {"email": f"qa-{uuid.uuid4().hex}@example.com", "password": password, "role": "admin"}
    status, _, body = api("POST", "/v1/auth/signup", body=escalation)
    role = body["claims"]["role"] if status == 200 else None
    check(role == "viewer" or status in (400, 422), "signup cannot choose a role", (status, role))

    status, _, _ = api("POST", "/v1/auth/signup", body=account)
    check(status == 400, "duplicate signup is refused", status)
    status, _, _ = api("POST", "/v1/auth/login", body={**account, "password": "not the password"})
    check(status == 401, "login with a wrong password gets 401", status)

    status, _, body = api("POST", "/v1/auth/login", body=account)
    if check(status == 200, "login", (status, body)):
        status, _, me = api("GET", "/v1/auth/me", body["token"])
        check(status == 200 and me["role"] == "viewer", "GET /v1/auth/me", (status, me))


def check_tokens(api):
    print("\nAccess tokens")
    key = serialization.load_pem_private_key(PRIVATE_KEY.read_bytes(), None)
    other = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    past = int(time.time()) - 3600
    no_algorithm = b64url(b'{"alg":"none"}')

    status, _, body = api("GET", "/v1/auth/me", sign(key, access_claims()))
    check(status == 200, "a valid token is accepted", (status, body))
    bad = {
        "no token": None,
        "another signing key": sign(other, access_claims()),
        "no iss": sign(key, access_claims(iss=None)),
        "wrong iss": sign(key, access_claims(iss="someone-else")),
        "no aud": sign(key, access_claims(aud=None)),
        "wrong aud": sign(key, access_claims(aud="another-api")),
        "expired": sign(key, access_claims(iat=past, nbf=past, exp=past + 60)),
        "alg none": f"{no_algorithm}.{b64url(json.dumps(access_claims()).encode())}.",
    }
    for name, token in bad.items():
        status, _, _ = api("GET", "/v1/auth/me", token)
        check(status == 401, f"401 for: {name}", status)


def exchange(api, signed, **extra):
    body = {
        "grantType": "client_credentials",
        "clientAssertionType": ASSERTION_TYPE,
        "clientAssertion": signed,
    }
    return api("POST", "/v1/auth/token", body=body, **extra)


def check_machine_clients(api, key):
    print("\nMachine clients (RFC 7523)")
    signed = assertion(key, "qa-client")
    status, _, body = exchange(api, signed)
    if check(status == 200, "a registered client gets a token", (status, body)):
        check(body["claims"]["role"] == "editor", "with its registered role", body["claims"])
        check(api("GET", "/v1/auth/me", body["token"])[0] == 200, "the token works")
    now = int(time.time())
    api_key = serialization.load_pem_private_key(PRIVATE_KEY.read_bytes(), None)
    bad = {
        "replayed assertion": signed,
        "unknown client": assertion(key, "qa-unknown"),
        "signed with the API's own key": assertion(api_key, "qa-client"),
        "wrong audience": assertion(key, "qa-client", aud="another-api"),
        "lifetime over 5 minutes": assertion(key, "qa-client", iat=now, exp=now + 3600),
    }
    for name, bad_assertion in bad.items():
        status, _, _ = exchange(api, bad_assertion)
        check(status == 401, f"401 for: {name}", status)


def check_certificate_binding(api, key, thumbprint):
    print("\nCertificate-bound tokens (RFC 8705), header trusted")
    other = b64url(os.urandom(32))
    status, _, _ = exchange(api, assertion(key, "qa-bound"))
    check(status == 401, "a bound client without a certificate gets 401", status)
    status, _, _ = exchange(api, assertion(key, "qa-bound"), headers={CERT_HEADER: other})
    check(status == 401, "a bound client with another certificate gets 401", status)
    status, _, body = exchange(api, assertion(key, "qa-bound"), headers={CERT_HEADER: thumbprint})
    if not check(status == 200, "a bound client with its certificate gets a token", (status, body)):
        return
    check(body["claims"].get("cnf", {}).get("x5t#S256") == thumbprint, "the token is bound", body)
    for name, headers, expected in (
        ("its certificate", {CERT_HEADER: thumbprint}, 200),
        ("another certificate", {CERT_HEADER: other}, 401),
        ("no certificate", {}, 401),
    ):
        status, _, _ = api("GET", "/v1/auth/me", body["token"], headers=headers)
        check(status == expected, f"bound token with {name} gets {expected}", status)


def check_untrusted_certificate_header(api):
    print("\nCertificate-bound tokens (RFC 8705), header not trusted")
    key = serialization.load_pem_private_key(PRIVATE_KEY.read_bytes(), None)
    thumbprint = b64url(os.urandom(32))
    token = sign(key, access_claims(cnf={"x5t#S256": thumbprint}))
    status, _, _ = api("GET", "/v1/auth/me", token, headers={CERT_HEADER: thumbprint})
    check(status == 401, "a matching but untrusted header does not unlock a bound token", status)


def check_catalogue(api, network):
    print("\nCatalogue, roles and calculations")
    viewer, editor, admin = (local_token(role) for role in ("viewer", "editor", "admin"))
    one, two = element_set()
    new = {"name": "QA OBJECT", "lineOne": one, "lineTwo": two}

    check(api("GET", "/v1/satellites")[0] == 401, "listing needs a token")
    check(api("POST", "/v1/satellites", viewer, new)[0] == 403, "a viewer cannot create")
    corrupt = {**new, "lineOne": one[:-1] + str((int(one[-1]) + 1) % 10)}
    status, _, body = api("POST", "/v1/satellites", editor, corrupt)
    check(status in (400, 422), "a wrong TLE checksum is refused", (status, body))
    status, _, body = api("POST", "/v1/satellites", editor, new)
    if not check(status == 201, "an editor creates a satellite", (status, body)):
        return
    satellite = f"/v1/satellites/{body['id']}"

    try:
        status, _, body = api("GET", "/v1/satellites?limit=1", viewer)
        check(status == 200 and len(body["data"]) == 1, "paginated list", (status, body))
        status, _, body = api("GET", satellite, viewer)
        check(status == 200 and body["name"] == "QA OBJECT", "read by id", (status, body))
        status, _, body = api("PATCH", satellite, editor, {"name": "QA OBJECT 2"})
        check(status == 200 and body["name"] == "QA OBJECT 2", "an editor updates", (status, body))

        start = f"start_time={EPOCH}"
        calculations = (
            (f"{satellite}/state?epoch={EPOCH}", "positionEciKm"),
            (f"{satellite}/groundtrack?{start}&duration_minutes=30&step_seconds=60", "trajectory"),
            (f"{satellite}/illumination?{SITE}&time={EPOCH}", "lightingState"),
            (f"{satellite}/doppler?center_freq_hz=437500000&{SITE}&time={EPOCH}", "dopplerShiftHz"),
            (f"{satellite}/passes?{SITE}&{start}&duration_days=1", "passes"),
            (f"{satellite}/decay-risk", "decayStatus"),
            (f"/v1/satellites/overhead?{SITE}&time={EPOCH}", "elevation"),
            ("/v1/satellites/decay-watch", "objects"),
        )
        for path, field in calculations:
            status, _, body = api("GET", path, viewer)
            label = path.replace(satellite, "/v1/satellites/{id}").split("?")[0]
            check(status == 200 and field in body, f"GET {label}", (status, body))

        # One element set is no history: whatever the status, nothing may be reported as found.
        status, _, body = api("GET", f"{satellite}/maneuvers", viewer)
        found = body.get("maneuvers") if status == 200 else []
        check(status in (200, 400, 422) and not found, "no maneuvers from one element set", (status, body))

        status, _, _ = api("GET", f"{satellite}/doppler?center_freq_hz=437500000&lat=91&lon=0", viewer)
        check(status == 400, "latitude 91 gets 400", status)
        check(api("DELETE", satellite, editor)[0] == 403, "an editor cannot delete")
        check(api("POST", "/v1/pipelines/sync?group=stations", editor)[0] == 403, "an editor cannot sync")
        if network:
            status, _, body = api("POST", "/v1/pipelines/sync?group=stations", admin)
            check(status == 200 and "syncedCount" in body, "feed synchronisation", (status, body))
    finally:
        check(api("DELETE", satellite, admin)[0] == 204, "an admin deletes")
    check(api("GET", satellite, viewer)[0] == 404, "the deleted satellite is gone")


# --- profiles -----------------------------------------------------------------


def write_registry(directory, key, thumbprint=None):
    pem = key.public_key().public_bytes(
        serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo
    ).decode()
    clients = [{"clientId": "qa-client", "publicKeyPem": pem, "role": "editor"}]
    if thumbprint:
        clients.append(
            {"clientId": "qa-bound", "publicKeyPem": pem, "role": "viewer", "certThumbprint": thumbprint}
        )
    path = Path(directory) / "clients.json"
    path.write_text(json.dumps(clients))
    return str(path)


def common_checks(api, client_key, network):
    check_public(api)
    check_accounts(api)
    check_tokens(api)
    check_machine_clients(api, client_key)
    check_catalogue(api, network)


def run_memory(directory, client_key, network):
    print("\n=== Profile: memory ===")
    check_startup_refusals()
    check_rate_limit()
    thumbprint = b64url(os.urandom(32))
    registry = write_registry(directory, client_key, thumbprint)
    env = base_env(8081, M2M_CLIENTS_FILE=registry, MTLS_TRUSTED_CERT_HEADER="true")
    with server(env) as api:
        common_checks(api, client_key, network)
        check_certificate_binding(api, client_key, thumbprint)


def run_distributed(directory, client_key, network):
    print("\n=== Profile: distributed ===")
    lines = (line.partition("=") for line in (ROOT / ".env").read_text().splitlines())
    secrets = {name: value.strip() for name, sep, value in lines if sep}
    env = base_env(
        8082,
        M2M_CLIENTS_FILE=write_registry(directory, client_key),
        POSTGRES_URI=f"postgres://astrea:{secrets['ASTREA_DB_PASSWORD']}@127.0.0.1:5432/astrea_sda",
        REDIS_URL=f"redis://:{secrets['ASTREA_REDIS_PASSWORD']}@127.0.0.1:6379",
        RATE_LIMIT_PREFIX="qa:",
    )
    with server(env) as api:
        common_checks(api, client_key, network)
        check_untrusted_certificate_header(api)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--profile", choices=("memory", "distributed", "all"), default="memory")
    parser.add_argument("--network", action="store_true", help="also download a feed from CelesTrak")
    args = parser.parse_args()

    subprocess.run([ROOT / "scripts" / "setup-keys.sh"], check=True)
    subprocess.run(["cargo", "build", "--locked"], cwd=ROOT, check=True)

    client_key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    profiles = {"memory": run_memory, "distributed": run_distributed}
    for name, run in profiles.items():
        if args.profile in (name, "all"):
            with tempfile.TemporaryDirectory() as directory:
                try:
                    run(directory, client_key, args.network)
                except RuntimeError as error:
                    check(False, f"profile {name}", error)
                    print(error, file=sys.stderr)

    print(f"\n{passed} passed, {len(failures)} failed")
    for name in failures:
        print(f"  FAIL  {name}")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
