# berth.yml

A `berth.yml` describes a project: one or more services that berth builds or pulls, connects and keeps running. `berth up` reads it from the current folder, `berth validate` checks it without deploying.

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/vxnsin/berth/main/schema/berth.schema.json
schema: 1
name: notes
services:
  web:
    build: .
    port: 8080
    health: { http: /health }
    env:
      TITLE: Team notes
    secrets: [SESSION_KEY]
    volumes:
      data: /app/data
    depends_on: [db]
  db:
    image: postgres:17
    port: 5432
    expose: internal
    secrets: [POSTGRES_PASSWORD]
    volumes:
      pg: /var/lib/postgresql/data
```

The first line points editors with the YAML language server (VS Code, Zed, Neovim) at [`schema/berth.schema.json`](../schema/berth.schema.json), so they complete fields and mark mistakes while you type.

## Top level

| field | |
| --- | --- |
| `schema` | always `1` |
| `name` | project name: a-z, 0-9 and `-`, starting with a letter. Each service becomes an app called `<name>-<service>`, at most 40 characters |
| `services` | the services, by name, same rules as `name` |

## Services

Every service has either `image` or `build`.

| field | |
| --- | --- |
| `image` | image to pull, like `postgres:17`. Without a tag berth uses `latest` |
| `build` | folder with a Dockerfile, relative to berth.yml, like `.` or `./api`. As a map: `context`, `dockerfile` (default `Dockerfile`) and `args` for build arguments |
| `auto_update` | `true` installs a newer image as soon as the registry has one under the same tag, `false` never does. Without it `berth images auto` and the dashboard decide. Needs `image` |
| `command` | replaces the image's command. A list runs as is, a string runs through `/bin/sh -c` |
| `port` | port the container listens on |
| `expose` | `local` (default) publishes `port` on `127.0.0.1`. `lan` does the same and gives the service a name in the local network, see below. `internal` publishes nothing; other services of the project still reach it |
| `host_port` | port on `127.0.0.1` for a `local` service. Without it berth picks a free one from 20000 up, which can change with a deploy. A fixed port means a short break on every deploy, since the old container has to leave it first |
| `ports` | more ports to publish, for anything that is not a website: `[1935, "5060:5060/udp"]`, see below |
| `public` | `true` when `ports` should be reachable from the internet; berth then tests them from outside |
| `domains` | host names the proxy forwards to this service, like `[notes.example.com]`, see below. Needs `port` and `expose: local` or `lan` |
| `redirects` | host names that send visitors to the first of `domains`, like `[www.notes.example.com]` |
| `path` | serves a path like `/api` under the names of the project's main service, see below. `strip_path: true` removes it before the service sees the request |
| `login` | asks for user name and password: a map from user name to the secret that holds the password, see below |
| `headers` | response headers the proxy sets, replacing the service's own |
| `env` | environment variables. Numbers and `true`/`false` need no quotes |
| `secrets` | names of variables whose values are stored encrypted in berthd, see below |
| `volumes` | named volumes and the absolute path each is mounted at |
| `health` | `http` is a path; the deploy only counts as done once it answers with 2xx or 3xx. `timeout` in seconds, default 30. Needs `port` and `expose: local` or `lan` |
| `depends_on` | services that are deployed first |
| `resources` | `memory` like `256m` or `1g`, at least `6m`; `cpus` like `0.5` or `2` |

## How services find each other

All services of a project share a network named `berth-<project>`. On it each service is reachable by its service name, so `web` above talks to the database at `db:5432`. Apps outside the project are not on that network.

## Names and domains

berthd has a proxy that serves every published service by name. On the machine berthd runs on, a service answers at `http://<project>-<service>.localhost`. The project's main service also answers at `http://<project>.localhost`: the only published service without a `path`, or the one called `web` or `app`. Browsers resolve `*.localhost` to the machine itself, so nothing needs to be set up.

```yaml
services:
  web:
    build: .
    port: 8080
    domains: [notes.example.com]
    redirects: [www.notes.example.com]
```

