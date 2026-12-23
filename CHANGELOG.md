# Changelog

## 0.4.1

- The startup log always says which registry logins were found, or why there are none: no `config.json`
  (volume missing), no login in it, or a credential helper, which is not supported.
- README: how to use the host's Docker login for private images.

## 0.4.0

### Private images

compose-mcp can now pull private images and check them for updates, from ghcr.io, Docker Hub or your own registry. It uses a Docker login you create for it, so there is no new setting and no token in `.env`.

- Works with `image_pull`, `compose_up`, `compose_pull`, `compose_update` and `compose_check_updates`.
- A renewed login works without a restart.
- `compose_check_updates` now tells a missing login from a rejected one, e.g. an expired token.
- The token is never returned or logged, and the file tools refuse `.docker` directories. Use a token that can only read.
- Credential helpers (`credsStore`, `credHelpers`) are not supported.

### Fixed

- An invalid `since` value ending in a multi-byte character (e.g. `5µ`) no longer crashes compose-mcp; it returns an error.

### Upgrading

Run `docker compose pull && docker compose up -d`. No changes to `compose.yaml` are needed unless you want private images. For those, create a login next to the `compose.yaml` of compose-mcp:

```bash
docker --config ./.docker login ghcr.io -u <GITHUB_USER>   # password: the access token
sudo chown -R 1000:10 .docker                              # PUID:PGID from .env
```

Then add the volume to the `compose-mcp` service and run `docker compose up -d`:

```yaml
    volumes:
      - ./.docker:/tmp/.docker:ro
```

