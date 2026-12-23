#!/usr/bin/env bash
# End-to-end test against a real Docker engine. Run from the repo root after `cargo build`.
set -euo pipefail

bin=${BIN:-target/debug}
export BERTH_URL=http://127.0.0.1:7070
BERTH_DATA=$(mktemp -d)
export BERTH_DATA
export BERTH_CONFIG="$BERTH_DATA/cli.json"
export BERTH_PASSWORD=e2e-harbor-password
edge=127.0.0.1:18100
export BERTH_EDGE=$edge
export BERTH_PORT_CHECK=http://127.0.0.1:18191
export BERTH_IP_SERVICE=http://127.0.0.1:18191/ip
berth="$bin/berth"
app_url=http://127.0.0.1:18080

# Pebble is Let's Encrypt's test CA. It must resolve the test domain, so this needs /etc/hosts.
secure=secure.e2e.test
if [ -n "${CI:-}" ]; then
  echo "127.0.0.1 $secure" | sudo tee -a /etc/hosts >/dev/null
  pebble=ghcr.io/letsencrypt/pebble:2.10.3
  docker create --name e2e-pebble-files "$pebble" >/dev/null
  docker cp e2e-pebble-files:/test "$BERTH_DATA/pebble" >/dev/null
  docker rm e2e-pebble-files >/dev/null
  sed -i 's/"httpPort": *[0-9]*/"httpPort": 18100/' "$BERTH_DATA/pebble/config/pebble-config.json"
  docker run -d --name e2e-pebble --network host -v "$BERTH_DATA/pebble:/test:ro" \
    -e PEBBLE_VA_NOSLEEP=1 "$pebble" -config /test/config/pebble-config.json -dnsserver 127.0.0.1:18053 >/dev/null
  node scripts/fake-vercel.mjs 18190 18053 zone.test >"$BERTH_DATA/vercel.log" &
  vercel=$!
  export BERTH_VERCEL_API=http://127.0.0.1:18190
  export BERTH_EDGE_TLS=127.0.0.1:18443
  export BERTH_ACME_EMAIL=owner@e2e.test
  export BERTH_ACME_DIRECTORY=https://localhost:14000/dir
  export BERTH_ACME_CA_ROOT="$BERTH_DATA/pebble/certs/pebble.minica.pem"
fi

# Stands in for the service that looks at our ports from the internet: only 18092 is open. Also tells our IP.
node -e 'require("http").createServer((q, r) => {
  if (q.url === "/ip") return r.end(require("fs").readFileSync(process.env.BERTH_DATA + "/ip"));
  const port = Number(q.url.slice(1));
  r.end(JSON.stringify({ ip: "203.0.113.7", port, reachable: port === 18092 }));
}).listen(18191, "127.0.0.1")' &
outside=$!

# Stands in for GitHub with a private repository.
hub="$BERTH_DATA/hub"
git init -q -b main "$hub"
node scripts/fake-github.mjs 18192 "$hub" e2e-token &
github=$!
export BERTH_GITHUB_URL=http://127.0.0.1:18192
export BERTH_GIT_CHECK=2

