#!/bin/bash
set -eu

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
ABC_USER="abc"

if ! getent group "$ABC_USER" >/dev/null 2>&1; then
    groupadd -g "$PGID" "$ABC_USER"
fi
if ! id "$ABC_USER" >/dev/null 2>&1; then
    useradd -u "$PUID" -g "$PGID" -d /config -s /sbin/nologin "$ABC_USER"
fi


# With the book folders on a pool, BOOKS_SENTINEL names a file that exists only on the added disk. Without it the pool or
# that disk is not mounted, and running would report books missing or write new ones to the wrong disk.
if [[ -n "${BOOKS_SENTINEL:-}" && ! -e "/calibre-books/$BOOKS_SENTINEL" ]]; then
    echo "[entrypoint] /calibre-books/$BOOKS_SENTINEL is missing (is the book pool mounted?)" >&2
    exit 1
fi
# Root can read every pool branch; the service user cannot if a parent of a branch is closed to it (mergerfs walks the
# branch path as the caller) and would then see only the added disk. metadata.db lives on the primary branch.
if [[ -n "${BOOKS_SENTINEL:-}" ]] && ! setpriv --reuid="$PUID" --regid="$PGID" --clear-groups test -r /calibre-books/metadata.db; then
    echo "[entrypoint] user $PUID cannot see /calibre-books/metadata.db (primary pool branch unreadable)" >&2
    exit 1
fi

mkdir -p /config/cache /config/ocr-cache/results
# Only what startup itself needs; the full pass runs in the background below (568,000 files took minutes on a busy disk,
# which failed the health check of a rolling deploy).
own_top() {
    chown "$ABC_USER":"$ABC_USER" /config /config/.[!.]* /config/* /config/ocr-cache/results 2>/dev/null || true
}
own_top

# setpriv keeps the caller's HOME (/), which the service user cannot write.
export HOME=/config
export CALIBRE_DBPATH=/config
export CACHE_DIRECTORY=/config/cache
export OCR_CACHE_DIR="${OCR_CACHE_DIR:-/config/ocr-cache/results}"
export ASSETS_DIR="${ASSETS_DIR:-/app/calibre-web/assets}"
export BOOK_SLUGS_PATH="${BOOK_SLUGS_PATH:-/app/calibre-web/book-slugs.json}"
export SENTIMENT_MODEL_ROOT="${SENTIMENT_MODEL_ROOT:-/app/calibre-web/assets/sentiment_model}"
export NER_MODEL_ROOT="${NER_MODEL_ROOT:-${SENTIMENT_MODEL_ROOT}/ner}"
export LISTEN="${LISTEN:-0.0.0.0:8084}"

if [[ ! -f /config/app.db ]]; then
    echo "[entrypoint] First time run, creating app.db..."
    setpriv --reuid="$PUID" --regid="$PGID" --clear-groups \
        /usr/local/bin/taratsa_backend init-db
    echo "[entrypoint] app.db initialised."
fi

own_top
# Repair files left by root (`docker compose exec` CLI runs) without delaying the server.
nice -n 19 chown -R "$ABC_USER":"$ABC_USER" /config 2>/dev/null &

echo "[entrypoint] CACHE_DIRECTORY=$CACHE_DIRECTORY CALIBRE_DBPATH=$CALIBRE_DBPATH" >&2

exec setpriv --reuid="$PUID" --regid="$PGID" --clear-groups \
    /usr/local/bin/taratsa_backend
