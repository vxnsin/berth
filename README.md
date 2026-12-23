<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
    <img src="assets/wordmark.svg" alt="berth" width="420">
  </picture>
</p>

berth runs containers on your own machine and keeps them running. You tell it which image to run, or describe a whole project in a `berth.yml`, and berth builds or pulls the images, starts the containers, gives each app a name like `http://web.localhost` and puts them back if a container goes missing. `berthd` is the control plane, a single Rust binary with the dashboard built in. `berth` is the command line. Containers run on Docker. Everyone signs in, and what they may do depends on their role.

<p align="center">
  <img src="assets/dashboard.png" alt="The berth dashboard" width="900">
</p>

## Install

Linux and Raspberry Pi (64-bit), macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/vxnsin/berth/main/install/install.sh | sh
```

Windows 10 and 11, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/vxnsin/berth/main/install/install.ps1 | iex
```

Then create your account:

```console
$ berth init --local

  berthd     http://127.0.0.1:7070              0.7.0
  proxy      http://berth.localhost             ok
  docker     27.5.1 (linux)                     ok

  running   http://127.0.0.1:7070

  create the owner account for this harbor
  email: you@example.com
  password:
  again:

  account    you@example.com                    owner
  token      /home/you/.config/berth/cli.json   saved

$ berth deploy web --image traefik/whoami --port 80
  pull       traefik/whoami                     ok
  create     berth-web                          ok
  start      127.0.0.1:20000                    ok
  check      container keeps running            ok

  deploy done in 4.2s

$ berth ls
NAME                 STATUS      IMAGE                          URL
web                  running     traefik/whoami                 http://web.localhost
```

### What the setup does

| | Linux, Raspberry Pi | macOS | Windows |
| --- | --- | --- | --- |
| programs | `/usr/local/bin` | `/usr/local/bin` or `~/.local/bin` | `%LOCALAPPDATA%\Programs\berth` |
| `berthd` runs as | systemd service, as root | launchd agent of your user | program of your user, from sign-in |
| data | `/var/lib/berth` | `~/Library/Application Support/berth` | `%LOCALAPPDATA%\berth` |
| settings | `/etc/berth/berthd.env` | | environment variables of your user |
| log | `journalctl -u berthd` | `~/Library/Logs/berthd.log` | `%LOCALAPPDATA%\berth\berthd.log` |
| Docker | installs your distribution's package if it is missing | install Docker Desktop, OrbStack or Colima yourself | install Docker Desktop yourself |

It checks the SHA-256 checksum of what it downloads and changes nothing when that is wrong. Running it again updates berth as well; settings, data and containers stay. On a Raspberry Pi whose memory limits are off it adds `cgroup_enable=memory` to `cmdline.txt`, keeps a copy of the file and asks for a reboot. On Linux without systemd it installs the programs and leaves starting `berthd` to you.

```sh
curl -fsSL https://raw.githubusercontent.com/vxnsin/berth/main/install/install.sh | sh -s -- --uninstall
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/vxnsin/berth/main/install/install.ps1))) -Uninstall
```

Uninstalling keeps the data and the containers. `--purge` (`-Purge`) deletes the data too. `--version v0.1.0` installs that release, `--no-docker` leaves Docker alone and `--no-service` only copies the programs.

Every archive carries a build attestation from GitHub: `gh attestation verify berth-x86_64-unknown-linux-musl.tar.gz --repo vxnsin/berth` shows that this repository's workflow built it.

### Keep berth up to date

When there is a newer release, the dashboard's overview shows it with its notes and a button to install it. The command line does the same:

```console
$ berth update
  berth 0.3.0 is out, this is 0.2.1
  https://github.com/vxnsin/berth/releases/tag/v0.3.0

  downloading
  unpacking
  trying the new version
  restarting
  berth 0.3.0 runs
```

`berth update --check` only shows the release. berthd checks the SHA-256 checksum, tries the new version on a copy of its database, swaps the programs and restarts. Containers keep running; the proxy and the dashboard are away for a moment. If the new version stops while starting, the programs and the database from before come back, and `berth update` and the dashboard say why. Updating needs an admin.

