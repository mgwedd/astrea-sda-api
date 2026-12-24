#!/usr/bin/env bash
# Everything in Docker, with the API rebuilt on change. Extra arguments go to `docker compose up`.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
./scripts/setup-keys.sh

cat << 'INFO'

  API          https://sda.localtest.me:8443  (or http://localhost:8880)
  PostgreSQL   127.0.0.1:5433   Redis 127.0.0.1:6380   (passwords in .env)
  Trusting the local certificate: caddy/README.md
  The first start compiles every dependency and takes several minutes.

INFO

exec docker compose -f docker-compose.dev.yml up --build "$@"
