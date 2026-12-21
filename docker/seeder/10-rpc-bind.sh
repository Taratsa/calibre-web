#!/usr/bin/with-contenv bash
# The seeder runs on the host network, so its RPC port would be on every interface. Bind it to loopback: nothing
# outside this container's host reaches it, and the dashboard reads the state file below instead of calling it.
set -eu
[ -f /config/settings.json ] || cp /defaults/settings.json /config/settings.json
# Upload cap in KB/s (TORRENT_UPLOAD_LIMIT_KBPS, 0 = unlimited); Transmission only rereads settings.json at start.
LIMIT="${TORRENT_UPLOAD_LIMIT_KBPS:-0}"
jq --argjson up "$LIMIT" '.["rpc-bind-address"] = "127.0.0.1" | .["speed-limit-up"] = $up | .["speed-limit-up-enabled"] = ($up > 0)' /config/settings.json > /config/settings.json.new
cat /config/settings.json.new > /config/settings.json
rm -f /config/settings.json.new