Details: [Private images](https://github.com/phischmi/compose-mcp#private-images)

## 0.3.0

### Updates with automatic rollback

- **`compose_check_updates`**: finds containers whose image has a newer version in its registry. Each container is reported as up to date, update available, already pulled, pinned (`image@sha256:…`), built locally, or not checkable (with the reason).
- **`compose_update`**: updates a project safely. It pulls, recreates only the services whose image changed, waits until they run, and watches them for 15 seconds (`verify_seconds`). If a container crashes, restarts or turns unhealthy, it rolls back to the previous images by itself.
- **`compose_rollback`**: switches back to the version from before the last update, e.g. when a problem only shows up later. Calling it again switches forward.
- **`updates` prompt**: checks everything and, after your OK, updates one project at a time.

### Good to know

- The previous image of each updated service is kept as `<image>:compose-mcp-prev-<project>-<service>`. A failed update never touches it.
- Only public images can be checked. Docker Hub counts each check against its anonymous pull limit, so answers are reused for 30 minutes (`refresh: true` asks again).
- compose-mcp does not update itself. Update it by hand with `docker compose pull && docker compose up -d`.

### Upgrading

No changes to `compose.yaml` needed.

## 0.2.0

### New tools

- **`docker_events`**: shows what happened recently: crashes, restarts, OOM kills, health changes and deploys. It reads each container's state (exit code, restart count, OOM, health), which covers any time range, plus Docker's event buffer. That buffer only holds the last 256 events, so the result says how far back it reaches.
- **`disk_usage`**: shows free space where your stacks live and what Docker uses for images, containers, volumes and build cache, including what can be reclaimed, the largest images and volumes, and unused volumes.
- **`port_list`**: lists the host ports used by running containers, to pick a free port for a new service.
- **`compose_env_set`** (admin): sets a variable in a project's `.env`. With `generate: true` it creates a random secret that nobody sees, not even Claude. Values are never read back, existing keys are only replaced with `overwrite: true`, and the previous file is kept as `.env.bak`.
- **`docker_prune`** (admin): removes stopped containers, unused networks or unused volumes. Named volumes are only removed with `all_volumes: true`.

### Safer deploys

- **Port check**: `compose_up` refuses to start a project whose host ports are already used by another project's container, or used twice within the project. `compose_write_file` still writes the file but warns and does not deploy.
- **Diffs**: `compose_write_file` and `file_write` now show what changed, so lines removed by accident are easy to spot.

### Audit log

Every tool call that changes something is logged with the client address, tool, arguments, duration and outcome. Written files also get a diff. File contents and `.env` values are never logged.

    docker logs compose-mcp 2>&1 | grep audit

### Prompts

Ready-made workflows you can pick in your client. In Claude Code they are slash commands such as `/mcp__compose-mcp__health_check`.

- `health_check`: finds unhealthy, crashing or restarting containers and low disk space
- `troubleshoot`: finds out why a project or container misbehaves
- `cleanup`: shows what takes up disk space and proposes a cleanup
- `new_stack` (admin): sets up a new stack in the style of your existing ones, with generated secrets

### Upgrading

Add `SYSTEM: 1` to the socket proxy in your `compose.yaml`. It only allows `/system/df`, which is read-only. Without it, `disk_usage` shows only free space and an estimate.

    socket-proxy:
      environment:
        SYSTEM: 1

Then run `docker compose pull && docker compose up -d`. Run this outside of compose-mcp, because it refuses to restart itself.

## 0.1.0

First release of compose-mcp: a lean MCP server that lets Claude manage Docker and Docker Compose on a home server or NAS, from Claude Code or Claude Desktop.

### Highlights

- **Small and fast:** a `FROM scratch` image with two static binaries (compose-mcp ~4 MB, docker-compose ~45 MB) for **amd64 and arm64**
- **Full Compose support** through the bundled official `docker-compose`: list projects, `ps`, logs, `up`/`down`/`restart`/`pull`, read and write compose files
- **Three tiers:** `read`, `operate` (lifecycle), `admin` (write and delete). Tools above your tier are not offered at all
- **LAN only:** clients outside private networks get a 403 before the token is checked, plus bearer token, `Origin` check and an optional bind IP
- **Socket proxy** in front of the Docker API (no exec, no build) in an internal network without internet access. The container runs as a regular user without capabilities

### Tools

| Tier | Tools |
|---|---|
| `read` | `docker_info`, `container_list`, `container_inspect` (env values redacted), `container_logs`, `container_stats`, `image_list`, `network_list`, `volume_list`, `compose_list_projects`, `compose_ps`, `compose_logs`, `compose_read_file`, `compose_env_keys` |
| `operate` | + `container_start/stop/restart`, `image_pull`, `compose_up` (waits for healthy, `wait: false` for one-shot jobs), `compose_down`, `compose_restart/stop/start/pull` |
| `admin` | + `compose_write_file` (validated, keeps a `.bak`, optional deploy), `container_remove`, `image_remove`, `image_prune`, `compose_down` with `remove_volumes` |

**Granted extra files**, e.g. your Traefik configuration: set `READ_PATHS` / `WRITE_PATHS` in `.env` to get `file_list`, `file_read` and `file_write` (admin). The most specific grant wins, so a single file can stay read-only inside a writable directory. Env files, private keys, `acme*.json` and htpasswd files are never accessible.

**`.env` stays private:** `compose_env_keys` shows only variable names, never values, and lists the variables your compose files need but `.env` lacks.

### Safety nets

- Compose files are validated with `compose config` before they are written
- compose-mcp refuses to stop, restart or remove itself
- Paths are guarded (`..` and symlinks pointing outside are rejected), and only compose files below the configured roots are accessible
- docker-compose runs with a minimal environment, so compose files cannot read compose-mcp's own settings

### Getting started

Copy `compose.yaml` and `.env.example` to your server, then:

```bash
cp .env.example .env    # set STACKS_DIR, COMPOSE_MCP_TOKEN (openssl rand -hex 32), BIND_IP, PUID/PGID
docker compose up -d
claude mcp add --scope user --transport http compose-mcp http://<host-ip>:8765/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

Image: `ghcr.io/phischmi/compose-mcp:0.1.0` (also `:0.1` and `:latest`)

### Known limitations

- Projects with `build:` are not supported. Use prebuilt images
- `admin` (and in practice `operate`) is root-equivalent on the host: a compose file can mount `/` or set `privileged: true`

**License:** MIT
