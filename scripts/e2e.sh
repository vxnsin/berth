#!/usr/bin/env bash
# End-to-end test against a real Docker engine. Run from the repo root after `cargo build`.
set -euo pipefail

bin=${BIN:-target/debug}
export BERTH_URL=http://127.0.0.1:7070
BERTH_DATA=$(mktemp -d)
export BERTH_DATA
export BERTH_CONFIG="$BERTH_DATA/cli.json"
export BERTH_PASSWORD=e2e-harbor-password
berth="$bin/berth"
app_url=http://127.0.0.1:18080

cleanup() {
  pkill -f "$bin/berthd" || true
  docker rm -f berth-web berth-broken berth-hello-web berth-hello-api >/dev/null 2>&1 || true
  docker volume rm berth-hello_data >/dev/null 2>&1 || true
  docker network rm berth-hello >/dev/null 2>&1 || true
  docker rm -f berth-fromcompose-web >/dev/null 2>&1 || true
  docker network rm berth-fromcompose >/dev/null 2>&1 || true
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

say "init creates the owner"
"$berth" init --local --email owner@e2e.test
"$berth" whoami | grep -q "owner" || fail "init did not sign in as owner"

say "nothing works without signing in"
if BERTH_TOKEN= BERTH_CONFIG="$BERTH_DATA/none.json" "$berth" ls 2>/dev/null; then fail "ls worked without a token"; fi
code=$(curl -s -o /dev/null -w '%{http_code}' "$BERTH_URL/api/apps")
[ "$code" = 401 ] || fail "GET /api/apps without a token answered $code"

say "read-only token cannot deploy"
read_token=$("$berth" tokens create e2e-read --scope read --expires 1d | head -n1 | tr -d ' ')
BERTH_TOKEN=$read_token "$berth" ls >/dev/null || fail "read token cannot list apps"
if BERTH_TOKEN=$read_token "$berth" deploy nope --image traefik/whoami 2>/dev/null; then fail "read token deployed"; fi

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

say "audit log has the deploys"
audit=$("$berth" audit --action app)
echo "$audit"
grep -q "app.deploy" <<<"$audit" || fail "no app.deploy in the audit log"
grep -q "app.delete" <<<"$audit" || fail "no app.delete in the audit log"

say "berth.yml: validate catches mistakes"
"$berth" validate examples/hello
printf 'schema: 1\nname: bad\nservices:\n  web:\n    image: nginx\n    prot: 80\n' >"$BERTH_DATA/bad.yml"
if out=$("$berth" validate -f "$BERTH_DATA/bad.yml" 2>&1); then fail "validate accepted an unknown field"; fi
echo "$out"
grep -q "bad.yml:6:5: .*unknown field \`prot\`" <<<"$out" || fail "validate did not point at line 6"

say "berth up needs the secret first"
if out=$("$berth" up examples/hello 2>&1); then fail "up worked without the TOKEN secret"; fi
grep -q "berth secrets set hello TOKEN" <<<"$out" || fail "up did not name the missing secret"
printf 'first-token' | "$berth" secrets set hello TOKEN
"$berth" secrets hello | grep -q TOKEN || fail "secret not listed"

say "berth up builds and deploys"
"$berth" up examples/hello
hello_url=$("$berth" ls | awk '$1 == "hello-web" { print $NF }')
[[ $hello_url == http://* ]] || fail "hello-web has no address"
curl -fsS "$hello_url" | grep -q "Hello from berth" || fail "hello-web does not serve the greeting"

say "services reach each other by name, internal ones publish nothing"
docker exec berth-hello-web wget -qO- http://api | grep -q "Name: api" || fail "web cannot reach api by name"
[ -z "$(docker port berth-hello-api)" ] || fail "internal api publishes a port"

say "secret and limits reach the container"
[ "$(docker exec berth-hello-web printenv TOKEN)" = first-token ] || fail "TOKEN is not in the container"
[ "$(docker inspect -f '{{.HostConfig.Memory}}' berth-hello-web)" = 67108864 ] || fail "memory limit not set"

say "up again changes nothing"
before=$(docker inspect -f '{{.Id}}' berth-hello-web)
"$berth" up examples/hello
[ "$(docker inspect -f '{{.Id}}' berth-hello-web)" = "$before" ] || fail "unchanged up replaced the container"

say "a new secret value replaces the container and keeps the volume"
docker exec berth-hello-web sh -c 'echo kept > /data/note'
printf 'second-token' | "$berth" secrets set hello TOKEN
"$berth" up examples/hello
[ "$(docker inspect -f '{{.Id}}' berth-hello-web)" != "$before" ] || fail "new secret did not replace the container"
[ "$(docker exec berth-hello-web printenv TOKEN)" = second-token ] || fail "TOKEN was not updated"
[ "$(docker exec berth-hello-web cat /data/note)" = kept ] || fail "the volume lost its data"

say "project apps are changed through berth.yml"
if "$berth" rm hello-web 2>/dev/null; then fail "rm removed a project app"; fi

say "down --volumes removes everything"
"$berth" down hello --volumes
[ -z "$(docker ps -aq --filter label=berth.managed=true)" ] || fail "containers left after down"
if docker volume inspect berth-hello_data >/dev/null 2>&1; then fail "volume left after down --volumes"; fi
if docker network inspect berth-hello >/dev/null 2>&1; then fail "network left after down"; fi

say "berth up reads a compose.yml when there is no berth.yml"
cmp="$BERTH_DATA/fromcompose"
mkdir -p "$cmp"
cat >"$cmp/compose.yml" <<'YML'
services:
  web:
    image: traefik/whoami
    ports: ["18090:80"]
    environment:
      WHOAMI_NAME: composed
    restart: unless-stopped
    privileged: true
YML
out=$("$berth" up "$cmp")
echo "$out"
grep -q "using compose.yml" <<<"$out" || fail "up did not say it used compose.yml"
grep -q "left out 'privileged'" <<<"$out" || fail "up did not name the left-out key"
curl -fsS http://127.0.0.1:18090 | grep -q "Name: composed" || fail "the compose service does not answer"

say "export prints the project as berth.yml, and new writes one"
"$berth" export fromcompose | grep -q "WHOAMI_NAME: composed" || fail "export lacks the env"
"$berth" new "$cmp" --name fromcompose
"$berth" validate "$cmp" || fail "berth new wrote an invalid berth.yml"
if "$berth" new "$cmp" --name fromcompose 2>/dev/null; then fail "new overwrote berth.yml without --force"; fi
"$berth" down fromcompose

say "ok"
