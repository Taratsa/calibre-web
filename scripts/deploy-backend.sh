#!/usr/bin/env bash
# Rolling, zero-downtime deployment of the Rust backend.
#
# The public address (`calibre-web-automated:8084`) is a stable TCP gateway that nginx and Astro already use. The
# backend runs as the `calibre-web-backend` Compose service without a fixed container name. This script:
#   1. builds the backend image
#   2. pins the gateway to the current backend and scales the service to two replicas
#   3. waits for the replacement replica to become healthy
#   4. atomically switches the gateway target (new connections use the new replica; established connections stay on
#      the old one)
#   5. stops the old replica with SIGTERM (the backend drains in-flight HTTP requests) and removes it
#
# Usage:
#   scripts/deploy-backend.sh [--no-build] [--health-timeout SECONDS] [--drain-seconds SECONDS]
#
# Environment overrides:
#   DRAIN_SECONDS       Docker stop timeout for the old replica (default 300)
#   HEALTH_TIMEOUT      Seconds to wait for the replacement healthy status (default 180)
#   SWITCH_WAIT          Seconds after switching the target before stopping the old replica (default 1)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BUILD=true
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-180}"
DRAIN_SECONDS="${DRAIN_SECONDS:-300}"
SWITCH_WAIT="${SWITCH_WAIT:-1}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build) BUILD=false; shift ;;
        --health-timeout) HEALTH_TIMEOUT="$2"; shift 2 ;;
        --drain-seconds) DRAIN_SECONDS="$2"; shift 2 ;;
        --help|-h)
            sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

log() { printf '[deploy-backend] %s\n' "$*"; }
die() { printf '[deploy-backend] error: %s\n' "$*" >&2; exit 1; }

GATEWAY="calibre-web-automated"
TARGET_FILE="$ROOT/docker/gateway/backend-target"
BACKEND_SERVICE="calibre-web-backend"

if [[ "$(docker inspect -f '{{.State.Running}}' "$GATEWAY" 2>/dev/null || true)" != "true" ]]; then
    die "$GATEWAY is not running; start the stack with: docker compose up -d"
fi
if ! docker inspect -f '{{json .Config.Entrypoint}}' "$GATEWAY" | grep -q '"gateway"'; then
    die "$GATEWAY is not the backend gateway yet; run the one-time migration: docker compose up -d --build"
fi

PROJECT="$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' "$GATEWAY" 2>/dev/null || true)"
if [[ -z "$PROJECT" ]]; then
    PROJECT="$(basename "$ROOT")"
fi
PROJECT="${PROJECT//[^a-zA-Z0-9_.-]/}"
compose() { docker compose -p "$PROJECT" "$@"; }

list_backends() {
    docker ps \
        --filter "label=com.docker.compose.project=$PROJECT" \
        --filter "label=com.docker.compose.service=$BACKEND_SERVICE" \
        --filter status=running \
        --format '{{.ID}} {{.Names}}'
}

write_target() {
    mkdir -p "$(dirname "$TARGET_FILE")"
    printf '%s\n' "$1" > "$TARGET_FILE.tmp"
    mv "$TARGET_FILE.tmp" "$TARGET_FILE"
}

if [[ "$BUILD" == true ]]; then
    log "building $BACKEND_SERVICE image"
    compose build "$BACKEND_SERVICE"
fi

mapfile -t BEFORE_RAW < <(list_backends)
if [[ "${#BEFORE_RAW[@]}" -ne 1 ]]; then
    die "expected exactly one running $BACKEND_SERVICE replica, found ${#BEFORE_RAW[@]}; clean up extra replicas first"
fi
OLD_ID="${BEFORE_RAW[0]%% *}"
OLD_NAME="${BEFORE_RAW[0]#* }"
log "current backend: $OLD_NAME ($OLD_ID)"

# Pin the gateway to the existing replica before scaling up: the service DNS name would otherwise return both
# replicas during the rollout and split established keepalive traffic across them.
write_target "$OLD_NAME:8084"
sleep "$SWITCH_WAIT"

log "starting replacement replica"
compose up -d --no-deps --no-recreate --scale "$BACKEND_SERVICE=2" "$BACKEND_SERVICE" >/dev/null

mapfile -t AFTER_RAW < <(list_backends)
NEW_LINE=""
for line in "${AFTER_RAW[@]}"; do
    if [[ "${line%% *}" != "$OLD_ID" ]]; then
        NEW_LINE="$line"
        break
    fi
done
if [[ -z "$NEW_LINE" ]]; then
    die "Compose did not create a replacement $BACKEND_SERVICE replica"
fi
NEW_ID="${NEW_LINE%% *}"
NEW_NAME="${NEW_LINE#* }"
log "replacement: $NEW_NAME ($NEW_ID)"

healthy=false
deadline=$((SECONDS + HEALTH_TIMEOUT))
while (( SECONDS < deadline )); do
    status="$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$NEW_ID" 2>/dev/null || echo missing)"
    case "$status" in
        healthy) healthy=true; break ;;
        unhealthy|exited|dead|missing)
            log "replacement failed health ($status); keeping $OLD_NAME serving and removing the failed replica"
            docker rm -f "$NEW_ID" >/dev/null 2>&1 || true
            write_target "calibre-web-backend:8084"
            die "replacement did not become healthy"
            ;;
    esac
    sleep 2
done
if [[ "$healthy" != true ]]; then
    log "timed out waiting for $NEW_NAME; keeping $OLD_NAME serving and removing the timed-out replica"
    docker rm -f "$NEW_ID" >/dev/null 2>&1 || true
    write_target "calibre-web-backend:8084"
    die "replacement did not become healthy within ${HEALTH_TIMEOUT}s"
fi

log "switching gateway target to $NEW_NAME"
write_target "$NEW_NAME:8084"
sleep "$SWITCH_WAIT"

log "draining old backend $OLD_NAME (timeout ${DRAIN_SECONDS}s)"
if ! docker stop -t "$DRAIN_SECONDS" "$OLD_ID" >/dev/null; then
    die "old replica $OLD_NAME did not stop cleanly; new replica $NEW_NAME is serving and the old container was left in place"
fi
docker rm "$OLD_ID" >/dev/null
# With one backend left, the service name is the safe steady target again (compose up/down and crash restarts keep it
# resolvable without a stale container name in ./docker/gateway/backend-target).
write_target "calibre-web-backend:8084"
sleep 0.3
log "deployed: $NEW_NAME is serving; gateway target reset to calibre-web-backend:8084"