berthd asks GitHub once a day whether there is a new release. `BERTH_UPDATE_CHECK=off` turns that off, and `berth update` still works. Version 0.1.0 has no updater, so run the setup command once to get past it.

## How apps run

An app is a name, an image, an optional container port and environment variables. berth keeps what each app should look like in SQLite and compares it with the containers Docker reports:

- A missing container is created again, a stopped one is started, and when the image, port or environment changes, the container is replaced.
- Containers of deleted apps are removed.
- This runs after every change and every 15 seconds.

Container ports are published on `127.0.0.1` only. Without `--host-port`, berth picks a free port from 20000 upward, which can change with a deploy while the proxy runs; the app's name stays. Containers get Docker's `unless-stopped` restart policy, so a crashed process comes back without berth.

Every change runs as a job with steps (`pull`, `create`, `start`, `check`). The CLI prints them as they finish, and the dashboard shows them live. `check` waits until the container has stayed up for two seconds, and gives one that crashes at the start, for example because its database is not ready, twelve seconds to settle. Otherwise the job fails and shows its last log lines.

### Updates and rollback

A deploy starts the new container next to the old one. Once it runs and its `health` path answers, the proxy sends requests to it, and two seconds later the old container stops. WebSockets open at that moment are cut and have to reconnect. Other services of a project find both containers under the service name while the new one is being checked.

The old container stops first, and the app is away while the new one starts, when the app has a volume, a fixed host port or no port at all, or when the proxy is off.

If the new container exits or fails its check, berth removes it, keeps or restarts the old one and puts the app's old settings back. In a project the services after the failed one keep their old version too.

```console
$ berth releases web
RELEASE   IMAGE                              WENT LIVE        CHANGES
2 live    nginx:1.29                         5m ago           image
1         nginx:1.28                         3d ago           

$ berth rollback web
```

A rollback runs the exact image of that release, even if its tag has moved since, with the settings it had. berth names the images of the last ten releases `berth-release/<app>:<n>`, so Docker keeps them, and removes the name of older ones. After `docker image prune -a` such an image can be gone. Secrets keep their current values, and data in volumes is not touched. The next `berth up` deploys what berth.yml says again.

### New images

berth asks the registry of each app every 6 hours whether its tag points to a newer image. That finds a new `postgres:17`, but not that `postgres:18` exists. Nothing is pulled for the check.

```console
$ berth images
APP                  IMAGE                          UPDATE       AUTO
notes-db             postgres:17                    newest       off
web                  nginx:1.29                     available    off

$ berth images update web
$ berth images auto web on
```

The dashboard shows the same on the page of an app and lists new images on the overview. With automatic updates on, berth installs a new image after the check that finds it. `auto_update: true` on a service in berth.yml does the same and wins over the switch.

An update is a deploy: the health check has to pass, the old version stays if it does not, and `berth rollback` goes back. berth tries an image that failed only once by itself. An app you rolled back, or whose image names a digest, does not update by itself. A database can need more than a new image, so read its release notes before you turn this on.

## Projects with berth.yml

A project is a `berth.yml` next to your code. It lists services, each with an image or a Dockerfile to build:

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/vxnsin/berth/main/schema/berth.schema.json
schema: 1
name: notes
services:
  web:
    build: .
    port: 8080
    health: { http: /health }
    secrets: [SESSION_KEY]
    volumes: { data: /app/data }
    depends_on: [db]
  db:
    image: postgres:17
    port: 5432
    expose: internal
    secrets: [POSTGRES_PASSWORD]
    volumes: { pg: /var/lib/postgresql/data }
```

```console
$ berth secrets set notes POSTGRES_PASSWORD
  value for POSTGRES_PASSWORD:
$ berth secrets set notes SESSION_KEY
  value for SESSION_KEY:
$ berth up

build notes-web
  context    14 files, 38.2 KiB                 ok
  │ Step 1/4 : FROM python:3.13-slim
  │ ...
  │ Successfully tagged berth/notes-web:latest
  build      Dockerfile                         ok

deploy notes-db
  pull       postgres:17                        ok
  create     berth-notes-db                     ok
  start      berth-notes-db                     ok
  check      container keeps running            ok

