#!/usr/bin/env bash
# The three mandatory local checks before every PR (no CI in this repo).
# cargo test needs a reachable Postgres (`docker compose up -d` or DATABASE_URL).
set -euo pipefail
cd "$(dirname "$0")/.."

echo "==> cargo fmt --check"
cargo fmt --check
echo "==> cargo clippy --all-targets -- -D warnings"
cargo clippy --all-targets -- -D warnings
echo "==> cargo test"
cargo test
echo "All checks passed."
