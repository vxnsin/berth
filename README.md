<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
    <img src="assets/wordmark.svg" alt="berth" width="420">
  </picture>
</p>

berth runs containers on your own machine and keeps them running. You tell it which image to run, and berth pulls it, starts it, publishes its port on localhost and puts it back if the container goes missing. `berthd` is the control plane, a single Rust binary with the dashboard built in. `berth` is the command line. Containers run on Docker.

<p align="center">
  <img src="assets/dashboard.png" alt="The berth dashboard" width="900">
</p>

```console
$ berth init --local

  berthd     http://127.0.0.1:7070              0.1.0
  data       /home/you/.local/share/berth       ok
  docker     27.5.1 (linux)                     ok

  started   http://127.0.0.1:7070

$ berth deploy web --image traefik/whoami --port 80
  pull       traefik/whoami                     ok
  create     berth-web                          ok
  start      127.0.0.1:20000                    ok
  check      container keeps running            ok

  deploy done in 4.2s

$ berth ls
NAME                 STATUS      IMAGE                          URL
web                  running     traefik/whoami                 http://127.0.0.1:20000
```

## How apps run

An app is a name, an image, an optional container port and environment variables. berth keeps what each app should look like in SQLite and compares it with the containers Docker reports:

- A missing container is created again, a stopped one is started, and when the image, port or environment changes, the container is replaced.
- Containers of deleted apps are removed.
- This runs after every change and every 15 seconds.

Ports are published on `127.0.0.1` only. Without `--host-port`, berth picks a free port from 20000 upward and keeps it across updates. Containers get Docker's `unless-stopped` restart policy, so a crashed process comes back without berth.

Every change runs as a job with steps (`pull`, `create`, `start`, `check`). The CLI prints them as they finish, and the dashboard shows them live. If a container exits during `check`, the job fails and shows its last log lines.

## Commands

| command | |
| --- | --- |
| `berth init --local` | start `berthd` in the background if it is not running and check Docker |
| `berth status` | `berthd` version, data directory and Docker engine |
| `berth deploy <name> --image <image>` | create or update an app and run it. Options: `--port <n>`, `--host-port <n>`, `-e KEY=VALUE` (repeatable) |
| `berth ls` | apps with status and address |
| `berth start`, `stop`, `restart <name>` | change whether an app runs |
| `berth rm <name>` | delete an app and its container |
| `berth logs <name>` | container output, `-f` to follow, `--tail <n>` for more or less history |

`berth` talks to `http://127.0.0.1:7070`. Use `--url` or `BERTH_URL` for another address.

## Dashboard

Open the address `berthd` listens on. The overview shows `berthd`, the Docker engine and all apps. Each app has a page with its address, environment, the latest job and live logs, plus start, stop, restart, edit and delete. "new app" deploys an image from the browser.

The look (black, red, JetBrains Mono, pixel tiles) lives in `web/src/theme.css`. The tile letters are in `web/src/glyphs.json`, and `node scripts/wordmark.mjs` renders the wordmark and icons in `assets/` from them.

## berthd

```sh
berthd --listen 127.0.0.1:7070 --data /path/to/data
```

| option | env | default |
| --- | --- | --- |
| `--listen <addr>` | `BERTH_LISTEN` | `127.0.0.1:7070` |
| `--data <dir>` | `BERTH_DATA` | `~/.local/share/berth`, `~/Library/Application Support/berth` on macOS, `%LOCALAPPDATA%\berth` on Windows |

berthd has no sign-in, so it refuses to listen on anything but a loopback address. Docker is found through `DOCKER_HOST`, otherwise the local socket or named pipe.

### API

| method | path | |
| --- | --- | --- |
| `GET` | `/api/health` | version, data directory, Docker engine |
| `GET` | `/api/apps` | all apps with status |
| `POST` | `/api/apps` | create or update: `{"name", "image", "port", "host_port", "env"}`, answers `202` with the job id |
| `GET`, `DELETE` | `/api/apps/{name}` | one app, or delete it |
| `POST` | `/api/apps/{name}/start`, `stop`, `restart` | |
| `GET` | `/api/apps/{name}/logs?follow=true&tail=200` | container output as a text stream |
| `GET` | `/api/jobs`, `/api/jobs/{id}` | recent jobs and their steps |
| `GET` | `/api/events` | server-sent events: `apps` when something changed, `job` on every job update |

## Platforms

Every push is built in CI for these targets, and the ones not marked "build only" also start `berthd` and answer `/api/health`:

| target | |
| --- | --- |
| `x86_64-unknown-linux-gnu` | Linux x64 |
| `aarch64-unknown-linux-gnu` | Linux arm64, Raspberry Pi 4 and 5 with a 64-bit OS |
| `armv7-unknown-linux-gnueabihf` | Linux armv7 (build only) |
| `x86_64-pc-windows-msvc` | Windows x64 |
| `aarch64-apple-darwin` | macOS on Apple silicon |
| `x86_64-apple-darwin` | macOS on Intel (build only) |

`scripts/e2e.sh` runs the whole app lifecycle against a real Docker engine on Linux in CI. The binaries of each run are attached to it as artifacts.

## Build from source

You need Rust (stable), a C compiler for the bundled SQLite, and Node.js 22 or newer.

```sh
git clone https://github.com/vxnsin/berth
cd berth
npm --prefix web ci
npm --prefix web run build
cargo build --release
```

The dashboard is compiled into `berthd`, so build `web/` first. Without it `berthd` still starts and says the dashboard is missing.

To work on the dashboard, run `cargo run -p berthd` and `npm --prefix web run dev`. Vite serves on port 5173 and passes `/api` to `berthd` (set `BERTHD_URL` if it runs elsewhere).

## License

MIT
