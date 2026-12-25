#!/usr/bin/env bash
# Runs the release image in production mode on this machine, with PostgreSQL, Redis and Caddy.
# Extra arguments go to `docker compose up`.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
./scripts/setup-keys.sh

docker compose --profile local up -d --build --wait "$@"

cat << 'INFO'

  API          https://sda.localtest.me:8443  (or http://localhost:8880)
  Admin login  BOOTSTRAP_ADMIN_EMAIL and BOOTSTRAP_ADMIN_PASSWORD in .env
  Trusting the local certificate: caddy/README.md
  This is a workstation stack. DOCKER.md lists what a real deployment needs.

INFO
