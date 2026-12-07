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

chmod +x /usr/bin/kepubify 2>/dev/null || true

if [[ -f /etc/ImageMagick-6/policy.xml ]]; then
    sed -i 's%<policy domain="coder" rights="none" pattern="PDF" />%<policy domain="coder" rights="read|write" pattern="PDF" />%' /etc/ImageMagick-6/policy.xml || true
fi

mkdir -p /config/cache /config/ocr-cache/results
chown -R "$ABC_USER":"$ABC_USER" /config 2>/dev/null || true

# setpriv keeps the caller's HOME (/), so Calibre looked for /.config/calibre and warned on every run.
export HOME=/config
export CALIBRE_DBPATH=/config
export CACHE_DIRECTORY=/config/cache
export OCR_CACHE_DIR="${OCR_CACHE_DIR:-/config/ocr-cache/results}"
export STATIC_DIR="${STATIC_DIR:-/app/calibre-web/assets/static}"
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

chown -R "$ABC_USER":"$ABC_USER" /config 2>/dev/null || true

echo "[entrypoint] CACHE_DIRECTORY=$CACHE_DIRECTORY CALIBRE_DBPATH=$CALIBRE_DBPATH" >&2

exec setpriv --reuid="$PUID" --regid="$PGID" --clear-groups \
    /usr/local/bin/taratsa_backend
