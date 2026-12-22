#!/usr/bin/env bash
# Installs, updates and removes berth on this machine. For CI: it touches the real system.
set -euo pipefail
: "${BERTH_DOWNLOAD:?folder with the archives as a file:// address}"
export PATH="$HOME/.local/bin:$PATH"
if [ "$(uname -s)" = Darwin ]; then data="$HOME/Library/Application Support/berth"; else data=/var/lib/berth; fi

fail() { echo "FAIL: $*" >&2; exit 1; }
up() { curl -fsS --max-time 3 http://127.0.0.1:7070/api/health; }
root() { if [ "$(uname -s)" = Darwin ]; then "$@"; else sudo "$@"; fi; }

echo "== a wrong checksum installs nothing"
bad=$(mktemp -d)
cp "${BERTH_DOWNLOAD#file://}"/* "$bad"
sed -i.old 's/^......../00000000/' "$bad/SHA256SUMS"
if BERTH_DOWNLOAD="file://$bad" sh install/install.sh; then fail "installed with a wrong checksum"; fi
if command -v berthd; then fail "berthd is there after a wrong checksum"; fi

echo "== install, piped into sh as in the README"
sh <install/install.sh
up
BERTH_PASSWORD=install-test-password berth init --local --email owner@install.test || berth whoami
berth whoami | grep -q owner || fail "no account after init"
if [ "$(uname -s)" = Darwin ]; then cli="$data/cli.json"; else cli="$HOME/.config/berth/cli.json"; fi
token=$(jq -r '.servers[].token' "$cli")
blocked=$(curl -fsS -H "Authorization: Bearer $token" http://127.0.0.1:7070/api/update | jq -r .blocked)
[ "$blocked" = null ] || fail "berth cannot update itself: $blocked"
if [ "$(uname -s)" != Darwin ]; then
  [ "$(sudo stat -c %a "$data")" = 700 ] || fail "$data is open to others"
  berth deploy web --image traefik/whoami --port 80
  curl -fsS -H "Host: web.localhost" http://127.0.0.1/ | grep -q Hostname || fail "web.localhost does not answer on port 80"
  echo "BERTH_EDGE=127.0.0.1:7090" | sudo tee -a /etc/berth/berthd.env
fi

echo "== again, as an update"
sh install/install.sh
berth whoami | grep -q owner || fail "the account is gone after an update"
if [ "$(uname -s)" != Darwin ]; then
  berth status | grep -q ":7090" || fail "the settings are gone after an update"
  berth ls | grep -q "web .*running" || fail "web does not run after an update"
  berth rm web
fi

echo "== uninstall"
sh install/install.sh --uninstall
if up; then fail "berthd still runs"; fi
hash -r
if command -v berth; then fail "berth is still there"; fi
root test -f "$data/berth.db" || fail "the data is gone"
sh install/install.sh --uninstall --purge
if root test -e "$data"; then fail "the data is still there after --purge"; fi
echo "== ok"
