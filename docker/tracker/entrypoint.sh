#!/bin/sh
# Closed BitTorrent tracker: it announces only the info hashes the backend lists in tracker-whitelist.txt
# (rewritten by taratsa_backend every time it builds a torrent). opentracker reads that file on start and on SIGHUP,
# so a small loop sends SIGHUP whenever the file changes.
set -eu
LIST=/torrents/tracker-whitelist.txt
mkdir -p /torrents
[ -f "$LIST" ] || : > "$LIST"
opentracker -f /etc/opentracker.conf &
pid=$!
trap 'kill "$pid" 2>/dev/null' TERM INT
last=$(stat -c %Y "$LIST")
while kill -0 "$pid" 2>/dev/null; do
  sleep 5
  now=$(stat -c %Y "$LIST" 2>/dev/null || echo 0)
  if [ "$now" != "$last" ]; then
    last=$now
    kill -HUP "$pid"
  fi
done
wait "$pid"