deploy notes-web
  image      5f1c3a9e0b7d                       ok
  create     berth-notes-web                    ok
  start      127.0.0.1:20001                    ok
  check      container keeps running            ok
  health     GET 127.0.0.1:20001/health         ok

notes is up
  http://notes.localhost:7080
  http://notes-web.localhost:7080
```

The services share a network, so `web` reaches the database at `db:5432`. `expose: internal` keeps a service off the host entirely. A service can also sit under a path of another one, like `/api`, ask for a login or set response headers. Secrets are stored encrypted in berthd and never appear in berth.yml or in the API. `berth up` builds and deploys the services in `depends_on` order, removes services that left the file and leaves unchanged ones alone. `berth down notes` removes the project and keeps its volumes unless you add `--volumes`.

A folder with a compose.yml or werft.yml needs no berth.yml: `berth up` translates the file and lists what it had to leave out. `berth new` writes that translation to a berth.yml you can edit, or starts one from a Dockerfile. `berth export` turns any project or app back into a berth.yml.

[docs/berth-yml.md](docs/berth-yml.md) describes every field and how compose and werft fields map, and [examples/hello](examples/hello) is a small project to try. `berth validate` checks a file and names the line of each mistake. Editors with the YAML language server read [schema/berth.schema.json](schema/berth.schema.json) for completion.

### Deploy on every push

```console
$ berth git connect you/shop
  connected  shop from you/shop                 ok
```

berth downloads the repository from GitHub, builds it like `berth up` and runs it. Then it looks at the branch every minute and deploys new commits. It only asks and never gets called, so this works at home behind a router, without an open port or a webhook. The project page in the dashboard has the same under "github", and a new project can start there as well.

A private repository needs a token. `berth git login` asks for a [fine-grained token](https://github.com/settings/personal-access-tokens/new) with `Contents: Read-only` for the repositories berth should read. It is stored encrypted and goes to GitHub only.

The repository needs a `berth.yml`, at the top or in `--folder <folder>`, and `--branch <branch>` picks another branch than the default. If a project of that name runs with other settings, for example a domain you only set on the server, berth lists them and changes nothing. Push them first, or accept the ones from the repository with `--replace`. Submodules and Git LFS files are not part of the download.

A commit that does not build leaves the running version alone, and `berth git` and the dashboard show why. berth tries it again only when you ask with `berth git deploy shop`. After a deploy that you regret, push a revert: `berth rollback` works too, until the next push. `berth git disconnect shop` and `berth down shop` end it.

Whoever can push to the branch decides what runs on your machine, so connecting needs an admin.

## Names instead of ports

`berthd` has a built-in proxy. An app deployed as `blog` opens at `http://blog.localhost`, the project `notes` at `http://notes.localhost` and the dashboard at `http://berth.localhost`. Browsers resolve `*.localhost` on their own, so this works without DNS or a hosts file. When port 80 is taken or needs root, the proxy uses 7080 and the addresses carry that port. `berth ls` and the dashboard show the exact address, and the direct one on `127.0.0.1:<host port>` keeps working.

To use berth from your phone or another computer in the same network, open it with `berth lan on` or in the dashboard:

```console
$ berth lan on
  dashboard  http://berth.local
  address    192.168.1.20
  apps       http://notes-berth.local
             http://notes-web-berth.local
```

berthd announces the name over mDNS itself, so there is nothing to install. `--name hafen` turns it into `hafen.local`, and a full name such as `berth.home.arpa` works when your router resolves it, with apps below it like `notes.berth.home.arpa`. If another machine already is `berth.local`, berthd takes `berth-2.local` and says so. A service gets a name in the network, like `notes-berth.local`, once its berth.yml says `expose: lan`.

While the network is open, berthd listens on the machine's private addresses only, never on a public one. It skips Docker's own networks and tunnels like WireGuard or Tailscale. A VPN that looks like a normal network card counts as local, so check the addresses `berth lan` prints. The connection is plain HTTP, so open it only in a network you trust. The first account can still only be created on the machine itself. Windows may ask once whether berthd may accept connections, and some Linux firewalls need the proxy's port and UDP 5353 opened.

