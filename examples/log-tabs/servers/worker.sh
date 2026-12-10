#!/bin/sh
# A Python-style job worker, with a failing job now and then on stderr.
echo "INFO:     Started server process [$$]"
echo "INFO:     Application startup complete."
i=0
while true; do
  i=$((i + 1))
  echo "INFO:     job #$i picked up: resize-image"
  if [ $((i % 6)) = 0 ]; then
    printf '\033[31mERROR\033[0m:    job #%s failed: timeout after 30s\n' "$i" >&2
  fi
  sleep 1.3
done
