#!/usr/bin/env bash
# Fast edit-and-test loop for the Rust backend: runs `forge` (https://github.com/0xtlt/forge) inside a Debian 13
# container, because Forge needs glibc >= 2.38 and this host has 2.36. DEV ONLY: `--release`, clippy and the image
# checks stay on the Dockerfile/cargo build.
#
#   scripts/fast-rust.sh check                       # cargo check, Forge backend
#   scripts/fast-rust.sh test --test gallery_seo     # build + run (`forge test --fast`: one process per test, parallel)
#   scripts/fast-rust.sh test --no-run               # only build the tests
#   scripts/fast-rust.sh test --no-fast --test ...   # plain Forge/Cargo test harness (without --fast)
#   scripts/fast-rust.sh setup                       # first time: build the image and install Forge
#   scripts/fast-rust.sh doctor | shell | <any forge args>
# `FAST_RUST_NO_FAST=1` also turns `--fast` off for every test invocation.
#
# State lives in ~/.cache/pustaka-forge (Forge, its store, the target dir): nothing is written to the repo
# except through the bind-mounted working tree itself. Measured 2026-12-20 on this host (loaded, 8 cores): a one-file
# edit rebuilt the gallery_seo test in 10.6-11.1 s against 45-54 s with cargo; cold builds were equal.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${PUSTAKA_FORGE_DIR:-$HOME/.cache/pustaka-forge}"
IMAGE="${PUSTAKA_FORGE_IMAGE:-pustaka-forge:trixie}"
CRATE="$REPO/rust/backend"
TOOLCHAIN="$(sed -n 's/^channel *= *"\([^"]*\)".*/\1/p' "$REPO/rust-toolchain.toml" 2>/dev/null | head -n1 || true)"

setup() {
  # Forge refuses a backend plugin under a group-writable directory (a umask of 002 creates one).
  umask 022
  mkdir -p "$STATE/home"
  chmod -R go-w "$STATE"
  mkdir -p "$STATE/home" "$STATE/target"
  local ctx
  ctx="$(mktemp -d)"
  cat >"$ctx/Dockerfile" <<'EOF'
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config curl ca-certificates git libssl-dev libsqlite3-dev cmake clang ghostscript poppler-utils \
 && rm -rf /var/lib/apt/lists/*
EOF
  docker build -q -t "$IMAGE" "$ctx" >/dev/null
  rm -rf "$ctx"
  curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/0xtlt/forge/main/install.sh -o "$STATE/install.sh"
  run sh "$STATE/install.sh"
  # `pdf_render` loads PDFium at run time: the same pinned release as the Dockerfile's `pdfium` stage.
  mkdir -p "$STATE/pdfium"
  local release sum
  release="$(sed -n 's/^ARG PDFIUM_RELEASE=//p' "$REPO/Dockerfile")"
  sum="$(sed -n "s/.*echo '\([0-9a-f]*\)  pdfium.tgz'.*/\1/p" "$REPO/Dockerfile")"
  curl --proto '=https' --tlsv1.2 -fsSL -o "$STATE/pdfium/pdfium.tgz" \
    "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/$release/pdfium-linux-x64.tgz"
  echo "$sum  $STATE/pdfium/pdfium.tgz" | sha256sum -c -
  tar xzf "$STATE/pdfium/pdfium.tgz" -C "$STATE/pdfium" --strip-components=1 lib/libpdfium.so
  rm "$STATE/pdfium/pdfium.tgz"
  run forge store config set "$STATE/store-same-fs" >/dev/null 2>&1 || true
}

# The container runs as the caller (a plugin directory owned by another user is refused) with the host's rustup
# toolchain mounted in. `forge +<channel>` selects the toolchain pinned in `rust-toolchain.toml`.
run() {
  docker run --rm -t -u "$(id -u):$(id -g)" \
    -e HOME="$HOME" -e FORGE_HOME="$STATE/home" -e CARGO_TARGET_DIR="$STATE/target" \
    -e PATH="$HOME/.cargo/bin:$STATE/home/bin:/usr/local/bin:/usr/bin:/bin" \
    -e PDFIUM_LIB="$STATE/pdfium/libpdfium.so" \
    -v "$HOME/.cargo:$HOME/.cargo" -v "$HOME/.rustup:$HOME/.rustup" -v "$STATE:$STATE" \
    -v "$REPO:$REPO" -w "$CRATE" "$IMAGE" "$@"
}

forge_cmd() {
  case "${1:-}" in
    +*) run forge "$@" ;;
    *) if [ -n "$TOOLCHAIN" ]; then run forge "+$TOOLCHAIN" "$@"; else run forge "$@"; fi ;;
  esac
}

case "${1:-}" in
  setup) setup ;;
  shell) run bash ;;
  test)
    shift
    args=()
    fast=1
    [ "${FAST_RUST_NO_FAST:-0}" = 1 ] && fast=0
    past_separator=0
    for arg in "$@"; do
      if [ "$past_separator" = 1 ]; then
        args+=("$arg")
        continue
      fi
      case "$arg" in
        --) past_separator=1; args+=("$arg") ;;
        --fast) fast=1 ;;
        --no-fast) fast=0 ;;
        *) args+=("$arg") ;;
      esac
    done
    [ "$fast" = 1 ] && args=(--fast "${args[@]}")
    [ -x "$STATE/home/bin/forge" ] || { echo "Forge is not installed: run scripts/fast-rust.sh setup" >&2; exit 1; }
    # Lib tests start `pdf_render`, which `cargo test --lib` does not build.
    profile=()
    [[ " ${args[*]} " == *" --release "* ]] && profile=(--release)
    forge_cmd build "${profile[@]}" --bin pdf_render
    forge_cmd test "${args[@]}" ;;
  "") sed -n '2,13p' "${BASH_SOURCE[0]}"; exit 2 ;;
  *) [ -x "$STATE/home/bin/forge" ] || { echo "Forge is not installed: run scripts/fast-rust.sh setup" >&2; exit 1; }
     forge_cmd "$@" ;;
esac