Services in berth.yml can list their own `domains`, such as `notes.example.com`. To serve them to other machines, start the proxy on a public address. With an email address it also gets certificates from Let's Encrypt:

```sh
berthd --edge 0.0.0.0:80 --acme-email you@example.com
```

The email address is your contact at Let's Encrypt, and passing it accepts their [terms of service](https://letsencrypt.org/repository/). Every domain then gets its own certificate, HTTPS runs on port 443 and HTTP requests are redirected there. For this to work, the domain's DNS record has to point at the machine, and ports 80 and 443 have to be reachable from the internet. berthd renews a certificate in the last third of its lifetime. If a renewal fails, the old one stays in use and berthd tries again later. `berth domains` and the app's page in the dashboard show what a name resolves to, when its certificate ends and the CA's error if there is one.

### Ports in your router

At home the router has to forward ports to the machine before the internet reaches them. berth checks that for ports that should be public: 80 and 443 when an app has a domain and the proxy listens beyond this machine, and the `ports` of services with `public: true` in berth.yml. If one is closed, `berth up`, `berth ports`, the dashboard's overview and the log say so:

```console
$ berth ports
PORT         INTERNET   APPS
80/tcp       open       notes-web
1935/tcp     closed     tally-app
  port 1935 is closed from the internet, tried at 203.0.113.7: forward TCP 1935 in your router to 192.168.1.20
```

berth does not change the router. After you did, `berth ports check` or the button in the dashboard looks again; otherwise berth looks every half hour while a port is closed and once a day when it is open.

