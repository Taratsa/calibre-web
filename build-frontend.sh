#!/bin/bash
# Reseed the Astro frontend data from the live Calibre DBs, rebuild the
# frontend Docker image (which bakes in src/data), and recreate the running
# container so the new catalog data is actually served.
#
# Replaces the old rebuild-watcher flow: seeding to frontend/dist/ is dead —
# Caddy serves the Astro SSR container (pustaka-astro), which reads src/data
# baked into the image at build time. This script is the single manual entry
# point for a full frontend refresh.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CALIBRE_DB="$SCRIPT_DIR/library/metadata.db"
APP_DB="$SCRIPT_DIR/data/app.db"
SERVICE="astro-frontend"

# The seed needs the Node the repo pins (.nvmrc, Node 26 LTS). Fall back to that
# nvm install when PATH has none or an older one, and refuse anything older than
# the pin instead of seeding with it.
NODE_WANT="$(tr -d 'v \n' <"$SCRIPT_DIR/.nvmrc")"
node_version() { node --version 2>/dev/null | tr -d v || true; }
NODE_HAVE="$(node_version)"
if [ -n "$NODE_WANT" ] && { [ -z "$NODE_HAVE" ] || [ "$(printf '%s\n%s\n' "$NODE_WANT" "$NODE_HAVE" | sort -V | head -n1)" != "$NODE_WANT" ]; }; then
    NODE_NVM="$HOME/.nvm/versions/node/v$NODE_WANT/bin"
    [ -x "$NODE_NVM/node" ] && export PATH="$NODE_NVM:$PATH" && NODE_HAVE="$(node_version)"
fi
if [ -z "$NODE_HAVE" ] || [ "$(printf '%s\n%s\n' "$NODE_WANT" "$NODE_HAVE" | sort -V | head -n1)" != "$NODE_WANT" ]; then
    echo "Node $NODE_WANT or newer is required (found: ${NODE_HAVE:-none}); run 'nvm install' in the repo." >&2
    exit 1
fi

echo "=== 1/3 Seeding frontend data from live DBs ==="
cd "$SCRIPT_DIR/frontend"
CALIBRE_DB_PATH="$CALIBRE_DB" APP_DB_PATH="$APP_DB" OCR_CACHE_DIR="$SCRIPT_DIR/data/ocr-cache/results" \
    CLIPPINGS_DIR="$SCRIPT_DIR/data/clippings" \
    node scripts/seed.mjs "$CALIBRE_DB"

echo "=== 2/3 Rebuilding frontend image (bakes src/data) ==="
cd "$SCRIPT_DIR"
docker compose build "$SERVICE"

echo "=== 3/3 Recreating running container ==="
docker compose up -d --force-recreate --no-deps "$SERVICE"

echo "=== Frontend rebuilt and recreated ==="
docker compose ps "$SERVICE" --format '{{.Name}} {{.Status}}'
