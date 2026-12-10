#!/bin/sh
# A Spring Boot-style API: a startup banner, then a request log.
log() { printf '%s \033[32m[INFO ]\033[0m %s\n' "$(date '+%H:%M:%S.000')" "$1"; }
log "Starting StartApplication using Java 21"
log "HikariPool-1 - Starting..."
sleep 1
log "HikariPool-1 - Start completed."
log "Tomcat started on port 9099 (http) with context path '/api'"
log "Started StartApplication in 1.8 seconds"
i=0
while true; do
  i=$((i + 1))
  log "GET /api/users/$i 200 ($((i % 7 + 3))ms)"
  if [ $((i % 9)) = 0 ]; then
    printf '%s \033[33m[WARN ]\033[0m slow query on pub_resource (%sms)\n' "$(date '+%H:%M:%S.000')" $((i * 40))
  fi
  sleep 0.8
done
