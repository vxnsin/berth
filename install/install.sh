#!/bin/sh
# Installs or updates berth on Linux (also Raspberry Pi) and macOS.
#   curl -fsSL https://raw.githubusercontent.com/vxnsin/berth/main/install/install.sh | sh
# Options go after `sh -s --`, see --help.
set -eu

REPO=vxnsin/berth
LABEL=io.github.vxnsin.berth
UNIT=/etc/systemd/system/berthd.service
ENV_FILE=/etc/berth/berthd.env
LINUX_DATA=/var/lib/berth

usage() {
  cat <<TXT
Installs or updates berth.

  --version <v>   a release like v0.1.0 instead of the latest one
  --no-docker     do not install Docker when it is missing
  --no-service    only copy the programs, do not start berthd
  --uninstall     remove berth; keeps its data and your containers
  --purge         with --uninstall: remove berth's data as well

BERTH_DOWNLOAD replaces the address the archives are loaded from.
TXT
}

say() { printf '  %-10s %s\n' "$1" "$2"; }
note() { printf '\n  %s\n' "$*"; }
die() {
  printf 'berth: %s\n' "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

as_root() {
  if [ "$(id -u)" = 0 ]; then
    "$@"
  elif have sudo; then
    sudo "$@"
  else
    die "this needs root; run it as root or install sudo"
  fi
}

fetch() {
  if have curl; then
    curl -fsSL --retry 3 -o "$2" "$1"
  elif have wget; then
    wget -q -O "$2" "$1"
  else
    die "curl or wget is needed"
  fi
}

sha256_of() {
  if have sha256sum; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

find_target() {
  machine=$(uname -m)
  case "$os/$machine" in
    Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
    Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
    Linux/arm* | Linux/i?86)
      die "berth needs a 64-bit system, this one is $machine. On a Raspberry Pi 3 or newer, install the 64-bit Raspberry Pi OS."
      ;;
    Darwin/arm64) target=aarch64-apple-darwin ;;
    Darwin/x86_64)
      target=x86_64-apple-darwin
      # A shell under Rosetta reports x86_64 on Apple silicon.
      if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
        target=aarch64-apple-darwin
      fi
      ;;
    *) die "there is no berth for $os on $machine" ;;
  esac
  if [ "$os" = Linux ] && have getconf && [ "$(getconf LONG_BIT 2>/dev/null || echo 64)" = 32 ]; then
    die "this is a 32-bit system on a 64-bit kernel. Install the 64-bit version of your system, for example Raspberry Pi OS (64-bit)."
  fi
}

download() {
  archive=berth-$target.tar.gz
  if [ -n "${BERTH_DOWNLOAD:-}" ]; then
    base=$BERTH_DOWNLOAD
  elif [ -n "$version" ]; then
    base=https://github.com/$REPO/releases/download/$version
  else
    base=https://github.com/$REPO/releases/latest/download
  fi
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 130' INT TERM
  fetch "$base/$archive" "$tmp/$archive" || die "cannot download $base/$archive"
  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "cannot download $base/SHA256SUMS"
  want=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || die "SHA256SUMS does not list $archive"
  [ "$(sha256_of "$tmp/$archive")" = "$want" ] || die "the checksum of $archive is wrong, nothing was installed"
  tar -xzf "$tmp/$archive" -C "$tmp"
  new=$("$tmp/berthd" --version) || die "the downloaded berthd does not start on this system"
  say download "$new, checksum ok"
}

# A rename in the same folder swaps a program that is running.
copy_programs() {
  for p in berth berthd; do
    $root install -m 755 "$tmp/$p" "$bin/.$p.new"
    $root mv -f "$bin/.$p.new" "$bin/$p"
  done
  say programs "$bin/berth, $bin/berthd"
}

is_systemd() { [ -d /run/systemd/system ] && have systemctl; }