With `expose: lan` other devices in your network reach the service at `http://<project>-<service>-berth.local`, and the main service at `http://<project>-berth.local`. This starts once `berth lan on` has opened the harbor to the network. `berth` in these names is the harbor's name and changes with it. Switching between `local` and `lan` does not restart the container.

`domains` adds names of your own. Point their DNS records at the machine and let the proxy listen on a public address (`berthd --edge 0.0.0.0:80`). Or let berth set the records in your Vercel account, see [Domains at Vercel](../README.md#domains-at-vercel). A domain belongs to one service on the whole harbor. `"*.example.com"` stands for every name one level below example.com that no other service has; quote it, because YAML gives `*` a meaning of its own. `redirects` need the same DNS records and send visitors on with a permanent redirect that keeps the path.

The proxy passes the original `Host` header on and sets `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host`.

With `berthd --acme-email you@example.com` every domain gets its own certificate from Let's Encrypt, and HTTP requests to it are sent to HTTPS. Let's Encrypt checks a domain by calling it on port 80, so its DNS record has to point at this machine and port 80 has to be reachable from the internet. `berth domains` shows what each name resolves to, when its certificate ends and what went wrong if there is none.

## More ports

`port` is the one the proxy, domains and the health check use. Servers that speak something other than HTTP, such as RTMP, a game or DNS, list their ports in `ports`:

```yaml
services:
  app:
    image: ghcr.io/vxnsin/tally
    port: 8080
    ports:
      - 1935
      - "8443:443"
      - "5060:5060/udp"
      - "127.0.0.1:9000:9000"
```

An entry is `<host port>:<container port>`, or one number for both, with `/udp` for UDP. **These ports are open to every device that reaches the machine**, whatever `expose` says and whether or not `berth lan` is on. Docker opens them past firewalls such as ufw. Put `127.0.0.1:` in front to keep one on the machine itself. The proxy, `login` and certificates do not cover them.

A host port belongs to one service on the whole harbor. A service with `ports` has a short break on every deploy, since the old container has to leave them first. `port` may be left out for a service that has only `ports`; `expose: internal` and `ports` exclude each other.

With `public: true` berth tests from the internet whether the TCP ports are open and says what to forward in the router when one is closed. It opens nothing itself. The README describes [the check](../README.md#ports-in-your-router).

## Paths, login and headers

```yaml
services:
  web:
    build: .
    port: 8080
    domains: [notes.example.com]
    login:
      alice: ALICE_PASSWORD
    headers:
      X-Frame-Options: DENY
  api:
    build: ./api
    port: 3000
    path: /api
    strip_path: true
```

`path` puts a service under every name of the main service. Here `notes.example.com/api/users` goes to `api` as `/users`, and everything else goes to `web`. Without `strip_path` the service gets the full path. With it, `X-Forwarded-Prefix` carries the removed part. `/api` covers `/api` and everything below it, but not `/apis`; the longest matching path wins. Such a service is as public as the main one, even with `expose: local`.

`login` makes the browser ask for a user name and password before the service sees a request. The passwords are secrets of the project, set with `berth secrets set notes ALICE_PASSWORD`, and a new value counts at once. The login covers every name of the service, and the paths of other services under it unless they have a `login` of their own. Those services' own names stay open. The service does not get the `Authorization` header. Browsers send the password with every request, so use it over HTTPS outside your own network.

`domains`, `redirects`, `path`, `login` and `headers` change without restarting the container.

## Volumes

A volume is called `berth-<project>_<volume>` in Docker. Two services that mount a volume with the same name share it. Volumes stay when a service is removed from berth.yml and when you run `berth down`. `berth down <project> --volumes` removes every volume of the project, including those of services that were removed earlier.

## Secrets

Values of `secrets` never go into berth.yml. Set them once per project:

```sh
berth secrets set notes SESSION_KEY        # asks for the value
echo -n "$VALUE" | berth secrets set notes POSTGRES_PASSWORD
berth secrets notes                        # names and who changed them, never values
```

berthd encrypts each value with ChaCha20-Poly1305. The key is `secrets.key` in its data folder, next to the database; back up both together. `berth up` refuses to deploy while a listed secret has no value. Setting a new value replaces the containers that use it on the next `berth up`.

## Builds

`berth up` packs each build context into a tar archive, leaving out what `.dockerignore` lists, and sends it to berthd. Docker builds the image there and the CLI prints the build output as it arrives. Contexts can be at most 512 MiB.

## Deploying

`berth up` builds what needs building and then deploys every service in `depends_on` order, one after another. If one fails, `berth up` skips the deploys after it and reports the failure. berthd stores the new settings either way, and its regular check every 15 seconds keeps bringing each service to them, like any other app. A service that disappeared from berth.yml is removed. Running `berth up` again without changes leaves the containers alone.

Apps of a project are changed through berth.yml: `berth deploy` and `berth rm` refuse them, while `start`, `stop`, `restart`, `rollback` and `logs` work as for any app.

## From compose.yml, werft.yml or a Dockerfile

`berth new` looks at a folder and writes a berth.yml: from `werft.yml` if there is one, otherwise from `compose.yaml`, `compose.yml`, `docker-compose.yml` or `docker-compose.yaml`, otherwise from a `Dockerfile`, and with none of those it writes a starting point that runs nginx. It asks for the project name (or takes `--name`) and does not overwrite an existing berth.yml without `--force`. When a folder has no berth.yml, `berth up` makes the same translation on the fly and deploys it, so a compose project needs no changes beyond setting its secrets.

Anything without a counterpart in berth is listed, both on the terminal and as comments at the top of the new berth.yml.

### compose.yml

| compose | berth.yml |
| --- | --- |
| `image`, `build` (`context`, `dockerfile`, `args`), `command` | the same fields |
| `ports` | the first TCP port becomes `port` and its published port `host_port`, except host port 80, which is left to berth's proxy; further ports and UDP ports become `ports` when compose names their host port |
| no `ports` | `expose: internal`, with `port` from `expose` if given |
| `environment` | `env`. `${VAR:-default}` takes the default. A value that compose fills in from the shell is listed. |
| `env_file`, and `${VAR}` for a variable in `.env` | `secrets`, with the `berth secrets set` commands to run; values are never copied into berth.yml |
| `volumes` | named volumes keep their name; host folders like `./data` become a named volume, since berth mounts no host folders |
| `depends_on` | the same, as a list |
| `healthcheck` with an `http://localhost…` URL | `health.http`, with a timeout from `start_period`, `interval` and `retries` |
| `deploy.resources.limits`, `mem_limit`, `cpus` | `resources` |
| `deploy.replicas`, `networks`, `privileged`, `entrypoint` and other keys | listed as left out |

Service names are made berth-compatible: `wiki_app` becomes `wiki-app`, and `depends_on` follows.

### werft.yml

| werft.yml | berth.yml |
| --- | --- |
| `name` | `name`; the service is called `app` |
| `questions` of type `password`, `secret: true` or with `generate` | `secrets`; for generated ones berth prints an `openssl rand` command to make a value |
| other `questions` | `env` with their default; a question without a default is listed |
| `config.env` | `env`, with `{{ .werft_shared }}` and `{{ .werft_current }}` as `/app` |
| `shared` | volumes mounted under `/app` |
| `install`, `requires.apt`, `requires.commands` | `Dockerfile.berth`: a base image that matches the commands (Python, Node, Go, Java or Debian), the apt packages, then every install step as `RUN` |
| `runtime: systemd` or `screen` | the start command as `CMD` in `Dockerfile.berth`, with answers as `${VARIABLES}` |
| `runtime: compose` | the compose file it names, translated as above, with werft's secrets filled in |
| `health.http`, `health.timeout` | `health` |
| `source`, `update`, `hooks`, `config.templates`, `health.cmd` | listed as left out |

`berth up` sends `Dockerfile.berth` with the build context even when it is not on disk.

## Exporting

`berth export <name>` prints the berth.yml of a project, or writes one for an app deployed with `berth deploy` (`-o file` saves it). The dashboard shows the same file under "berth.yml" on an app's page. An exported app becomes the service `app` of a project with the app's name, so `berth up` creates `<name>-app`; remove the old app with `berth rm` if the project should replace it.
