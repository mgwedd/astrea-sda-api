#!/usr/bin/env bash
# Read-only smoke test of a running API; safe to point at any deployment.
#
#   API_URL  base URL (default http://localhost:8080)
#   TOKEN    access token; for a local URL one is signed with .keys/ when it is unset
#   CURL_CA_BUNDLE  CA file, if the certificate is not publicly trusted (caddy/README.md)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
API_URL="${API_URL:-http://localhost:8080}"
API_URL="${API_URL%/}"

command -v jq > /dev/null || { echo "jq is required" >&2; exit 1; }

if [ -z "${TOKEN:-}" ]; then
  case "$API_URL" in
    http://localhost:* | http://127.0.0.1:* | https://localhost:* | https://sda.localtest.me:*)
      TOKEN="$(./scripts/make-jwt.sh -q smoke-test viewer 300)" ;;
    *) echo "set TOKEN to an access token for $API_URL" >&2; exit 2 ;;
  esac
fi

body="$(mktemp)"
trap 'rm -f "$body"' EXIT
failed=0

# check <name> <expected status> <jq condition or -> <curl arguments...>
check() {
  local name="$1" expected="$2" condition="$3" status
  shift 3
  status="$(curl -sS --max-time 60 -o "$body" -w '%{http_code}' "$@")" || status="no answer"
  if [ "$status" != "$expected" ]; then
    echo "FAIL  $name: status $status, expected $expected"
  elif [ "$condition" != "-" ] && ! jq -e "$condition" "$body" > /dev/null 2>&1; then
    echo "FAIL  $name: unexpected body: $(head -c 300 "$body")"
  else
    echo "PASS  $name"
    return
  fi
  failed=$((failed + 1))
}

# From a file descriptor, so the token does not show up in the process list.
authorized() {
  local name="$1" expected="$2" condition="$3"
  shift 3
  check "$name" "$expected" "$condition" -K <(printf 'header = "Authorization: Bearer %s"\n' "$TOKEN") "$@"
}

echo "Smoke test: $API_URL"
check "liveness" 200 - "$API_URL/health"
check "readiness" 200 - "$API_URL/ready"
check "OpenAPI document" 200 '.paths | length > 0' "$API_URL/api-docs/openapi.json"
check "no token gets 401" 401 - "$API_URL/v1/satellites?limit=1"
authorized "token accepted" 200 '.sub | length > 0' "$API_URL/v1/auth/me"
authorized "satellite list" 200 '.data | type == "array"' "$API_URL/v1/satellites?limit=1"
authorized "decay watch" 200 '.objects | type == "array"' "$API_URL/v1/satellites/decay-watch?limit=1"
authorized "collision probability" 200 '.collisionProbability >= 0 and .collisionProbability <= 1' \
  -H "Content-Type: application/json" \
  -d '{"missDistanceKm":0.5,"relativeVelocityKms":10,"hardBodyRadiusM":10,"sigma1M":100,"sigma2M":100}' \
  "$API_URL/v1/conjunctions/collision-probability"

[ "$failed" -eq 0 ] || { echo "$failed failed"; exit 1; }
echo "all passed"
