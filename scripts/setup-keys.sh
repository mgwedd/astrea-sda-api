#!/usr/bin/env bash
# Creates what the workstation stacks need and nothing else:
#   .keys/rsa_private.pem, .keys/rsa_public.pem   JWT signing key pair
#   .env                                          random passwords for docker-compose*.yml
# Existing values are kept. --force replaces the key pair, which invalidates every issued token.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
umask 077

log() { echo "$*" >&2; }

force=0
case "${1:-}" in
  "") ;;
  --force) force=1 ;;
  *) log "usage: $0 [--force]"; exit 2 ;;
esac

command -v openssl > /dev/null || { log "openssl is required"; exit 1; }

# --- .env ---------------------------------------------------------------------
if [ ! -f .env ]; then
  cp .env.example .env
  log "Created .env from .env.example"
fi
chmod 600 .env

# Sets $1 to $2 unless .env already gives it a value.
ensure_env() {
  local name="$1" value="$2" tmp
  if grep -Eq "^${name}=.+" .env; then return; fi
  tmp="$(mktemp .env.XXXXXX)"
  awk -v name="$name" -v value="$value" '
    index($0, name "=") == 1 { if (!done) print name "=" value; done = 1; next }
    { print }
    END { if (!done) print name "=" value }
  ' .env > "$tmp"
  mv "$tmp" .env
  log "Set ${name} in .env"
}

ensure_env ASTREA_DB_PASSWORD "$(openssl rand -hex 24)"
ensure_env ASTREA_REDIS_PASSWORD "$(openssl rand -hex 24)"
ensure_env BOOTSTRAP_ADMIN_EMAIL admin@sda.localtest.me
ensure_env BOOTSTRAP_ADMIN_PASSWORD "$(openssl rand -hex 16)"
ensure_env ASTREA_UID "$(id -u)"
ensure_env ASTREA_GID "$(id -g)"

# --- RSA key pair -------------------------------------------------------------
private=.keys/rsa_private.pem
public=.keys/rsa_public.pem
mkdir -p .keys
chmod 700 .keys

if [ "$force" -eq 1 ] || [ ! -s "$private" ]; then
  tmp="$(mktemp .keys/new.XXXXXX)"
  trap 'rm -f "$tmp"' EXIT
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$tmp" 2> /dev/null ||
    { log "openssl could not generate an RSA key"; exit 1; }
  mv "$tmp" "$private"
  rm -f "$public"
  log "Created $private"
fi
chmod 600 "$private"

# Always derived from the private key, so the two cannot disagree.
if [ ! -s "$public" ]; then
  openssl pkey -in "$private" -pubout -out "$public"
  chmod 644 "$public"
  log "Created $public"
fi
