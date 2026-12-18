#!/usr/bin/with-contenv bash
# s6 service: every 10 s write Transmission's own `torrent-get` reply to /config/state.json (atomically). The backend
# reads that file from the shared mount, because the host firewall drops container-to-host traffic and the seeder has
# to stay on the host network (see docker-compose.yml).
RPC=http://127.0.0.1:9091/transmission/rpc
BODY='{"method":"torrent-get","arguments":{"fields":["hashString","status","percentDone","peersConnected","uploadedEver","errorString"]}}'
while true; do
  sid=$(curl -s -m 5 -D - -o /dev/null "$RPC" | awk -F': ' 'tolower($1)=="x-transmission-session-id"{print $2}' | tr -d '\r')
  if [ -n "$sid" ] && curl -s -m 10 -H "X-Transmission-Session-Id: $sid" -d "$BODY" "$RPC" > /config/state.json.tmp; then
    chmod 644 /config/state.json.tmp
    mv /config/state.json.tmp /config/state.json
  fi
  sleep 10
done