A port can only be tested from outside, so berthd asks [ifconfig.co](https://ifconfig.co), which connects back to the address the question came from. The service learns your public IP address and the port number. It is asked at most once a minute, over IPv4, and only when a port should be public. `BERTH_PORT_CHECK=off` turns this off. UDP ports cannot be tested this way. An app behind a tunnel or a CDN needs no open port, so a closed one is fine there.

### Domains at Vercel

berth can set the DNS records itself for domains whose nameservers are Vercel's. Create a token at [vercel.com/account/tokens](https://vercel.com/account/tokens), then connect it on the dashboard's "domains" page or here:

```console
$ berth dns connect
  Vercel token:
  account    vercel, default team
  address    not set; run `berth dns address <ip>` or `berth dns address auto`

ZONE                             RECORDS
example.com                      manual

$ berth dns address auto
$ berth dns auto example.com on
```

The address is what the records point at: `auto` for the machine's public IP, a fixed IP, or a host name such as a dynamic DNS name. From then on every domain of an app below `example.com` gets its A, AAAA or CNAME record, and loses it when the app or the domain is removed. Domains you leave on manual are never touched.

With `auto` the records follow a home connection whose IP changes. berthd looks up the public IPv4 when it starts and every five minutes, and when it is a new one, it updates the records it created in automatic zones. They have a TTL of 60 seconds, so visitors find the new address soon after. Every change is in the audit log. If the lookup fails or brings no public address, the records keep the last one, `berth dns` and the dashboard show a warning, and berthd tries again every minute. `berth dns address auto` also looks right away when it is on already.

berthd asks [api.ipify.org](https://www.ipify.org), which sees the IP and nothing else. `BERTH_IP_SERVICE` names another service that answers with the caller's IPv4 as plain text. Behind CGNAT or DS-Lite such a service sees your provider's address, and records that point there do not lead to you; `berth ports` shows whether the internet reaches the machine.

berth only changes and deletes records it created. If a name already has another record, or a Vercel project uses it, berth leaves it alone and says so in `berth domains` and the dashboard. `berth dns replace <domain>` then points the name at berth. If you edit one of berth's records at Vercel, it counts as yours from then on. `berth dns disconnect` deletes the token and leaves the records.

With `--acme-email`, domains in an automatic zone prove their ownership through a DNS record instead of a call on port 80. That also gives certificates to machines the internet cannot reach, and to wildcards: `domains: ["*.example.com"]` answers every name one level below example.com that no other app has. The token is stored encrypted and never shown again. Vercel tokens can do anything their account can, so limit it to one team and give it an end date.

The `.localhost` names still answer only on the machine itself, and the dashboard only there and in the opened local network. WebSockets and streamed responses pass through.

You can also keep a TLS proxy of your own in front of berth, on the same machine. Its `X-Forwarded-Proto` reaches the app. Have it send `X-Forwarded-For` (Caddy and Traefik do, nginx needs `proxy_set_header`): berth uses that header to keep the `.localhost` names and the dashboard closed to visitors who come through it.

## Accounts

The first account is created on the machine `berthd` runs on, by `berth init --local` or the setup page in the dashboard. It becomes the owner. Everyone after that joins through an invite link.

| role | may |
| --- | --- |
| owner | everything, including making or removing other owners |
| admin | invite people, change roles below owner, read the audit log, revoke anyone's token |
| developer | deploy, start, stop, restart and delete apps, run `berth up` and `down`, set secrets, read logs |
| viewer | see apps, projects, jobs and the names of secrets |

There is always at least one owner. Passwords need 10 characters and are stored as Argon2id hashes. After five wrong sign-ins for an email or address, berthd waits 15 seconds before the next try, and twice as long after every further miss, up to 15 minutes.

Two-factor sign-in uses codes from an authenticator app (TOTP). Turning it on shows ten one-time recovery codes. Each code works once.

The dashboard keeps you signed in with an `HttpOnly`, `SameSite=Strict` cookie that ends after 30 days without use. Changes through a cookie must come from the dashboard's own origin. You can see your sessions with device and address, and sign out of the others.

The CLI and scripts use API tokens. A token has scopes (`read`, `deploy`, `delete`, `admin`) and an optional expiry. It can never do more than its owner's role allows, and a token can only create tokens with its own scopes or fewer. `berth login` creates one for this machine and saves it in `~/.config/berth/cli.json` (`%APPDATA%\berth` on Windows, `~/Library/Application Support/berth` on macOS). berthd only stores a SHA-256 of each token, session and invite.

The audit log records sign-ins, failed sign-ins, builds, deploys, `berth up` and `down`, start and stop, deletes, secret changes, DNS settings, updates of berth, role changes, invites and tokens, with who did it, how (dashboard or which token) and from which address.

## Commands

| command | |
| --- | --- |
| `berth init --local` | start `berthd` in the background if it is not running, check Docker and create the owner on a new harbor (`--email <e>`) |
| `berth login`, `logout` | sign in and save a token for this `berthd`, or revoke it |
| `berth whoami` | your account, role and the scopes of the token in use |
| `berth status` | `berthd` version, data directory, proxy address and Docker engine |
| `berth deploy <name> --image <image>` | create or update an app and run it. Options: `--port <n>`, `--host-port <n>`, `--domain <name>` (repeatable, `none` removes them all) and `-e KEY=VALUE` (repeatable) |
| `berth ls` | apps with status and address |
| `berth validate [folder]` | check a berth.yml (`-f <file>` for another name) and print `file:line:column` for each problem |
| `berth new [folder]` | write a berth.yml from werft.yml, a compose file or a Dockerfile. `--name <n>`, `--force` to overwrite |
| `berth up [folder]` | build and deploy the project in berth.yml, or in a compose.yml or werft.yml when there is no berth.yml, printing build output and every step |
| `berth export <name>` | print the berth.yml of a project or app, `-o <file>` to save it |
| `berth down <project>` | remove a project's apps and network, `--volumes` for its volumes too |
| `berth secrets <project>` | names of a project's secrets. `set <project> <KEY>` asks for the value or reads it from stdin (`--value <v>` also works), `rm <project> <KEY>` |
| `berth lan` | whether the local network reaches the dashboard and apps. `on` opens it (`--name <name>` for another name than berth.local), `off` closes it |
| `berth tui` | watch and control apps in the terminal |
| `berth completions install [shell]` | complete commands and names with Tab |
| `berth git` | projects that deploy from GitHub. `connect <owner/repo>` with `--branch <b>`, `--folder <f>` and `--replace`, `deploy <project>` for the newest commit now, `disconnect <project>`, `login` asks for a token or takes `BERTH_GITHUB_TOKEN`, `logout` deletes it |
| `berth images` | which apps have a newer image. `check` asks the registries now, `update <app>` or `update --all` installs, `auto <app> on` or `off` switches automatic updates |
| `berth ports` | whether the internet reaches the ports that should be public, and what to forward in the router. `check` looks again |
| `berth domains` | domains with their app, certificate and what they resolve to. `retry <domain>` does not wait for the next attempt after a failure |
| `berth dns` | the Vercel account and its domains. `connect [--team <t>]` asks for the token or takes `BERTH_VERCEL_TOKEN`, `address auto` or `<ip or host>`, `auto <zone> on` or `off`, `replace <domain>`, `disconnect` (admins) |
| `berth update` | install the newest release of berth on this harbor, `--check` only shows it (admins) |
| `berth start`, `stop`, `restart <name>` | change whether an app runs |
| `berth releases <name>` | the last ten versions that ran, when, and what changed |
| `berth rollback <name> [--to <n>]` | go back to the version before, or to release `n` |
| `berth rm <name>` | delete an app and its container |
| `berth logs <name>` | container output, `-f` to follow, `--tail <n>` for more or less history |
| `berth tokens` | your API tokens. `create <name> --scope deploy --expires 30d`, `rm <id>`, `--all` for everyone's (admins) |
| `berth users` | accounts on this harbor. `role <email> <role>`, `rm <email>` (admins) |
| `berth invite <role>` | print a one-time sign-up link, `--days <n>` (1 to 30, default 7) and `--note <text>` (admins) |
| `berth audit` | the audit log, filtered with `--action app`, `--actor <email>`, `--limit <n>` (admins) |

`berth` talks to `http://127.0.0.1:7070`. Use `--url` or `BERTH_URL` for another address. `BERTH_TOKEN` replaces the saved token, and `BERTH_PASSWORD` answers the password prompt, which helps in scripts.

### In the terminal

`berth tui` shows all apps with their status and, for the chosen one, live logs, releases, the latest job and its addresses. Keys start, stop, restart, update and roll back; berth asks before an app goes away. `?` lists the keys.

`berth completions install` sets up completion for your shell: Bash, Zsh, Fish or PowerShell. Tab then completes commands and options, and also your apps, projects, releases, secrets and domains, which berth asks from `berthd`. It adds one line to the startup file of the shell, or a file in Fish's completion folder. `berth completions <shell>` prints the script instead.

In a terminal the output has colors and a spinner while berth waits. Pipes and files get plain text, and `NO_COLOR=1` turns colors off everywhere.

## Dashboard

Open the address `berthd` listens on and sign in. The overview shows `berthd`, the Docker engine and all apps, with the services of each project grouped under it. A project page shows its services, its berth.yml and its secrets, where you can set or remove values, and takes the project down. Each app has a page with its address, environment, volumes, limits, its berth.yml, the latest job with build output and live logs, its releases with a button to roll back, plus start, stop, restart, edit and delete. Apps of a project are changed through berth.yml, so they have no edit or delete. "new app" deploys an image from the browser. Buttons your role does not allow are hidden. Under your name you change your profile and password, turn on two-factor sign-in, see your sessions and manage your tokens. "domains" lists every domain with its certificate and DNS record, and connects a Vercel account. Admins also get "team" (people, roles, invite links, all tokens) and "audit".

The look (black, red, JetBrains Mono, pixel tiles) lives in `web/src/theme.css`. The tile letters are in `web/src/glyphs.json`, and `node scripts/wordmark.mjs` renders the wordmark and icons in `assets/` from them.

Variables show their names only, because a value can be a password. "show values" asks for the password of your account and hides them again after two minutes; berth.yml files open the same way. The API never sends values with the apps, viewers cannot open them, and the audit log notes who did. `berth export` prints them for a token with the `deploy` scope. For passwords, `secrets` are the better place: berth stores them encrypted and shows them to nobody.

## berthd

```sh
berthd --listen 127.0.0.1:7070 --edge 127.0.0.1:80 --data /path/to/data
```

| option | env | default |
| --- | --- | --- |
| `--listen <addr>` | `BERTH_LISTEN` | `127.0.0.1:7070` |
| `--edge <addr>` | `BERTH_EDGE` | `127.0.0.1:80`, or `127.0.0.1:7080` when that is not available. `off` runs without the proxy |
| `--acme-email <email>` | `BERTH_ACME_EMAIL` | none; setting it turns on HTTPS for domains |
| `--edge-tls <addr>` | `BERTH_EDGE_TLS` | port 443 on the address of `--edge` |
| `--acme-directory <url>` | `BERTH_ACME_DIRECTORY` | Let's Encrypt; any CA that speaks ACME with HTTP-01 works |
| `--acme-ca-root <file>` | `BERTH_ACME_CA_ROOT` | system roots; PEM file for a private CA |
| `--data <dir>` | `BERTH_DATA` | `~/.local/share/berth`, `~/Library/Application Support/berth` on macOS, `%LOCALAPPDATA%\berth` on Windows |
| | `BERTH_GIT_CHECK` | `60`, seconds between looks at connected repositories; `off` leaves it to `berth git deploy` |
| | `BERTH_IMAGE_CHECK` | `off` stops the regular look for newer images, and automatic updates with it |
| | `BERTH_IP_SERVICE` | `https://api.ipify.org`; answers with the public IPv4 for `berth dns address auto` |
| | `BERTH_PORT_CHECK` | `off` stops the check of public ports from outside; a URL replaces `https://ifconfig.co/port` with a service that answers the same way |
| | `BERTH_UPDATE_CHECK` | `off` stops the daily look for a new release |

The data directory holds `berth.db` and `secrets.key`, the key that encrypts secrets and the private keys of certificates (ChaCha20-Poly1305). Back them up together: neither can be read without the key.

The API and dashboard port (`--listen`) speaks plain HTTP. On anything but a loopback address berthd warns at startup, because passwords and tokens would cross the network unencrypted; put a TLS proxy in front first. Docker is found through `DOCKER_HOST`, otherwise the local socket or named pipe.

### API

Every route except `/api/health`, `/api/auth/*` and the invite lookup needs either the session cookie or `Authorization: Bearer <token>`.

| method | path | |
| --- | --- | --- |
| `GET` | `/api/health` | version, proxy address and Docker engine, plus the data directory when signed in |
| `GET` | `/api/auth/state` | whether the harbor still needs its first account, and who you are |
| `POST` | `/api/auth/setup`, `/api/auth/login` | `{"email", "password", "code", "token_name"}`: with `token_name` the answer holds a new API token, otherwise it sets the cookie |
| `POST` | `/api/auth/logout` | ends the session or revokes the token in use |
| `GET` | `/api/apps` | all apps with status |
| `POST` | `/api/apps` | create or update: `{"name", "image", "port", "host_port", "env", "domains"}`, answers `202` with the job id |
| `GET`, `DELETE` | `/api/apps/{name}` | one app, or delete it |
| `POST` | `/api/apps/{name}/start`, `stop`, `restart` | |
| `GET` | `/api/apps/{name}/releases` | versions that ran, newest first |
| `POST` | `/api/apps/{name}/rollback` | `{"to": 3}`, or no body for the version before |
| `GET` | `/api/apps/{name}/logs?follow=true&tail=200` | container output as a text stream |
| `GET` | `/api/apps/{name}/export`, `/api/projects/{name}/export` | the app as berth.yml: its project's file, or one written from the app. Needs a token with `deploy` |
| `POST` | `/api/apps/{name}/reveal`, `/api/projects/{name}/reveal` | `{"password"}` of the signed-in account answers with the variables and the berth.yml |
| `POST` | `/api/builds?project=&service=&dockerfile=&args=` | a tar of the build context as the body (up to 512 MiB); answers `202` with the build job, whose `output` holds the build log |
| `GET` | `/api/projects`, `/api/projects/{name}` | projects with their apps, one project |
| `PUT` | `/api/projects/{name}` | `{"file", "builds": {"web": <job id>}}` validates the file and deploys it; answers `202` with one job per service |
| `DELETE` | `/api/projects/{name}?volumes=true` | take a project down |
| `GET` | `/api/secrets/{project}` | secret names, who set them and when |
| `PUT`, `DELETE` | `/api/secrets/{project}/{key}` | `{"value"}` sets a secret, `DELETE` removes it |
| `GET`, `PUT` | `/api/lan` | name and addresses in the local network; `{"on": true, "name": "berth"}` changes it (admins) |
| `GET` | `/api/domains` | domains with DNS addresses, certificate state, end date and last error |
| `POST` | `/api/domains/{domain}/retry` | try again now instead of waiting after a failure |
| `POST` | `/api/domains/{domain}/replace` | `{"conflict"}`, the text `/api/domains` showed: replace the record that is in the way (admins) |
| `GET`, `POST` | `/api/git` | connected repositories; `{"repo", "branch", "folder", "replace"}` connects one and deploys it (admins) |
| `POST`, `DELETE` | `/api/git/{project}/deploy`, `/api/git/{project}` | deploy the newest commit, and disconnect (admins) |
| `PUT`, `DELETE` | `/api/git/token` | `{"token"}` saves a GitHub token, `DELETE` removes it (admins) |
| `GET` | `/api/images` | images of apps and whether the registry has a newer one; `POST /api/images/check` asks again |
| `POST` | `/api/apps/{name}/update` | install the newer image; answers `202` with a job, `409` when there is none |
| `PUT` | `/api/apps/{name}/auto-update` | `{"on"}` switches automatic updates |
| `GET` | `/api/ports` | ports that should be public and whether the internet reaches them; `POST /api/ports/check` looks again |
| `GET`, `POST` | `/api/update` | the running version, a newer release and the progress of an update; `{"version"}` starts one (admins) |
| `POST` | `/api/update/check` | ask GitHub for the newest release now (admins) |
| `GET` | `/api/dns` | the Vercel connection, the address for records and the zones |
| `PUT`, `DELETE` | `/api/dns/vercel` | `{"token", "team"}` connects an account, `DELETE` forgets it (admins) |
| `PUT` | `/api/dns/address`, `/api/dns/zones/{zone}` | `{"address"}`, `auto` to follow the public IP, and `{"auto": true}` (admins) |
| `GET` | `/api/jobs`, `/api/jobs/{id}` | recent jobs, their steps and build output |
| `GET` | `/api/events` | server-sent events: `apps` when something changed, `job` on every job update |
| `PATCH` | `/api/account` | your name and email |
| `POST` | `/api/account/password`, `/api/account/totp/{setup,enable,disable}` | password and two-factor sign-in (dashboard sessions only) |
| `GET`, `DELETE` | `/api/account/sessions`, `/api/account/sessions/{id}` | your sessions; `DELETE` on the list signs out all others |
| `GET`, `POST`, `DELETE` | `/api/tokens`, `/api/tokens/{id}` | API tokens: `{"name", "scopes", "expires_days"}`; the secret is only in the `POST` answer |
| `GET`, `PATCH`, `DELETE` | `/api/users`, `/api/users/{id}` | accounts and their roles (admins) |
| `GET`, `POST`, `DELETE` | `/api/invites`, `/api/invites/{id}` | invite links (admins) |
| `GET`, `POST` | `/api/invites/lookup/{token}`, `/api/invites/accept` | what an invite is for, and joining with it |
| `GET` | `/api/audit?action=app&actor=…&before=…&limit=…` | the audit log, newest first (admins) |

## Platforms

Every push is built in CI for these targets, and the ones not marked "build only" also start `berthd` and answer `/api/health`:

| target | |
| --- | --- |
| `x86_64-unknown-linux-musl` | Linux x64, static |
| `aarch64-unknown-linux-musl` | Linux arm64, static, for Raspberry Pi 4 and 5 with a 64-bit OS |
| `x86_64-pc-windows-msvc` | Windows x64 |
| `aarch64-apple-darwin` | macOS on Apple silicon |
| `x86_64-apple-darwin` | macOS on Intel (build only) |

`scripts/e2e.sh` runs the whole app lifecycle against a real Docker engine on Linux in CI, signed in through the CLI, and checks that nothing works without a token and a read-only token cannot deploy. The setup scripts run on Ubuntu (x64 and arm64), macOS and Windows, twice in a row and then uninstalling, and on Debian, Fedora, Arch and Alpine containers. The binaries of each run are attached to it as artifacts.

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
