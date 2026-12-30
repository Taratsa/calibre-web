#!/usr/bin/env bash
# Replace the single replica of a Compose service without dropping requests.
#
# The service sits behind a `taratsa_backend gateway` container, which owns the stable address clients use. This
# script pins the gateway to the running replica, starts a second one, waits until it is healthy, points the gateway
# at it, waits SWITCH_WAIT seconds, then stops the old replica (DRAIN_SECONDS stop timeout). Established connections
# stay on the old replica until it stops.
#
# Usage: scripts/rollover.sh <gateway container> <service> <port> <target file name under docker/gateway>
#
# Environment:
#   HEALTH_TIMEOUT  seconds to wait for the replacement to become healthy (default 180)
#   SWITCH_WAIT     seconds between switching and stopping the old replica (default 1); give a server that cannot
#                   drain on SIGTERM enough time here to finish its requests
#   DRAIN_SECONDS   Docker stop timeout for the old replica (default 300)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

[[ $# -eq 4 ]] || { echo "usage: $0 <gateway> <service> <port> <target file>" >&2; exit 2; }
GATEWAY="$1" SERVICE="$2" PORT="$3" TARGET_FILE="$ROOT/docker/gateway/$4"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-180}"
SWITCH_WAIT="${SWITCH_WAIT:-1}"
DRAIN_SECONDS="${DRAIN_SECONDS:-300}"

log() { printf '[rollover %s] %s\n' "$SERVICE" "$*"; }
die() { printf '[rollover %s] error: %s\n' "$SERVICE" "$*" >&2; exit 1; }

[[ "$(docker inspect -f '{{.State.Running}}' "$GATEWAY" 2>/dev/null || true)" == "true" ]] \
    || die "$GATEWAY is not running; start the stack with: docker compose up -d"
docker inspect -f '{{json .Config.Entrypoint}}' "$GATEWAY" | grep -q '"gateway"' \
    || die "$GATEWAY is not a gateway; recreate it with: docker compose up -d"

PROJECT="$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' "$GATEWAY")"
compose() { docker compose -p "$PROJECT" "$@"; }

list_replicas() {
    docker ps \
        --filter "label=com.docker.compose.project=$PROJECT" \
        --filter "label=com.docker.compose.service=$SERVICE" \
        --filter status=running \
        --format '{{.ID}} {{.Names}}'
}

write_target() {
    printf '%s\n' "$1" > "$TARGET_FILE.tmp"
    mv "$TARGET_FILE.tmp" "$TARGET_FILE"
}

# Two rollovers of one service at once would each see the other's replica.
exec 9>>"$TARGET_FILE.lock"
flock -w 600 9 || die "another rollover of $SERVICE is still running"

mapfile -t BEFORE < <(list_replicas)
if [[ "${#BEFORE[@]}" -eq 0 ]]; then
    log "no replica running; starting one"
    write_target "$SERVICE:$PORT"
    compose up -d --no-deps "$SERVICE"
    exit 0
fi
[[ "${#BEFORE[@]}" -eq 1 ]] || die "expected one running replica, found ${#BEFORE[@]}; remove the extra ones first"
OLD_ID="${BEFORE[0]%% *}"
OLD_NAME="${BEFORE[0]#* }"

# Pin to the running replica before scaling: the service DNS name would otherwise return both.
write_target "$OLD_NAME:$PORT"
sleep 1

log "starting a replacement for $OLD_NAME"
compose up -d --no-deps --no-recreate --scale "$SERVICE=2" "$SERVICE" >/dev/null

NEW_ID="" NEW_NAME=""
while read -r id name; do
    [[ "$id" != "$OLD_ID" ]] && NEW_ID="$id" NEW_NAME="$name"
done < <(list_replicas)
[[ -n "$NEW_ID" ]] || die "Compose did not create a replacement"

abandon() {
    log "keeping $OLD_NAME serving and removing $NEW_NAME"
    docker logs --tail 20 "$NEW_ID" >&2 || true
    docker rm -f "$NEW_ID" >/dev/null 2>&1 || true
    write_target "$SERVICE:$PORT"
    die "$1"
}

deadline=$((SECONDS + HEALTH_TIMEOUT))
while :; do
    status="$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}{{.State.Status}}{{end}}' "$NEW_ID" 2>/dev/null || echo missing)"
    case "$status" in
        healthy) break ;;
        unhealthy | exited | dead | missing) abandon "replacement failed its health check ($status)" ;;
    esac
    ((SECONDS < deadline)) || abandon "replacement did not become healthy within ${HEALTH_TIMEOUT}s"
    sleep 2
done

log "switching to $NEW_NAME"
write_target "$NEW_NAME:$PORT"
sleep "$SWITCH_WAIT"

log "stopping $OLD_NAME"
docker stop -t "$DRAIN_SECONDS" "$OLD_ID" >/dev/null || die "$OLD_NAME did not stop; $NEW_NAME is serving"
docker rm "$OLD_ID" >/dev/null
# With one replica left, the service name is again the safe steady target (compose up, crash restarts).
write_target "$SERVICE:$PORT"
log "done: $NEW_NAME is serving"
