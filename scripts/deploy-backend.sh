#!/usr/bin/env bash
# Rolling, zero-downtime deployment of the Rust backend.
#
# The public address (`calibre-web-automated:8084`) is a stable TCP gateway that nginx and Astro already use. The
# backend runs as the `calibre-web-backend` Compose service without a fixed container name. This script:
#   1. builds the backend image
#   2. rolls the `calibre-web-backend` replica with scripts/rollover.sh; the old one drains in-flight HTTP requests
#      on SIGTERM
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

if [[ "$BUILD" == true ]]; then
    printf '[deploy-backend] building the backend image\n'
    docker compose build calibre-web-backend
fi

export HEALTH_TIMEOUT DRAIN_SECONDS SWITCH_WAIT
exec "$ROOT/scripts/rollover.sh" calibre-web-automated calibre-web-backend 8084 backend-target
