#!/bin/bash
# Reseed the Astro frontend data from the live Calibre DBs and recreate the
# running container so the new catalog data is actually served.
#
# Caddy serves the Astro SSR container (pustaka-astro). It reads src/data
# through a read-only bind mount (docker-compose.yml), so a data-only reseed
# needs the seed and a restart, not an image build; the image holds only code.
# Step 2 still runs `docker compose build`: with src/data excluded from the
# build context it is a cache hit unless frontend CODE changed.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CALIBRE_DB="$SCRIPT_DIR/library/metadata.db"
APP_DB="$SCRIPT_DIR/data/app.db"
SERVICE="astro-frontend"

# The seed runs on Bun (`bun:sqlite`). Prefer the user's Bun install, then fall
# back to ~/.bun/bin, and refuse an older one instead of seeding with it.
BUN_MIN="1.3.0"
bun_version() { bun --version 2>/dev/null || true; }
BUN_HAVE="$(bun_version)"
if [ -z "$BUN_HAVE" ] || [ "$(printf '%s\n%s\n' "$BUN_MIN" "$BUN_HAVE" | sort -V | head -n1)" != "$BUN_MIN" ]; then
    BUN_HOME="$HOME/.bun/bin"
    [ -x "$BUN_HOME/bun" ] && export PATH="$BUN_HOME:$PATH" && BUN_HAVE="$(bun_version)"
fi
if [ -z "$BUN_HAVE" ] || [ "$(printf '%s\n%s\n' "$BUN_MIN" "$BUN_HAVE" | sort -V | head -n1)" != "$BUN_MIN" ]; then
    echo "Bun $BUN_MIN or newer is required (found: ${BUN_HAVE:-none}); install it from https://bun.sh or run 'bun upgrade'." >&2
    exit 1
fi

# Same value Compose mounts; unset means the book folders sit beside metadata.db.
LIBRARY_BOOKS_DIR="${LIBRARY_BOOKS_DIR:-$(sed -n 's/^BOOKS_DIR=//p' "$SCRIPT_DIR/.env" 2>/dev/null)}"
if [ -n "$LIBRARY_BOOKS_DIR" ] && [ ! -d "$LIBRARY_BOOKS_DIR" ]; then
    echo "BOOKS_DIR $LIBRARY_BOOKS_DIR is missing (volume not mounted?)" >&2
    exit 1
fi

SENTINEL="$(sed -n 's/^BOOKS_SENTINEL=//p' "$SCRIPT_DIR/.env" 2>/dev/null)"
if [ -n "$SENTINEL" ] && [ ! -e "${LIBRARY_BOOKS_DIR:-$SCRIPT_DIR/library}/$SENTINEL" ]; then
    echo "${LIBRARY_BOOKS_DIR:-$SCRIPT_DIR/library}/$SENTINEL is missing (is the book pool mounted?)" >&2
    exit 1
fi
echo "=== 1/3 Seeding frontend data from live DBs ==="
cd "$SCRIPT_DIR/frontend"
CALIBRE_DB_PATH="$CALIBRE_DB" APP_DB_PATH="$APP_DB" OCR_CACHE_DIR="$SCRIPT_DIR/data/ocr-cache/results" \
    CLIPPINGS_DIR="$SCRIPT_DIR/data/clippings" \
    LIBRARY_BOOKS_DIR="$LIBRARY_BOOKS_DIR" \
    bun scripts/seed.ts "$CALIBRE_DB"

echo "=== 2/3 Building frontend image (code only; cached when unchanged) ==="
cd "$SCRIPT_DIR"
docker compose build "$SERVICE"

echo "=== 3/3 Replacing the running replica ==="
# Astro cannot drain on SIGTERM: give the old replica 30 s to finish its requests after the switch.
if [ "$(docker inspect -f '{{.State.Running}}' pustaka-astro 2>/dev/null || true)" = "true" ]; then
    SWITCH_WAIT=30 "$SCRIPT_DIR/scripts/rollover.sh" pustaka-astro "$SERVICE" 4321 astro-target
else
    docker compose up -d astro-gateway
fi

echo "=== Frontend rebuilt and replaced ==="
docker compose ps "$SERVICE" astro-gateway --format '{{.Name}} {{.Status}}'
