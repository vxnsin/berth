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
| `command` | replaces the image's command. A list runs as is, a string runs through `/bin/sh -c` |
| `port` | port the container listens on |
| `expose` | `local` (default) publishes `port` on `127.0.0.1`. `internal` publishes nothing; other services of the project still reach it |
| `host_port` | port on `127.0.0.1` for a `local` service. Without it berth picks a free one from 20000 up and keeps it |
| `env` | environment variables. Numbers and `true`/`false` need no quotes |
| `secrets` | names of variables whose values are stored encrypted in berthd, see below |
| `volumes` | named volumes and the absolute path each is mounted at |
| `health` | `http` is a path; the deploy only counts as done once it answers with 2xx or 3xx. `timeout` in seconds, default 30. Needs `port` and `expose: local` |
| `depends_on` | services that are deployed first |
| `resources` | `memory` like `256m` or `1g`, at least `6m`; `cpus` like `0.5` or `2` |

## How services find each other

All services of a project share a network named `berth-<project>`. On it each service is reachable by its service name, so `web` above talks to the database at `db:5432`. Apps outside the project are not on that network.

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

Apps of a project are changed through berth.yml: `berth deploy` and `berth rm` refuse them, while `start`, `stop`, `restart` and `logs` work as for any app.
