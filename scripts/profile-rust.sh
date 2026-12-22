#!/usr/bin/env bash
# Profile the Rust backend with samply against a scratch debug build and copies of the databases.
#
#   scripts/profile-rust.sh             build the scratch binary, then run samply
#   scripts/profile-rust.sh --no-build  reuse the previously built scratch binary
#
# DEV ONLY. It builds into $PUSTAKA_PROFILE_DIR (default ~/.cache/pustaka-profile) with release
# optimisation plus line-table debug info and frame pointers, and runs against a temporary copy of
# app.db and metadata.db with config_calibre_dir pointed at the copy. The live databases and
# library are only read by SQLite's backup API; temporary copies are deleted on exit (app.db holds
# password hashes).
#
# Needs samply (`cargo install --locked samply`), python3 (SQLite backup) and, on Linux, perf event
# access. When kernel.perf_event_paranoid > 1 and this is not root, it runs samply inside a
# privileged root container of $SAMPLY_DOCKER_IMAGE (default calibre-web:local) instead, if the image
# exists; set SAMPLY_DOCKER=1 to force that mode. While the server runs, send requests to
# http://127.0.0.1:8084 (LISTEN overrides) and stop it when done: Ctrl-C, or in container mode
# signal the printed target command. Container profiles are saved to $SAMPLY_OUTPUT (default
# $PUSTAKA_PROFILE_DIR/profile.json.gz); load them with `samply load`.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="${PUSTAKA_PROFILE_DIR:-$HOME/.cache/pustaka-profile}"
TARGET_DIR="$STATE/target"
BIN="$TARGET_DIR/release/taratsa_backend"
SAMPLY="${SAMPLY:-samply}"
APP_DB="${APP_DB_PATH:-$REPO/data/app.db}"
METADATA_DB="${METADATA_DB_PATH:-$REPO/library/metadata.db}"
DOCKER_IMAGE="${SAMPLY_DOCKER_IMAGE:-calibre-web:local}"
DOCKER_MODE="${SAMPLY_DOCKER:-auto}"
USE_DOCKER=0
[ "$DOCKER_MODE" = "1" ] && USE_DOCKER=1
BUILD=1

case "${1:-}" in
  --no-build) BUILD=0 ;;
  "") ;;
  -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
  *) echo "unknown argument: $1" >&2; exit 2 ;;
esac

command -v "$SAMPLY" >/dev/null || {
  echo "samply not found: cargo install --locked samply (or set SAMPLY)" >&2
  exit 1
}
SAMPLY_BIN="$(command -v "$SAMPLY")"
command -v python3 >/dev/null || { echo "python3 is required to copy the SQLite databases" >&2; exit 1; }
[ -r "$APP_DB" ] || { echo "app.db not found: $APP_DB" >&2; exit 1; }
[ -r "$METADATA_DB" ] || { echo "metadata.db not found: $METADATA_DB" >&2; exit 1; }

if [ "$USE_DOCKER" -eq 0 ] && [ "$DOCKER_MODE" != "0" ] && [ "$(id -u)" -ne 0 ]; then
  paranoid="$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null || echo 0)"
  if [ "${paranoid:-0}" -gt 1 ] 2>/dev/null; then
    if command -v docker >/dev/null 2>&1 && docker image inspect "$DOCKER_IMAGE" >/dev/null 2>&1; then
      echo "perf_event_paranoid=$paranoid; running samply in a privileged $DOCKER_IMAGE container" >&2
      echo "(set SAMPLY_DOCKER=1 to force this, or sudo sysctl kernel.perf_event_paranoid=1 for host mode)" >&2
      USE_DOCKER=1
    else
      echo "warning: kernel.perf_event_paranoid=$paranoid; samply needs <= 1 or CAP_PERFMON." >&2
      echo "         sudo sysctl kernel.perf_event_paranoid=1   (temporary; resets on reboot)" >&2
    fi
  fi
fi
if [ "$USE_DOCKER" -eq 1 ]; then
  command -v docker >/dev/null || { echo "docker is required for container mode" >&2; exit 1; }
  docker image inspect "$DOCKER_IMAGE" >/dev/null 2>&1 || {
    echo "Docker image $DOCKER_IMAGE not found (set SAMPLY_DOCKER_IMAGE)" >&2
    exit 1
  }
fi

if [ "$BUILD" -eq 1 ]; then
  mkdir -p "$STATE"
  echo "building scratch profiling binary into $TARGET_DIR (release + line tables + frame pointers)..." >&2
  CARGO_TARGET_DIR="$TARGET_DIR" \
  CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
  CARGO_PROFILE_RELEASE_STRIP=none \
  RUSTFLAGS="-C force-frame-pointers=yes" \
    cargo build --release --locked --manifest-path "$REPO/rust/backend/Cargo.toml"
fi
[ -x "$BIN" ] || { echo "no profiling binary at $BIN; run without --no-build" >&2; exit 1; }

