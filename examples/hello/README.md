# hello

Two services: `web` is built from the Dockerfile here and serves `GREETING` on port 8080; `api` runs `traefik/whoami` and is only reachable from `web`, as `http://api`.

```sh
berth secrets set hello TOKEN
berth up examples/hello
```