install_docker() {
  if have docker; then
    say docker "$(docker --version 2>/dev/null || echo found)"
  elif [ "$docker" = no ]; then
    say docker "missing; berthd starts containers once it is there"
    return
  else
    say docker "installing your system's package"
    if have apt-get; then
      as_root apt-get update -qq
      # Debian 13 moved the docker command out of docker.io; older releases have no docker-cli.
      cli=''
      if apt-cache show docker-cli >/dev/null 2>&1; then cli="docker-cli"; fi
      as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends docker.io $cli iptables ca-certificates >/dev/null
    elif have dnf && dnf -q info moby-engine >/dev/null 2>&1; then
      as_root dnf install -y -q moby-engine
    elif have pacman; then
      as_root pacman -Sy --noconfirm --needed docker >/dev/null
    elif have zypper; then
      as_root zypper --non-interactive --quiet install docker
    elif have apk; then
      as_root apk add --quiet docker
    else
      die "cannot install Docker on this system; see https://docs.docker.com/engine/install/ and run this again"
    fi
    have docker || die "Docker is still missing after installing it"
    say docker "$(docker --version)"
  fi
  if is_systemd && systemctl cat docker.service >/dev/null 2>&1; then
    as_root systemctl enable --now --quiet docker.service
  fi
}

# Raspberry Pi OS turns memory limits off; without them `resources.memory` does nothing.
enable_pi_memory() {
  grep -qi 'raspberry pi' /proc/device-tree/model 2>/dev/null || return 0
  if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
    grep -qw memory /sys/fs/cgroup/cgroup.controllers && return 0
  elif awk '$1 == "memory" && $4 == 1 { found = 1 } END { exit !found }' /proc/cgroups 2>/dev/null; then
    return 0
  fi
  for f in /boot/firmware/cmdline.txt /boot/cmdline.txt; do
    [ -f "$f" ] || continue
    if ! grep -q 'cgroup_enable=memory' "$f"; then
      as_root cp "$f" "$f.before-berth"
      as_root sed -i '1s/[[:space:]]*$/ cgroup_enable=memory cgroup_memory=1/' "$f"
    fi
    say memory "limits turned on in $f, works after a reboot"
    reboot=yes
    return 0
  done
}

write_unit() {
  as_root mkdir -p /etc/berth
  if ! as_root test -f "$ENV_FILE"; then
    as_root tee "$ENV_FILE" >/dev/null <<TXT
# Settings of berthd, see https://github.com/$REPO#berthd
# After a change: sudo systemctl restart berthd
#BERTH_LISTEN=127.0.0.1:7070
#BERTH_EDGE=0.0.0.0:80
#BERTH_ACME_EMAIL=you@example.com
TXT
  fi
  as_root tee "$UNIT" >/dev/null <<TXT
[Unit]
Description=berth control plane
Documentation=https://github.com/$REPO
After=network-online.target docker.service
Wants=network-online.target docker.service

[Service]
ExecStart=$bin/berthd
Environment=BERTH_DATA=$LINUX_DATA
EnvironmentFile=-$ENV_FILE
StateDirectory=berth
StateDirectoryMode=0700
Restart=always
RestartSec=2
NoNewPrivileges=yes
ProtectHome=yes
ProtectSystem=full
# berth update replaces the programs here.
ReadWritePaths=$bin
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
TXT
  as_root systemctl daemon-reload
  as_root systemctl enable --quiet berthd.service
  as_root systemctl restart berthd.service
}

xml() { printf '%s' "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'; }

write_agent() {
  # launchd knows no DOCKER_HOST, and Colima or Docker Desktop may use their own socket.
  host=${DOCKER_HOST:-}
  if [ -z "$host" ] && have docker; then
    host=$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)
  fi
  mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
  {
    cat <<TXT
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>$(xml "$bin/berthd")</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$(xml "$HOME/Library/Logs/berthd.log")</string>
  <key>StandardErrorPath</key><string>$(xml "$HOME/Library/Logs/berthd.log")</string>
TXT
    if [ -n "$host" ]; then
      echo "  <key>EnvironmentVariables</key><dict><key>DOCKER_HOST</key><string>$(xml "$host")</string></dict>"
    fi
    echo "</dict>"
    echo "</plist>"
  } >"$agent"
  stop_agent
  launchctl bootstrap "gui/$(id -u)" "$agent"
}

