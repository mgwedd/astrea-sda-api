#!/usr/bin/env bash
# Signs an access token for a development server with the local private key.
# Only the token goes to stdout, so TOKEN=$(./scripts/make-jwt.sh) works. Everything else is stderr.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

usage() {
  echo "usage: $0 [-q] [subject] [viewer|editor|admin] [lifetime in seconds]" >&2
  echo "defaults: admin_user admin 3600; key: \$RSA_PRIVATE_KEY_FILE or .keys/rsa_private.pem" >&2
  exit 2
}

quiet=0
args=()
for arg in "$@"; do
  case "$arg" in
    -q | --raw) quiet=1 ;;
    -*) usage ;;
    *) args+=("$arg") ;;
  esac
done

subject="${args[0]:-admin_user}"
role="${args[1]:-admin}"
ttl="${args[2]:-3600}"

# These go into JSON verbatim, so anything that would need escaping is refused.
[[ "$subject" =~ ^[A-Za-z0-9@._:+-]+$ ]] || { echo "invalid subject: $subject" >&2; usage; }
[[ "$role" =~ ^(viewer|editor|admin)$ ]] || { echo "invalid role: $role" >&2; usage; }
[[ "$ttl" =~ ^[1-9][0-9]{0,8}$ ]] || { echo "invalid lifetime: $ttl" >&2; usage; }

if [ -n "${RSA_PRIVATE_KEY_FILE:-}" ]; then
  key="$RSA_PRIVATE_KEY_FILE"
else
  ./scripts/setup-keys.sh
  key=.keys/rsa_private.pem
fi

# The same scopes the API grants each role when it issues a token itself.
case "$role" in
  viewer) scope="read:satellites" ;;
  editor) scope="read:satellites write:satellites" ;;
  admin) scope="read:satellites write:satellites admin:satellites" ;;
esac

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }

now="$(date +%s)"
header='{"alg":"RS256","typ":"JWT"}'
claims="{\"iss\":\"astrea-sda-api\",\"aud\":\"astrea-sda-api\",\"sub\":\"$subject\",\"role\":\"$role\",\"scope\":\"$scope\",\"iat\":$now,\"nbf\":$now,\"exp\":$((now + ttl))}"
input="$(printf '%s' "$header" | b64url).$(printf '%s' "$claims" | b64url)"
signature="$(printf '%s' "$input" | openssl dgst -sha256 -sign "$key" -binary | b64url)"

[ "$quiet" -eq 1 ] || echo "RS256 token: subject=$subject role=$role lifetime=${ttl}s key=$key" >&2
printf '%s.%s\n' "$input" "$signature"
