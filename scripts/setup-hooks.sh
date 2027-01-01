#!/usr/bin/env bash
# Points git at the repository's hooks (.githooks): format, lint, tests and commit message checks.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
chmod +x .githooks/*
git config core.hooksPath .githooks
echo "Git hooks enabled from .githooks"
