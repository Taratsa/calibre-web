#!/usr/bin/env bash
# Off-host backup of the Pustaka library and databases, with a fixity gate in front.
#
# Why it exists: the library (library/, ~270 GB) and both SQLite databases live on ONE disk. NDSA Levels, Storage
# level 1 asks for two complete copies in separate locations. This script makes the second one and records which
# checksums the copy is VERIFIED to hold (data/backup/confirmed.sha256, shown on /admin/fixity). The PDF "replace" button
# does NOT depend on it, but since 2026-12-17 a PDF "replace" DELETES the original, so until a destination is
# configured and `status` shows a confirmed backup, a replaced PDF cannot be restored from anywhere.
#
# It never writes to library/ and never runs as part of the web process. Needs ONE of: restic, or rclone.
#
#   BACKUP_TOOL=restic  RESTIC_REPOSITORY=sftp:user@host:/srv/pustaka  RESTIC_PASSWORD_FILE=~/.config/pustaka/restic-pw
#   BACKUP_TOOL=rclone  RCLONE_DEST=remote:pustaka-backup           (a plain mirror; rclone check verifies it)
#
# Usage: scripts/backup.sh [run|status|restore-test]
#   run           fixity pass, back up databases + library + manifest, verify, record confirmed hashes
#   status        show the age of the last confirmed backup
#   restore-test  restore ~50 random files into a temp dir and compare checksums (does not touch library/)
#
# Config: ~/.config/pustaka/backup.env (sourced if present); everything has a default except the destination.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
[ -f "${HOME}/.config/pustaka/backup.env" ] && . "${HOME}/.config/pustaka/backup.env"

LIBRARY="${LIBRARY:-$ROOT/library}"   # holds metadata.db
# Book folders; BOOKS_DIR in .env when "separate book files" is on. A missing directory must fail, not mirror nothing.
BOOKS="${BOOKS:-$(sed -n 's/^BOOKS_DIR=//p' "$ROOT/.env" 2>/dev/null)}"
BOOKS="${BOOKS:-$LIBRARY}"
SENTINEL="$(sed -n 's/^BOOKS_SENTINEL=//p' "$ROOT/.env" 2>/dev/null)"
if [ -n "$SENTINEL" ] && [ ! -e "$BOOKS/$SENTINEL" ]; then
    echo "$BOOKS/$SENTINEL is missing (is the book pool mounted?)" >&2
    exit 1
fi
[ -d "$BOOKS" ] || { echo "book folders missing: $BOOKS" >&2; exit 1; }
DATA="${DATA:-$ROOT/data}"
BACKEND_SERVICE="${BACKEND_SERVICE:-calibre-web-backend}"
# Optional override; normally resolved from the Compose service so a rolling deploy does not leave this pointing at
# the stable gateway container instead of the Rust backend.
CONTAINER="${CONTAINER:-}"
BACKUP_TOOL="${BACKUP_TOOL:-}"
# data/ belongs to the container's user, not necessarily the one running this script, so the confirmed list and the
# timestamps are written THROUGH the container (/config/backup == data/backup, where the backend's gate reads them).
CONFIRMED_DIR="/config/backup"
STAGE="${STAGE:-${TMPDIR:-/var/tmp}/pustaka-backup-stage}"
FIXITY_LIMIT="${FIXITY_LIMIT:-3000}"   # files re-read per run; new files are always read first
# Originals kept by PDF replacement (and copy-only compressions): the only copy of the pre-compression bytes.
KEPT_ORIGINALS="${KEPT_ORIGINALS:-$DATA/processed_books/pdf_compression}"
KEPT=(); [ -d "$KEPT_ORIGINALS" ] && KEPT=("$KEPT_ORIGINALS")
LOG() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*"; }

backend_container() {
  if [ -n "$CONTAINER" ]; then echo "$CONTAINER"; return; fi
  local name
  name="$(docker ps --filter "label=com.docker.compose.service=$BACKEND_SERVICE" --filter status=running --format '{{.Names}}' | head -n1)"
  [ -n "$name" ] || { echo "no running $BACKEND_SERVICE container" >&2; return 1; }
  echo "$name"
}
backend() { docker exec "$(backend_container)" /usr/local/bin/taratsa_backend "$@"; }
in_container() { docker exec -i "$(backend_container)" sh -c "$1"; }

need() { command -v "$1" >/dev/null 2>&1 || { echo "missing tool: $1" >&2; exit 2; }; }

check_config() {
  case "$BACKUP_TOOL" in
    restic) need restic; : "${RESTIC_REPOSITORY:?set RESTIC_REPOSITORY}" ;;
    rclone) need rclone; : "${RCLONE_DEST:?set RCLONE_DEST}" ;;
    *) echo "set BACKUP_TOOL=restic|rclone in ~/.config/pustaka/backup.env (see the header of this script)" >&2; exit 2 ;;
  esac
}

# A consistent copy of a SQLite file even while the app writes (WAL aware). Run in the container: it has no sqlite3 CLI
# on the host, and `VACUUM INTO` via the backend would be new code, so use the sqlite3 binary if present, else cp of the
# trio taken under the app's own busy-timeout.
snapshot_db() { # <src> <dst>
  local src="$1" dst="$2"
  if command -v sqlite3 >/dev/null 2>&1; then
    sqlite3 "$src" ".backup '$dst'"
  else
    cp -- "$src" "$dst"
    [ -f "$src-wal" ] && cp -- "$src-wal" "$dst-wal"
    [ -f "$src-shm" ] && cp -- "$src-shm" "$dst-shm" || true
  fi
}