RUN="$(mktemp -d "${TMPDIR:-/tmp}/pustaka-profile.XXXXXX")"
PROFILE_OUTPUT="${SAMPLY_OUTPUT:-$STATE/profile.json.gz}"
CONTAINER_NAME="${SAMPLY_CONTAINER_NAME:-pustaka-profile-$$}"
cleanup() {
  if [ "$USE_DOCKER" -eq 1 ] && [ -f "$RUN/samply-profile.json.gz" ] && [ "${PROFILE_SAVED:-0}" -eq 0 ]; then
    mkdir -p "$(dirname "$PROFILE_OUTPUT")"
    cp "$RUN/samply-profile.json.gz" "$PROFILE_OUTPUT" 2>/dev/null || true
  fi
  if [ "$USE_DOCKER" -eq 1 ]; then
    docker run --rm --user 0:0 -v "$RUN:/profiled" --entrypoint sh "$DOCKER_IMAGE" \
      -c 'rm -rf /profiled/* /profiled/.[!.]* /profiled/..?* 2>/dev/null || true' >/dev/null 2>&1 || true
  fi
  rm -rf "$RUN" 2>/dev/null || true
}
trap cleanup EXIT

mkdir -p "$RUN/library" "$RUN/cache" "$RUN/ocr-cache/results"
# Consistent snapshots of the live databases. The copy's library setting points at the copied
# metadata.db so no request touches the live library.
LIBRARY_SETTING="$RUN/library"
[ "$USE_DOCKER" -eq 1 ] && LIBRARY_SETTING="/profiled/library"
python3 - "$APP_DB" "$RUN/app.db" "$METADATA_DB" "$RUN/library/metadata.db" "$LIBRARY_SETTING" <<'PY'
import sqlite3, sys
src_app, dst_app, src_meta, dst_meta, library = sys.argv[1:]
with sqlite3.connect(f"file:{src_app}?mode=ro", uri=True) as src, sqlite3.connect(dst_app) as dst:
    src.backup(dst)
with sqlite3.connect(f"file:{src_meta}?mode=ro", uri=True) as src, sqlite3.connect(dst_meta) as dst:
    src.backup(dst)
with sqlite3.connect(dst_app) as db:
    db.execute(
        "UPDATE settings SET config_calibre_dir = ?1, config_calibre_split = 0, config_calibre_split_dir = ''",
        (library,),
    )
    db.commit()
PY

LISTEN_ADDR="${LISTEN:-127.0.0.1:8084}"
echo "profiling on http://$LISTEN_ADDR with scratch databases in $RUN (removed on exit)" >&2
if [ "$USE_DOCKER" -eq 1 ]; then
  echo "send requests, then stop with: docker exec $CONTAINER_NAME sh -c 'for p in /proc/[0-9]*; do case \"\$(readlink \"\$p/exe\" 2>/dev/null)\" in *taratsa_backend) kill -INT \"\${p#/proc/}\";; esac; done'" >&2
  DOCKER_ARGS=(
    --rm --privileged --user 0:0 --network host --name "$CONTAINER_NAME"
    -v "$SAMPLY_BIN:/usr/local/bin/samply:ro"
    -v "$BIN:/usr/local/bin/taratsa_backend:ro"
    -v "$RUN:/profiled"
    -v "$REPO/rust/backend/assets:/assets:ro"
    -e APP_DB_PATH=/profiled/app.db
    -e "LISTEN=$LISTEN_ADDR"
    -e CACHE_DIRECTORY=/profiled/cache
    -e OCR_CACHE_DIR=/profiled/ocr-cache/results
    -e ASSETS_DIR=/assets
    -e CALIBRE_DBPATH=/profiled
    -e UMAMI_URL=off
    -e "RUST_LOG=${RUST_LOG:-taratsa_backend=debug}"
    -e "RUST_LOG_TIMING=${RUST_LOG_TIMING:-1}"
  )
  if [ -f "$REPO/frontend/src/data/book-slugs.json" ]; then
    DOCKER_ARGS+=(-v "$REPO/frontend/src/data/book-slugs.json:/book-slugs.json:ro" -e BOOK_SLUGS_PATH=/book-slugs.json)
  fi
  docker run "${DOCKER_ARGS[@]}" --entrypoint /usr/local/bin/samply "$DOCKER_IMAGE" \
    record --save-only --output /profiled/samply-profile.json.gz /usr/local/bin/taratsa_backend
  if [ -f "$RUN/samply-profile.json.gz" ]; then
    mkdir -p "$(dirname "$PROFILE_OUTPUT")"
    cp "$RUN/samply-profile.json.gz" "$PROFILE_OUTPUT"
    PROFILE_SAVED=1
    echo "profile saved to $PROFILE_OUTPUT" >&2
    echo "open it with: samply load \"$PROFILE_OUTPUT\"" >&2
  fi
else
  echo "send requests, then Ctrl-C to stop and open the samply profile" >&2
  HOST_ARGS=()
  if [ -n "${SAMPLY_OUTPUT:-}" ]; then
    mkdir -p "$(dirname "$PROFILE_OUTPUT")"
    HOST_ARGS=(--save-only --output "$PROFILE_OUTPUT")
  fi
  APP_DB_PATH="$RUN/app.db" \
  LISTEN="$LISTEN_ADDR" \
  CACHE_DIRECTORY="$RUN/cache" \
  OCR_CACHE_DIR="$RUN/ocr-cache/results" \
  ASSETS_DIR="$REPO/rust/backend/assets" \
  BOOK_SLUGS_PATH="$REPO/frontend/src/data/book-slugs.json" \
  CALIBRE_DBPATH="$RUN" \
  UMAMI_URL=off \
  RUST_LOG="${RUST_LOG:-taratsa_backend=debug}" \
  RUST_LOG_TIMING="${RUST_LOG_TIMING:-1}" \
    "$SAMPLY" record "${HOST_ARGS[@]}" "$BIN"
fi
