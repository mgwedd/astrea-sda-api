#!/usr/bin/env bash
# Opens one of the API documentation front ends.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

case "${1:-server}" in
  1 | server | swagger)
    echo "Swagger UI: http://localhost:8080/   ReDoc: http://localhost:8080/docs"
    ./scripts/setup-keys.sh
    # In-memory storage, reachable from this machine only.
    ASTREA_ENV=development HOST=127.0.0.1 exec cargo run --locked
    ;;
  2 | fern)
    exec npx --yes fern-api@5.143.1 docs dev
    ;;
  3 | static | html)
    echo "http://localhost:8000"
    exec python3 -m http.server 8000 --bind 127.0.0.1 --directory api-docs
    ;;
  4 | jwt | token)
    exec ./scripts/make-jwt.sh "${2:-admin_user}" "${3:-admin}"
    ;;
  *)
    echo "usage: $0 [server|fern|static|jwt [subject] [role]]" >&2
    exit 2
    ;;
esac