# bootout returns before the old berthd is gone, and bootstrap fails until then.
stop_agent() {
  launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || return 0
  i=0
  while launchctl print "gui/$(id -u)/$LABEL" >/dev/null 2>&1 && [ $i -lt 20 ]; do
    sleep 0.5
    i=$((i + 1))
  done
}

wait_until_up() {
  listen=''
  [ "$os" = Darwin ] || listen=$(sed -n 's/^BERTH_LISTEN=//p' "$ENV_FILE" | tail -n1)
  i=0
  while [ $i -lt 40 ]; do
    if "$bin/berth" --url "http://${listen:-127.0.0.1:7070}" status >/dev/null 2>&1; then
      say berthd "running"
      return
    fi
    sleep 0.5
    i=$((i + 1))
  done
  die "berthd did not come up; look at: $logs"
}

uninstall() {
  if [ "$os" = Darwin ]; then
    stop_agent
    rm -f "$agent"
    data="$HOME/Library/Application Support/berth"
  else
    if [ -f "$UNIT" ]; then
      as_root systemctl disable --now --quiet berthd.service || true
      as_root rm -f "$UNIT"
      as_root systemctl daemon-reload
    fi
    data=$LINUX_DATA
  fi
  $root rm -f "$bin/berth" "$bin/berthd"
  say removed "berth and berthd"
  if [ "$purge" = yes ]; then
    $root rm -rf "$data"
    [ "$os" = Darwin ] || as_root rm -rf /etc/berth
    say removed "$data"
  else
    say kept "$data"
  fi
  note "Containers berth started are still there: docker ps -a --filter label=berth.managed=true"
}

main() {
  version='' docker=yes service=yes remove=no purge=no reboot=no
  while [ $# -gt 0 ]; do
    case $1 in
      --version)
        [ $# -gt 1 ] || die "--version needs a value"
        version=v${2#v}
        shift
        ;;
      --no-docker) docker=no ;;
      --no-service) service=no ;;
      --uninstall) remove=yes ;;
      --purge) purge=yes ;;
      -h | --help)
        usage
        return
        ;;
      *) die "unknown option $1, see --help" ;;
    esac
    shift
  done
  [ "$purge" = no ] || [ "$remove" = yes ] || die "--purge only works with --uninstall"

  os=$(uname -s)
  bin=/usr/local/bin
  if [ "$os" = Darwin ]; then
    [ "$(id -u)" != 0 ] || die "on macOS berth runs as your user, so run this without sudo"
    root=''
    agent=$HOME/Library/LaunchAgents/$LABEL.plist
    logs="tail ~/Library/Logs/berthd.log"
    # An older install stays where it is.
    if [ ! -w "$bin" ] || [ -x "$HOME/.local/bin/berthd" ]; then
      bin=$HOME/.local/bin
      mkdir -p "$bin"
    fi
  else
    root=as_root
    logs="journalctl -u berthd -n 30"
  fi

  echo
  if [ "$remove" = yes ]; then
    uninstall
    return
  fi
  find_target
  download
  if [ "$os" = Linux ]; then
    install_docker
    enable_pi_memory
    as_root mkdir -p "$bin"
  elif have docker; then
    say docker "$(docker --version)"
  else
    say docker "missing; install Docker Desktop, OrbStack or Colima (brew install colima docker)"
  fi
  copy_programs

  if [ "$service" = no ]; then
    note "Start it with: berthd"
  elif [ "$os" = Darwin ]; then
    write_agent
    wait_until_up
  elif is_systemd; then
    write_unit
    wait_until_up
  else
    note "This system runs no systemd, so start berthd yourself, as root: BERTH_DATA=$LINUX_DATA berthd"
    service=no
  fi
  case ":$PATH:" in
    *":$bin:"*) ;;
    *) note "Add berth to your PATH: export PATH=\"$bin:\$PATH\"" ;;
  esac
  [ "$reboot" = no ] || note "Reboot once so that memory limits work."
  [ "$service" = no ] || note "Next: berth init --local   creates your account"
}

# Everything is a function, so a download cut off halfway runs nothing.
main "$@"