cleanup() {
  kill "$github" 2>/dev/null || true
  docker rm -f berth-pushed-web berth-pushed-web_next >/dev/null 2>&1 || true
  docker network rm berth-pushed >/dev/null 2>&1 || true
  kill "$outside" 2>/dev/null || true
  docker rm -f berth-public-web >/dev/null 2>&1 || true
  docker network rm berth-public >/dev/null 2>&1 || true
  [ -z "${vercel:-}" ] || kill "$vercel" 2>/dev/null || true
  docker rm -f berth-zoned >/dev/null 2>&1 || true
  docker rm -f berth-routing-web berth-routing-api >/dev/null 2>&1 || true
  docker network rm berth-routing >/dev/null 2>&1 || true
  docker rm -f berth-roll berth-roll_next >/dev/null 2>&1 || true
  docker rm -f e2e-registry berth-moving berth-moving_next >/dev/null 2>&1 || true
  docker rm -f berth-lantest-web berth-lantest-hidden >/dev/null 2>&1 || true
  docker network rm berth-lantest >/dev/null 2>&1 || true
  docker rm -f e2e-pebble e2e-pebble-files berth-secure-web >/dev/null 2>&1 || true
  docker network rm berth-secure >/dev/null 2>&1 || true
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
if BERTH_TOKEN="" BERTH_CONFIG="$BERTH_DATA/none.json" "$berth" ls 2>/dev/null; then fail "ls worked without a token"; fi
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

say "the proxy serves the app by name"
grep -q "http://web.localhost:18100" <<<"$list" || fail "ls does not show the name"
via() { curl -s --max-time 5 -H "Host: $1" "http://$edge$2"; }
code_of() { curl -s -o /dev/null -w '%{http_code}' --max-time 5 -H "Host: $1" "http://$edge/"; }
via web.localhost / | grep -q "Name: first" || fail "web.localhost does not reach the app"
via web.localhost / | grep -q "X-Forwarded-For: 127.0.0.1" || fail "no X-Forwarded-For"
via berth.localhost /api/health | grep -q '"version"' || fail "berth.localhost is not the dashboard"
[ "$(code_of nope.localhost)" = 404 ] || fail "an unknown name did not answer 404"

say "the proxy passes WebSockets"
ws=$(curl -s -i -N --max-time 3 -H "Host: web.localhost" -H "Connection: Upgrade" -H "Upgrade: websocket" \
  -H "Sec-WebSocket-Version: 13" -H "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==" "http://$edge/echo" | head -n1 | tr -d '\r' || true)
grep -q " 101 " <<<"$ws" || fail "WebSocket upgrade answered '$ws'"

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
[ "$(code_of web.localhost)" = 503 ] || fail "the proxy does not say that web is stopped"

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

say "completion knows the apps in every shell"
export PATH="$PWD/$bin:$PATH"
found=$("$berth" __complete --word=w logs)
grep -q "^web" <<<"$found" || fail "completion does not know the app"
found=$(bash -c 'eval "$(berth completions bash)"; COMP_LINE="berth logs w"; COMP_POINT=12; COMP_WORDS=(berth logs w); COMP_CWORD=2; _berth; echo "${COMPREPLY[*]}"')
[ "$found" = web ] || fail "bash completed '$found'"
if [ -n "${CI:-}" ]; then
  sudo apt-get install -y -qq zsh fish >/dev/null
  found=$(fish -c 'berth completions fish | source; complete -C "berth logs w"')
  grep -q "^web" <<<"$found" || fail "fish completed '$found'"
  found=$(zsh -f -c 'autoload -Uz compinit; compinit -u; eval "$(berth completions zsh)"; _describe() { print -l -- "${items[@]}"; }; words=(berth logs w); CURRENT=3; PREFIX=w; _berth')
  grep -q "^web:" <<<"$found" || fail "zsh completed '$found'"
fi

say "the terminal screen starts, shows the app and gives the terminal back"
screen=$( (sleep 4; printf q) | TERM=xterm-256color script -qec "stty rows 30 cols 110; $berth tui" /dev/null)
grep -q "apps" <<<"$screen" || fail "berth tui drew nothing"
grep -q "web" <<<"$screen" || fail "berth tui does not show the app"
"$berth" ls | cat -v >"$BERTH_DATA/plain"
if grep -q '\^\[' "$BERTH_DATA/plain"; then fail "colors in a pipe"; fi

say "a deploy loses no request"
"$berth" deploy roll --image traefik/whoami --port 80 -e WHOAMI_NAME=one
while [ ! -e "$BERTH_DATA/rolled" ]; do code_of roll.localhost || true; echo; sleep 0.05; done >"$BERTH_DATA/codes" &
watcher=$!
"$berth" deploy roll --image traefik/whoami --port 80 -e WHOAMI_NAME=two
touch "$BERTH_DATA/rolled"
wait "$watcher"
sort "$BERTH_DATA/codes" | uniq -c
[ "$(sort -u "$BERTH_DATA/codes")" = 200 ] || fail "requests failed during the deploy"
[ "$(wc -l <"$BERTH_DATA/codes")" -gt 20 ] || fail "too few requests to tell"
via roll.localhost / | grep -q "Name: two" || fail "the new version does not answer"
[ "$(docker ps -a --filter label=berth.app=roll --format '{{.Names}}')" = berth-roll ] || fail "expected only berth-roll"

say "a failed deploy leaves the old version running"
if "$berth" deploy roll --image hello-world --port 80; then fail "an image that exits was deployed"; fi
via roll.localhost / | grep -q "Name: two" || fail "the old version is gone after a failed deploy"

say "rollback"
"$berth" rollback roll
via roll.localhost / | grep -q "Name: one" || fail "rollback did not bring the first version back"
list=$("$berth" releases roll)
echo "$list"
grep -q "^1 live" <<<"$list" || fail "release 1 is not live"
"$berth" rm roll

say "a newer image under the same tag is found and installed"
moving=127.0.0.1:18550/moving:1
docker run -d --name e2e-registry -p 127.0.0.1:18550:5000 registry:2 >/dev/null
publish() {
  printf 'FROM traefik/whoami\nENV WHOAMI_NAME=%s\n' "$1" | docker build -q -t "$moving" - >/dev/null
  for _ in $(seq 1 10); do docker push -q "$moving" >/dev/null 2>&1 && break; sleep 1; done
  # Leaves the machine as it is when someone else pushed the image.
  docker rmi "$moving" >/dev/null
}
publish one
"$berth" deploy moving --image "$moving" --port 80
images=$("$berth" images check)
echo "$images"
grep -Eq '^moving .* newest +off$' <<<"$images" || fail "a fresh image does not count as the newest"
if "$berth" images update moving; then fail "updated without a newer image"; fi
publish two
images=$("$berth" images check)
echo "$images"
grep -Eq '^moving .* available +off$' <<<"$images" || fail "the newer image was not found"
via moving.localhost / | grep -q "Name: one" || fail "the image changed without being asked to"
"$berth" images update moving
via moving.localhost / | grep -q "Name: two" || fail "the update did not install the new image"
images=$("$berth" images)
grep -Eq '^moving .* newest ' <<<"$images" || fail "the updated app does not count as current"
"$berth" rollback moving
via moving.localhost / | grep -q "Name: one" || fail "rollback did not bring the old image back"
images=$("$berth" images)
grep -Eq '^moving .* fixed ' <<<"$images" || fail "a rolled back app is not fixed"
"$berth" images update moving

say "automatic updates install a newer image"
"$berth" images auto moving on
publish three
"$berth" images check
for _ in $(seq 1 30); do via moving.localhost / | grep -q "Name: three" && break; sleep 1; done
via moving.localhost / | grep -q "Name: three" || fail "the automatic update did not happen"
updates=$("$berth" audit --action app.update)
grep -q berthd <<<"$updates" || fail "the automatic update is not in the audit log"
"$berth" rm moving
docker rm -f e2e-registry >/dev/null

[ -z "$(docker images -q 'berth-release/moving')" ] || fail "images of a deleted app are kept"

say "a push to GitHub builds and deploys the project"
push() {
  mkdir -p "$hub/app/site"
  printf 'schema: 1\nname: pushed\nservices:\n  web:\n    build: ./site\n    port: 80\n    secrets: [WHOAMI_NAME]\n' >"$hub/app/berth.yml"
  printf 'FROM %s\nLABEL push=%s\n' "$1" "$2" >"$hub/app/site/Dockerfile"
  git -C "$hub" add -A
  git -C "$hub" -c user.name=e2e -c user.email=e2e@e2e.test commit -qm "$2"
}
running() { docker inspect -f '{{index .Config.Labels "push"}}' berth-pushed-web 2>/dev/null || true; }
push traefik/whoami one
out=$("$berth" git connect e2e/shop --folder app 2>&1) && fail "a private repository was read without a token"
grep -q "berth git login" <<<"$out" || fail "no hint at the token: $out"
if BERTH_GITHUB_TOKEN=wrong "$berth" git login; then fail "a wrong token was saved"; fi
BERTH_GITHUB_TOKEN=e2e-token "$berth" git login
out=$("$berth" git connect e2e/shop --folder app 2>&1) && fail "deployed without the secret"
grep -q "berth secrets set pushed WHOAMI_NAME" <<<"$out" || fail "the missing secret is not named: $out"
"$berth" secrets set pushed WHOAMI_NAME --value from-github
"$berth" git connect e2e/shop --folder app
via pushed.localhost / | grep -q "Name: from-github" || fail "the project from GitHub does not answer"
[ "$(running)" = one ] || fail "not the first push: $(running)"
push traefik/whoami two
for _ in $(seq 1 60); do [ "$(running)" = two ] && break; sleep 1; done
[ "$(running)" = two ] || { "$berth" git; fail "the push did not deploy"; }
push berth-e2e/does-not-exist:1 three
for _ in $(seq 1 60); do list=$("$berth" git); grep -q "failed" <<<"$list" && break; sleep 1; done
echo "$list"
grep -Eq '^pushed .* failed$' <<<"$list" || fail "the broken push is not shown"
[ "$(running)" = two ] || fail "the broken push took the project down"
if "$berth" git deploy pushed; then fail "the broken commit deployed"; fi
push traefik/whoami four
"$berth" git deploy pushed || true
for _ in $(seq 1 60); do [ "$(running)" = four ] && break; sleep 1; done
[ "$(running)" = four ] || fail "the fixed push did not deploy"
"$berth" down pushed
sleep 5
[ -z "$(docker ps -aq --filter name=berth-pushed)" ] || fail "the project came back after down"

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
    ports: ["18090:80", "18091:80"]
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
curl -fsS "http://$(hostname -I | cut -d' ' -f1):18091" | grep -q "Name: composed" || fail "the extra port does not answer from outside"

say "a public port that the internet does not reach is reported"
mkdir -p "$BERTH_DATA/public"
cat >"$BERTH_DATA/public/berth.yml" <<YML
schema: 1
name: public
services:
  web:
    image: traefik/whoami
    port: 80
    ports: ["18092:80", "18093:80"]
    public: true
YML
out=$("$berth" up "$BERTH_DATA/public")
echo "$out"
grep -q "forward TCP 18093 in your router to" <<<"$out" || fail "up did not name the closed port"
if grep -q "TCP 18092" <<<"$out"; then fail "up named an open port"; fi
out=$("$berth" ports check)
echo "$out"
grep -Eq "^18092/tcp +open +public-web" <<<"$out" || fail "the open port is not shown as open"
grep -Eq "^18093/tcp +closed +public-web" <<<"$out" || fail "the closed port is not shown as closed"
"$berth" down public

say "export prints the project as berth.yml, and new writes one"
"$berth" export fromcompose | grep -q "WHOAMI_NAME: composed" || fail "export lacks the env"
"$berth" new "$cmp" --name fromcompose
"$berth" validate "$cmp" || fail "berth new wrote an invalid berth.yml"
if "$berth" new "$cmp" --name fromcompose 2>/dev/null; then fail "new overwrote berth.yml without --force"; fi

say "a domain in berth.yml reaches the service without a new container"
before=$(docker inspect -f '{{.Id}}' berth-fromcompose-web)
sed -i 's/^    port: 80$/    port: 80\n    domains: [composed.example.com]/' "$cmp/berth.yml"
"$berth" up "$cmp" | grep -q "http://composed.example.com:18100" || fail "up did not print the domain"
via composed.example.com / | grep -q "Name: composed" || fail "the domain does not reach the service"
via fromcompose.localhost / | grep -q "Name: composed" || fail "the project name does not reach its only service"
[ "$(docker inspect -f '{{.Id}}' berth-fromcompose-web)" = "$before" ] || fail "a new domain replaced the container"
"$berth" down fromcompose
[ "$(code_of composed.example.com)" = 404 ] || fail "the domain still routes after down"

if [ -n "${CI:-}" ]; then
  say "a domain gets a certificate and HTTP goes to HTTPS"
  mkdir -p "$BERTH_DATA/secure"
  cat >"$BERTH_DATA/secure/berth.yml" <<YML
schema: 1
name: secure
services:
  web:
    image: traefik/whoami
    port: 80
    domains: [$secure, missing.e2e.test]
YML
  "$berth" up "$BERTH_DATA/secure"
  for _ in $(seq 1 60); do
    domains=$("$berth" domains)
    if grep -q "^$secure .*valid" <<<"$domains" && grep -q "no DNS record" <<<"$domains"; then break; fi
    sleep 1
  done
  echo "$domains"
  grep -q "^$secure .*valid" <<<"$domains" || { docker logs --tail 40 e2e-pebble; fail "no certificate for $secure"; }
  grep -q "missing.e2e.test has no DNS record" <<<"$domains" || fail "the missing DNS record is not named"
  curl -fsSk https://localhost:15000/roots/0 >"$BERTH_DATA/issuer.pem"
  curl -fsS --cacert "$BERTH_DATA/issuer.pem" "https://$secure:18443/" | grep -qi "X-Forwarded-Proto: https" || fail "HTTPS does not reach the app"
  [ "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' "http://$secure:18100/a")" = "308 https://$secure:18443/a" ] || fail "HTTP is not sent to HTTPS"
  "$berth" ls | grep -q "https://$secure:18443" || fail "ls does not show the https address"
  "$berth" domains retry missing.e2e.test
  "$berth" down secure

  say "berth sets DNS records at Vercel and gets a wildcard certificate"
  BERTH_VERCEL_TOKEN=fake-token "$berth" dns connect
  "$berth" dns address 203.0.113.7
  "$berth" dns auto zone.test on
  "$berth" deploy zoned --image traefik/whoami --port 80 --domain "*.zone.test" --domain taken.zone.test
  for _ in $(seq 1 90); do
    domains=$("$berth" domains)
    if [ "$(grep -c "zone.test .*valid" <<<"$domains")" = 2 ]; then break; fi
    sleep 1
  done
  echo "$domains"
  [ "$(grep -c "zone.test .*valid" <<<"$domains")" = 2 ] || { docker logs --tail 40 e2e-pebble; cat "$BERTH_DATA/vercel.log"; fail "no certificate over DNS"; }
  grep -q "already is a record: A 192.0.2.1" <<<"$domains" || fail "the record in the way is not named"
  curl -fsS --cacert "$BERTH_DATA/issuer.pem" --resolve any.zone.test:18443:127.0.0.1 https://any.zone.test:18443/ | grep -qi "Host: any.zone.test" || fail "the wildcard does not reach the app"
  "$berth" dns replace taken.zone.test
  sleep 3
  records=$(curl -fsS http://127.0.0.1:18190/records)
  grep -q "taken.zone.test A 203.0.113.7" <<<"$records" || fail "the record was not replaced: $records"
  if grep -q TXT <<<"$records"; then fail "a challenge was left behind: $records"; fi

  say "records follow the public IP"
  echo 203.0.113.50 >"$BERTH_DATA/ip"
  "$berth" dns address auto | tee /dev/stderr | grep -q "auto, 203.0.113.50, checked just now" || fail "auto did not take the public IP"
  sleep 3
  curl -fsS http://127.0.0.1:18190/records | grep -q "taken.zone.test A 203.0.113.50" || fail "the record did not follow the IP"
  echo 100.64.3.4 >"$BERTH_DATA/ip"
  "$berth" dns address auto | tee /dev/stderr | grep -q "100.64.3.4 is not a public IPv4 address" || fail "no warning for a CGNAT address"
  sleep 3
  curl -fsS http://127.0.0.1:18190/records | grep -q "taken.zone.test A 203.0.113.50" || fail "the last address was not kept"
  "$berth" dns address 203.0.113.7 | grep -q "address *203.0.113.7" || fail "a fixed address does not end auto"
  "$berth" rm zoned
  sleep 3
  records=$(curl -fsS http://127.0.0.1:18190/records)
  [ "$records" = '["@.zone.test ALIAS cname.vercel-dns.com"]' ] || fail "records stayed after the app was gone: $records"
fi

say "paths, login, redirects and headers"
mkdir -p "$BERTH_DATA/routing"
cat >"$BERTH_DATA/routing/berth.yml" <<YML
schema: 1
name: routing
services:
  web:
    image: traefik/whoami
    port: 80
    env: { WHOAMI_NAME: front }
    domains: [routing.e2e.test]
    redirects: [www.routing.e2e.test]
    login: { ada: ADA_PASSWORD }
    headers: { X-Frame-Options: DENY }
  api:
    image: traefik/whoami
    port: 80
    env: { WHOAMI_NAME: back }
    path: /api
    strip_path: true
YML
if "$berth" up "$BERTH_DATA/routing"; then fail "up worked without the login's secret"; fi
echo -n "e2e-pass" | "$berth" secrets set routing ADA_PASSWORD
"$berth" up "$BERTH_DATA/routing"
front=routing.e2e.test
[ "$(code_of $front)" = 401 ] || fail "the login is not asked for"
as() { curl -s -i --max-time 5 -u "$1" -H "Host: $front" "http://$edge$2"; }
as ada:wrong / | grep -q "Name: " && fail "a wrong password got in"
page=$(as ada:e2e-pass /)
grep -q "Name: front" <<<"$page" || fail "the right password did not get in"
grep -qi "^x-frame-options: DENY" <<<"$page" || fail "the header is missing"
if grep -qi "^Authorization:" <<<"$page"; then fail "the app sees the password"; fi
page=$(as ada:e2e-pass /api/users)
grep -q "Name: back" <<<"$page" || fail "/api does not reach the api"
grep -q "^GET /users " <<<"$page" || fail "/api was not removed"
[ "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' -H "Host: www.$front:18100" "http://$edge/a?b=1")" = "308 http://$front:18100/a?b=1" ] || fail "www is not redirected"
"$berth" down routing

say "the local network reaches berth.local and lan apps, nothing else"
mkdir -p "$BERTH_DATA/lan"
cat >"$BERTH_DATA/lan/berth.yml" <<YML
schema: 1
name: lantest
services:
  web:
    image: traefik/whoami
    port: 80
    expose: lan
  hidden:
    image: traefik/whoami
    port: 80
YML
"$berth" up "$BERTH_DATA/lan"
"$berth" lan | grep -q closed || fail "the network is open without being asked"
"$berth" lan on --name e2eharbor
ip=$("$berth" lan | awk '/address/ {print $2}' | tr -d ,)
lan() { curl -s -o /dev/null -w '%{http_code}' -H "Host: $1" "http://$ip:18100/"; }
[ "$(lan e2eharbor.local)" = 200 ] || fail "no dashboard at e2eharbor.local"
[ "$(lan lantest-web-e2eharbor.local)" = 200 ] || fail "the lan app does not answer"
[ "$(lan lantest-hidden-e2eharbor.local)" = 404 ] || fail "a local app is open to the network"
[ "$(lan lantest-hidden.localhost)" = 404 ] || fail ".localhost names are open to the network"
[ "$(lan berth.localhost)" = 404 ] || fail "berth.localhost is open to the network"
"$berth" lan | grep -q "http://lantest-web-e2eharbor.local:18100" || fail "berth lan does not show the lan address"
mdns="$(dirname "$0")/mdns.mjs"
node "$mdns" ask lantest-web-e2eharbor.local "$ip" || fail "mDNS does not answer"
node "$mdns" own taken.local "$ip" &
sleep 0.5
"$berth" lan on --name taken | tee /dev/stderr | grep -q "http://taken-2.local" || fail "the taken name is used anyway"
"$berth" lan off
sleep 1
[ "$(lan e2eharbor.local || true)" = 000 ] || fail "still open after lan off"
"$berth" down lantest

say "ok"
