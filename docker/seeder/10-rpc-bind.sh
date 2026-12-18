#!/usr/bin/with-contenv bash
# The seeder runs on the host network, so its RPC port would be on every interface. Bind it to loopback: nothing
# outside this container's host reaches it, and the dashboard reads the state file below instead of calling it.
set -eu
[ -f /config/settings.json ] || cp /defaults/settings.json /config/settings.json
jq '.["rpc-bind-address"] = "127.0.0.1"' /config/settings.json > /config/settings.json.new
cat /config/settings.json.new > /config/settings.json
rm -f /config/settings.json.new
