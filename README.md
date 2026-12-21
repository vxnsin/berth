<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
    <img src="assets/wordmark.svg" alt="berth" width="420">
  </picture>
</p>

berth is a self-hosted control plane written in Rust. `berthd` is one binary that serves the dashboard and an HTTP API, and `berth` is the command line.

<p align="center">
  <img src="assets/dashboard.png" alt="The berth dashboard showing berthd online, its version, target and uptime" width="900">
</p>

```console
$ berthd
berthd 0.1.0 listening on http://127.0.0.1:7070

$ curl -s http://127.0.0.1:7070/api/health
{"version":"0.1.0","target":"x86_64-unknown-linux-gnu","uptime_secs":12}

$ berth version
berth 0.1.0 (x86_64-unknown-linux-gnu)
```

## Platforms

Every push is built and smoke-tested in CI for:

| target | |
| --- | --- |
| `x86_64-unknown-linux-gnu` | Linux x64 |
| `aarch64-unknown-linux-gnu` | Linux arm64, Raspberry Pi 4 and 5 with a 64-bit OS |
| `armv7-unknown-linux-gnueabihf` | Linux armv7 (build only) |
| `x86_64-pc-windows-msvc` | Windows x64 |
| `aarch64-apple-darwin` | macOS on Apple silicon |
| `x86_64-apple-darwin` | macOS on Intel (build only) |

The binaries of each run are attached to it as artifacts.

## Build from source

You need Rust (stable) and Node.js 22 or newer.

```sh
git clone https://github.com/vxnsin/berth
cd berth
npm --prefix web ci
npm --prefix web run build
cargo build --release
```

The dashboard is compiled into `berthd`, so build `web/` first. Without it `berthd` still starts and tells you the dashboard is missing.

## Running berthd

```sh
berthd --listen 127.0.0.1:7070
```

| option | env | default |
| --- | --- | --- |
| `--listen <addr>` | `BERTH_LISTEN` | `127.0.0.1:7070` |

`berthd` only listens on localhost unless you tell it otherwise.

### API

| method | path | |
| --- | --- | --- |
| `GET` | `/api/health` | version, build target and uptime in seconds |

## Working on the dashboard

```sh
cargo run -p berthd          # API on :7070
npm --prefix web run dev     # Vite on :5173, proxies /api to berthd
```

Set `BERTHD_URL` if `berthd` runs somewhere else. The look (black, red, JetBrains Mono, pixel tiles) lives in `web/src/theme.css`. The tile letters are in `web/src/glyphs.json`, and `node scripts/wordmark.mjs` renders the wordmark and icons in `assets/` from them.

## License

MIT
