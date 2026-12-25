#!/usr/bin/env bash
# Builds the production image. The test suite runs inside the build and has to pass.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
tag="${1:-astrea-sda-api:latest}"

docker build -t "$tag" .
echo "Built $tag"
