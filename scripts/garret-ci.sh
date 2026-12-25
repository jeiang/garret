#!/usr/bin/env bash
# Pushes to garret what a CI job builds, while it builds.
#
#   garret-ci start    from here on, push every path the Nix store gains
#   garret-ci finish   stop that, push what it has not, then push the closures
#                      of the store paths in $RUNNER_TEMP/garret-outputs, if
#                      the job wrote that file
set -euo pipefail

config=$RUNNER_TEMP/garret.toml
cursor=$RUNNER_TEMP/garret-cursor
log=$RUNNER_TEMP/garret-watch.log
pidfile=$RUNNER_TEMP/garret-watch.pid
outputs=$RUNNER_TEMP/garret-outputs

case ${1:-} in
start)
  cat >"$config" <<EOF
endpoint = "${GARRET_ENDPOINT:?}"
public_keys = ["${GARRET_PUBLIC_KEY:?}"]

[oidc]
audience = "${GARRET_AUDIENCE:?}"

[watch]
poll_interval_secs = 2
EOF
  nohup garret --config "$config" watch-store --cursor "$cursor" >"$log" 2>&1 &
  echo $! >"$pidfile"
  # The cursor appears once the watcher has authenticated.
  for _ in $(seq 30); do
    [ -s "$cursor" ] && exit 0
    sleep 1
  done
  cat "$log" >&2
  exit 1
  ;;
finish)
  if [ -s "$pidfile" ]; then
    pid=$(cat "$pidfile")
    kill "$pid" 2>/dev/null || true
    # It exits once its uploads in flight finish; the drain takes over its cursor.
    for _ in $(seq 120); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 1
    done
    kill -KILL "$pid" 2>/dev/null || true
    tail -n 100 "$log"
  fi
  status=0
  garret --config "$config" watch-store --cursor "$cursor" --drain || status=$?
  # The watcher skips what the cache already signed; pushing the outputs marks
  # their whole closures as in use, so eviction keeps them.
  if [ -s "$outputs" ]; then
    garret --config "$config" push <"$outputs" || status=$?
  fi
  exit "$status"
  ;;
*)
  echo "usage: garret-ci start|finish" >&2
  exit 64
  ;;
esac