stage() {
  rm -rf "$STAGE"; mkdir -p "$STAGE/db"
  snapshot_db "$LIBRARY/metadata.db" "$STAGE/db/metadata.db"
  snapshot_db "$DATA/app.db" "$STAGE/db/app.db"
  [ -f "$DATA/.key" ] && cp -- "$DATA/.key" "$STAGE/db/.key"   # seals the SMTP password and 2FA secrets
  [ -d "$DATA/clippings" ] && cp -a -- "$DATA/clippings" "$STAGE/clippings"
  backend fixity-manifest > "$STAGE/manifest.sha256"
  LOG "staged databases, key, clippings and a manifest of $(wc -l < "$STAGE/manifest.sha256") files"
}

run_restic() {
  # metadata.db is backed up from the consistent snapshot in $STAGE, not live
  restic backup --tag pustaka --one-file-system --exclude "$BOOKS/metadata.db*" "$BOOKS" "$STAGE" "${KEPT[@]}"
  restic check --read-data-subset=2%      # re-reads a slice of the repository every run
  restic forget --tag pustaka --keep-daily 7 --keep-weekly 8 --keep-monthly 12 --prune
}

run_rclone() {
  rclone sync "$BOOKS" "$RCLONE_DEST/library" --checksum --fast-list --transfers 4 --exclude 'metadata.db*'
  rclone sync "$STAGE" "$RCLONE_DEST/stage" --checksum
  [ -d "$KEPT_ORIGINALS" ] && rclone sync "$KEPT_ORIGINALS" "$RCLONE_DEST/pdf_compression" --checksum
  # `check` compares hashes on both sides; a destination without hashes (e.g. plain sftp) falls back to size and can
  # not prove the bytes, so --download re-reads them.
  rclone check "$BOOKS" "$RCLONE_DEST/library" --one-way --exclude 'metadata.db*' ${RCLONE_CHECK_FLAGS:---download}
}

confirm() {
  # Only now, after the copy verified, do the manifest's hashes count as held elsewhere. Written atomically.
  in_container "mkdir -p $CONFIRMED_DIR && cat > $CONFIRMED_DIR/confirmed.tmp && mv $CONFIRMED_DIR/confirmed.tmp $CONFIRMED_DIR/confirmed.sha256" < "$STAGE/manifest.sha256"
  date -u +%FT%TZ | in_container "cat > $CONFIRMED_DIR/last-ok"
  LOG "confirmed $(wc -l < "$STAGE/manifest.sha256") checksums as held off-host"
}

cmd_run() {
  check_config
  # 1. The library must be intact BEFORE it is copied, or bit rot is faithfully backed up. Exit 1 = corrupt, changed or
  #    lost since a baseline (a mirror would propagate the deletion). Never-recorded absent files do not block.
  if ! backend fixity all "$FIXITY_LIMIT"; then
    LOG "fixity found corrupt, changed or lost files: NOT backing up. Review /admin/fixity first."
    LOG "(catalogue files that never had a checksum and are absent only warn; see docs/BACKLOG.md)"
    exit 1
  fi
  stage
  case "$BACKUP_TOOL" in restic) run_restic ;; rclone) run_rclone ;; esac
  confirm
}

cmd_status() {
  local last now age count
  if last="$(in_container "cat $CONFIRMED_DIR/last-ok" 2>/dev/null)" && [ -n "$last" ]; then
    now=$(date +%s); age=$(( now - $(date -d "$last" +%s) ))
    count="$(in_container "wc -l < $CONFIRMED_DIR/confirmed.sha256")"
    LOG "last verified off-host backup: $last ($(( age / 3600 )) h ago), $count checksums"
    [ "$age" -gt $(( ${MAX_AGE_HOURS:-48} * 3600 )) ] && { LOG "STALE (over ${MAX_AGE_HOURS:-48} h)"; exit 1; }
  else
    LOG "no verified off-host backup has been recorded"; exit 1
  fi
}

# Restore a random sample into a temp dir and verify against the manifest: a backup nobody has restored is a hope.
cmd_restore_test() {
  check_config
  local work sample="${SAMPLE:-50}"
  work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
  mkdir -p "$work/library"
  backend fixity-manifest | shuf -n "$sample" > "$work/sample.sha256"
  case "$BACKUP_TOOL" in
    restic)
      while read -r _ path; do
        restic restore latest --tag pustaka --target "$work/r" --include "$BOOKS/$path" >/dev/null
      done < "$work/sample.sha256"
      (cd "$work/r$BOOKS" && sha256sum -c --quiet "$work/sample.sha256") ;;
    rclone)
      while read -r _ path; do
        mkdir -p "$work/library/$(dirname "$path")"
        rclone copyto "$RCLONE_DEST/library/$path" "$work/library/$path"
      done < "$work/sample.sha256"
      (cd "$work/library" && sha256sum -c --quiet "$work/sample.sha256") ;;
  esac
  LOG "restore test passed for $sample random files"
  date -u +%FT%TZ | in_container "cat > $CONFIRMED_DIR/last-restore-test"
}

case "${1:-run}" in
  run) cmd_run ;;
  status) cmd_status ;;
  restore-test) cmd_restore_test ;;
  *) echo "usage: $0 [run|status|restore-test]" >&2; exit 2 ;;
esac
