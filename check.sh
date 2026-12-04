#!/usr/bin/env bash
# Every local (and CI) check, in docker: ./check.sh
set -euo pipefail
cd "$(dirname "$0")"
step() { echo "== $1"; shift; "$@" || { echo "FAILED: $*" >&2; exit 1; }; }

step fmt ./dev.sh fmt --all --check
step clippy ./dev.sh clippy --workspace --all-targets -- -D warnings
step test ./dev.sh test --workspace
echo "all checks passed"
