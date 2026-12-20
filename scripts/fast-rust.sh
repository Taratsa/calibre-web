#!/usr/bin/env bash
# Fast edit-and-test loop for the Rust backend: runs `forge` (https://github.com/0xtlt/forge) inside a Debian 13
# container, because Forge needs glibc >= 2.38 and this host has 2.36. DEV ONLY: the production image is built by
# the Dockerfile with plain rustc + LLVM, and `--release`, clippy and the image checks stay on cargo.
#
#   scripts/fast-rust.sh check                       # cargo check, Forge backend
#   scripts/fast-rust.sh test --test gallery_seo     # build + run (each test in its own process with `test --fast`)
#   scripts/fast-rust.sh test --no-run               # only build the tests
#   scripts/fast-rust.sh setup                       # first time: build the image and install Forge
#   scripts/fast-rust.sh doctor | shell | <any forge args>
#
# State lives in ~/.cache/pustaka-forge (Forge, its store, the target dir): nothing is written to the repo
# except through the bind-mounted working tree itself. Measured 2026-12-20 on this host (loaded, 8 cores): a one-file
# edit rebuilt the gallery_seo test in 10.6-11.1 s against 45-54 s with cargo; cold builds were equal.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${PUSTAKA_FORGE_DIR:-$HOME/.cache/pustaka-forge}"
IMAGE="${PUSTAKA_FORGE_IMAGE:-pustaka-forge:trixie}"
CRATE="$REPO/rust/backend"

setup() {
  mkdir -p "$STATE/home" "$STATE/target"
  local ctx
  ctx="$(mktemp -d)"
  cat >"$ctx/Dockerfile" <<'EOF'
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config curl ca-certificates git libssl-dev libsqlite3-dev cmake clang \
 && rm -rf /var/lib/apt/lists/*
EOF
  docker build -q -t "$IMAGE" "$ctx" >/dev/null
  rm -rf "$ctx"
  curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/0xtlt/forge/main/install.sh -o "$STATE/install.sh"
  run sh "$STATE/install.sh"
  run forge store config set "$STATE/store-same-fs" >/dev/null 2>&1 || true
}

# The container runs as the caller (a plugin directory owned by another user is refused) with the host's rustup
# toolchain mounted in, so Forge compiles with the same pinned 1.100.1 as rust-toolchain.toml.
run() {
  docker run --rm -t -u "$(id -u):$(id -g)" \
    -e HOME="$HOME" -e FORGE_HOME="$STATE/home" -e CARGO_TARGET_DIR="$STATE/target" \
    -e PATH="$HOME/.cargo/bin:$STATE/home/bin:/usr/local/bin:/usr/bin:/bin" \
    -v "$HOME/.cargo:$HOME/.cargo" -v "$HOME/.rustup:$HOME/.rustup" -v "$STATE:$STATE" \
    -v "$REPO:$REPO" -w "$CRATE" "$IMAGE" "$@"
}

case "${1:-}" in
  setup) setup ;;
  shell) run bash ;;
  "") sed -n '2,13p' "${BASH_SOURCE[0]}"; exit 2 ;;
  *) [ -x "$STATE/home/bin/forge" ] || { echo "Forge is not installed: run scripts/fast-rust.sh setup" >&2; exit 1; }
     run forge "$@" ;;
esac
