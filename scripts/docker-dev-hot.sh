#!/usr/bin/env bash
# PostgreSQL, Redis and Caddy in Docker; the API on the host, rebuilt on change.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
./scripts/setup-keys.sh

docker compose -f docker-compose.dev-hot.yml up -d

env_value() { sed -n "s/^$1=//p" .env; }

export ASTREA_ENV=development
POSTGRES_URI="postgres://astrea:$(env_value ASTREA_DB_PASSWORD)@127.0.0.1:5432/astrea_sda"
REDIS_URL="redis://:$(env_value ASTREA_REDIS_PASSWORD)@127.0.0.1:6379"
export POSTGRES_URI REDIS_URL
export PORT=8080
export ENABLE_DISCOVERY_PIPELINE=true
# Caddy appends one X-Forwarded-For hop. The loopback API port can still be called directly.
export RATE_LIMIT_TRUSTED_PROXY_HOPS=1

# Caddy reaches the host through host.docker.internal. Docker Desktop forwards that to loopback; on
# Linux it is the bridge address, so there the API has to listen on every interface.
case "$(uname -s)" in
  Linux) export HOST=0.0.0.0 ;;
  *) export HOST=127.0.0.1 ;;
esac

cat << 'INFO'

  API          https://sda.localtest.me:8443  (or http://localhost:8080)
  PostgreSQL   127.0.0.1:5432   Redis 127.0.0.1:6379   (passwords in .env)
  Trusting the local certificate: caddy/README.md
  Stop the containers with: make stop

INFO

if command -v cargo-watch > /dev/null; then
  exec cargo watch -x 'run --locked'
else
  echo "cargo-watch is not installed (make install-dev); running once without reload" >&2
  exec cargo run --locked
fi
