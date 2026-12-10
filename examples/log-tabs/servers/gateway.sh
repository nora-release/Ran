#!/bin/sh
# A Node-style gateway in front of the api and worker.
echo "gateway listening on http://127.0.0.1:3000"
i=0
while true; do
  i=$((i + 1))
  echo "[gateway] → /api/users/$i proxied to :9099"
  sleep 1.1
done
