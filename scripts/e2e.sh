#!/usr/bin/env bash
# End-to-end test against a real Docker engine. Run from the repo root after `cargo build`.
set -euo pipefail

bin=${BIN:-target/debug}
export BERTH_URL=http://127.0.0.1:7070
BERTH_DATA=$(mktemp -d)
export BERTH_DATA
berth="$bin/berth"
app_url=http://127.0.0.1:18080

cleanup() {
  pkill -f "$bin/berthd" || true
  docker rm -f berth-web berth-broken >/dev/null 2>&1 || true
}
trap cleanup EXIT

say() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

wait_for() {
  local pattern=$1 seconds=$2 out
  for _ in $(seq 1 "$seconds"); do
    if out=$(curl -fsS --max-time 2 "$app_url" 2>/dev/null) && grep -q "$pattern" <<<"$out"; then
      return 0
    fi
    sleep 1
  done
  fail "$app_url did not answer with '$pattern' within ${seconds}s"
}

say "init"
"$berth" init --local

say "deploy"
"$berth" deploy web --image traefik/whoami --port 80 --host-port 18080 -e WHOAMI_NAME=first
wait_for "Name: first" 10

say "listed as running"
list=$("$berth" ls)
echo "$list"
grep -Eq '^web +running' <<<"$list" || fail "web is not running in berth ls"

say "logs"
logs=$("$berth" logs web)
echo "$logs"
grep -qi "starting up" <<<"$logs" || fail "logs do not show whoami starting"

say "same deploy again changes nothing"
again=$("$berth" deploy web --image traefik/whoami --port 80 --host-port 18080 -e WHOAMI_NAME=first)
echo "$again"
grep -q "nothing to change" <<<"$again" || fail "redeploy was not a no-op"

say "published on localhost only"
ports=$(docker port berth-web)
echo "$ports"
grep -q "^80/tcp -> 127.0.0.1:18080$" <<<"$ports" || fail "port is not bound to 127.0.0.1"

say "stop"
"$berth" stop web
if curl -fsS --max-time 2 "$app_url" >/dev/null 2>&1; then fail "web still answers after stop"; fi

say "start and restart"
"$berth" start web
wait_for "Name: first" 10
"$berth" restart web
wait_for "Name: first" 10

say "changed env replaces the container"
"$berth" deploy web --image traefik/whoami --port 80 --host-port 18080 -e WHOAMI_NAME=second
wait_for "Name: second" 10
count=$(docker ps -aq --filter label=berth.app=web | wc -l)
[ "$count" -eq 1 ] || fail "expected one container for web, found $count"

say "reconciler brings back a removed container"
docker rm -f berth-web >/dev/null
wait_for "Name: second" 40

say "missing image fails the deploy"
if "$berth" deploy broken --image berth-e2e/does-not-exist:1; then fail "deploy of a missing image succeeded"; fi
"$berth" rm broken

say "rm removes everything"
"$berth" rm web
left=$(docker ps -aq --filter label=berth.managed=true)
[ -z "$left" ] || fail "containers left behind: $left"
"$berth" ls

say "ok"
