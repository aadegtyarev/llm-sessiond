#!/usr/bin/env bash
# Run cargo inside the rust container: ./dev.sh build | test | clippy ...
set -euo pipefail
cd "$(dirname "$0")"
# Rootless docker maps container root to the host user; otherwise run as the host user.
tty=(); [ -t 0 ] && tty=(-t)
user=(); docker info 2>/dev/null | grep -q rootless || user=(-u "$(id -u):$(id -g)")
image=rust:1.100-bookworm; target=/src/target
# --sig-proxy: the host `timeout` kills the docker client only; without it the container keeps
# running its cargo/test after the client is gone. --init: cargo would otherwise be PID 1 and
# ignore the forwarded SIGTERM.
exec docker run --rm -i --sig-proxy --init "${tty[@]}" \
  "${user[@]}" \
  -v "$PWD":/src -w /src \
  -e CARGO_HOME=/src/target/cargo-home -e CARGO_TARGET_DIR=$target \
  -e HOME=/src/target/home \
  $image sh -c '
    mkdir -p "$HOME"
    case "$1" in fmt|clippy) rustup component add rustfmt clippy >/dev/null 2>&1 || true ;; esac
    exec cargo "$@"' sh "$@"
