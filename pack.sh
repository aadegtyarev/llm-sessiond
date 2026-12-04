#!/usr/bin/env bash
# Static musl releases -> dist/. Mirrors the release.yml build locally, without zig or musl-gcc:
# rust-lld (bundled with the toolchain) links both targets into fully static binaries.
set -euo pipefail
cd "$(dirname "$0")"
rm -rf dist
docker run --rm -v "$PWD":/src -w /src \
  -e CARGO_HOME=/src/target/cargo-home -e CARGO_TARGET_DIR=/src/target \
  -e RUSTFLAGS="-C linker=rust-lld" \
  rust:1.100-bookworm sh -c '
    set -e
    rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl >/dev/null
    cargo build --release --locked --bin llm-sessiond \
      --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl
    mkdir -p dist
    for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
      cp "target/$t/release/llm-sessiond" "dist/llm-sessiond-$t"
    done
    (cd dist && sha256sum -- * > SHA256SUMS)
  '
ls -l dist
