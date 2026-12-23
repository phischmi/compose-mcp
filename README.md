# compose-mcp

A lean MCP server for Docker and Docker Compose, written in Rust.
Made to run locally on a home server or NAS and to be used from Claude Code and Claude Desktop.

- **Image:** `FROM scratch` for amd64 and arm64, with just two static binaries: compose-mcp (~4 MB) and docker-compose (~45 MB)
- **Transport:** Streamable HTTP (`/mcp`, stateless) with a bearer token, LAN only; stdio as an alternative
- **Compose:** full support through the bundled official `docker-compose`
- **Guarded:** permission tiers, socket proxy, path guard, protection against shutting itself down
- **Extra files:** grant single files or directories, e.g. your Traefik configuration
- **Updates:** checks registries for newer images and updates with an automatic rollback
- **Audit log:** every change is logged with client, arguments and a diff of written files
- **Prompts:** ready-made workflows such as a health check or setting up a new stack

## Tools

| Tier | Tools |
|---|---|
| `read` | `docker_info`, `container_list`, `container_inspect` (env values redacted), `container_logs` (tail/since/grep), `container_stats`, `image_list`, `network_list`, `volume_list`, `compose_list_projects`, `compose_ps`, `compose_logs`, `compose_read_file`, `compose_env_keys` (names in `.env`, never values, plus variables the compose files miss), `docker_events` (crashes, restarts, OOM kills, health changes), `disk_usage` (free space, images/volumes/containers/build cache, reclaimable), `port_list` (host ports in use), `compose_check_updates` (newer images in the registry); with granted paths: `file_list`, `file_read` |
| `operate` | + `container_start/stop/restart`, `image_pull`, `compose_up` (checks host ports first, waits for healthy, `wait: false` for one-shot jobs), `compose_down`, `compose_restart/stop/start/pull`, `compose_update` (update with automatic rollback), `compose_rollback` |
| `admin` | + `compose_write_file` (validated with `compose config`, checks host ports, shows a diff, keeps a `.bak`, can deploy right away), `compose_env_set` (sets or generates `.env` values without showing them), `container_remove`, `image_remove`, `image_prune`, `docker_prune` (stopped containers, unused networks or volumes), `compose_down` with `remove_volumes`; with write grants: `file_write` (shows a diff, keeps a `.bak`) |

Each tier includes the ones before it. Tools of higher tiers are not offered at all.

**What happened?** `docker_events` combines two sources. The state of each container (start
and finish time, exit code, restart count, OOM kill, health) covers any time range. Docker's
event buffer adds the details, but it only holds the last 256 events and is cleared when Docker
restarts. Health checks alone produce three events per probe, so on a typical home server the
buffer often reaches back only minutes or hours; the result says how far.

**Port check:** `compose_up` refuses to start a project whose host ports are already published
by a container of another project, or published twice within the project. `compose_write_file`
writes the file anyway (it is valid) and warns, but does not deploy. Only ports published by
Docker are known: ports the host itself uses (NAS web interface, SSH, SMB) and containers with
`network_mode: host` are not visible.

**Disk usage** needs `SYSTEM: 1` in the socket proxy (only `/system/df`, read-only) for exact
numbers. Without it, `disk_usage` shows free space and an estimate from the image list.

## Updates

- **`compose_check_updates`** compares the image each container runs with the newest one in
  its registry. Results: `up_to_date`, `update_available`, `update_pulled` (newer image
  already pulled, container not recreated yet), `pinned` (`image@sha256:…`, never updated),
  `local_image` (built or loaded locally) and `unknown` (with the reason).
- **`compose_update`** updates one project: it pulls, recreates only the services whose image
  changed, waits until they run (healthy), and watches them for `verify_seconds` (default 15).
  If compose fails, or a container crashes, restarts or turns unhealthy in that time, it rolls
  back to the previous images by itself.
- **`compose_rollback`** switches services back to the image they ran before the last
  successful update, e.g. when a problem shows up only later. Calling it again switches
  forward. To stay on the old version, pin it in the compose file; otherwise the next update
  brings the new one back.

Good to know:

- The previous image of each updated service is kept under the tag
  `<image>:compose-mcp-prev-<project>-<service>` (one per service; `image_prune` with
  `all_unused` removes it). A failed update leaves the earlier kept image untouched.
- Private images need a registry login, see [Private images](#private-images).
- Every check asks the registry once per image, and Docker Hub counts that against its pull
  limit (higher with a login). Answers are therefore reused for 30 minutes (`refresh: true`
  asks again).
- compose-mcp does not update itself: run `docker compose pull && docker compose up -d` for
  it by hand.

## Prompts

compose-mcp offers MCP prompts: ready-made workflows you pick in the client (in Claude Code
they appear as slash commands, e.g. `/mcp__compose-mcp__health_check`).

| Prompt | Tier | What it does |
|---|---|---|
| `health_check` | all | Looks for unhealthy, crashing or restarting containers, OOM kills and low disk space, and reports problems with causes and fixes |
| `troubleshoot` | all | Finds out why a project or container misbehaves (`target`, optional `symptom`) |
| `updates` | all | Checks for image updates and, after your OK, updates project by project with `compose_update` (read tier: only reports) |
| `cleanup` | all | Shows what takes up disk space and proposes a cleanup; cleans up after your OK in the admin tier |
| `new_stack` | admin | Sets up a new stack (`app`, optional `notes`) in the style of your existing ones, with generated secrets in `.env` |

All prompts tell Claude to ask before changing anything.

## Secrets in .env

`compose_env_set` writes a single variable into a project's `.env`, so Claude can set up a new
stack without you editing files by hand:

- `generate: true` creates a random 32-character secret (16–128 with `length`). It goes straight
  into `.env`; neither Claude nor the log ever sees it.
- `value` sets a plain value such as a port or time zone. Values are never read back.
- An existing variable is only replaced with `overwrite: true`. Careful with passwords a
  service already initialized its data with: changing only `.env` locks the service out.
- The previous file is kept as `.env.bak`; a new `.env` is created with mode `0600`.
- Containers pick up the change on the next `compose_up` (they are recreated).

## Installation

You only need `compose.yaml` and `.env.example`. The image comes prebuilt from ghcr.io.

```bash
# copy compose.yaml and .env.example to e.g. /volume1/docker/compose-mcp
cd /volume1/docker/compose-mcp
cp .env.example .env
openssl rand -hex 32        # → put it into .env as COMPOSE_MCP_TOKEN
# adjust STACKS_DIR, BIND_IP, PUID/PGID in .env
docker compose up -d
docker logs compose-mcp        # "compose-mcp … ready", tool count, detected roots
```

Update: `docker compose pull && docker compose up -d`. Run this outside of compose-mcp: it refuses
to restart itself.

To build the image yourself, replace the `image:` line in `compose.yaml` with `build: .`.

**Mount paths 1:1:** `STACKS_DIR` is mounted into the container under the same path as on the host.
Only then do `working_dir` from the compose labels and relative bind mounts (`./data`) of the managed
projects match. Projects outside `STACKS_DIR` are listed (`managed: false`) but cannot be controlled.

## Private images

compose-mcp can pull and check images from private registries (ghcr.io, Docker Hub, your own). It
uses Docker's own login file, which has to be mounted into the container. Either create a login just for
compose-mcp (recommended: it only gets this one token) or use the host's.

**Own login**, next to the `compose.yaml` of compose-mcp:

```bash
cd /volume1/docker/compose-mcp
docker --config ./.docker login ghcr.io -u <GITHUB_USER>   # password: the access token
sudo chown -R 1000:10 .docker                              # PUID:PGID from .env
```

Then enable the volume in `compose.yaml` and run `docker compose up -d`:

```yaml
      - ./.docker:/tmp/.docker:ro
```

**The host's login**, if you already ran `docker login` there: mount that directory instead.

```yaml
      - /home/<USER>/.docker:/tmp/.docker:ro
```

- Mount the directory, not just `config.json`: `docker login` replaces the file, and the container would
  keep seeing the old one.
- The file is usually only readable by its owner, so it must belong to `PUID`. A login made with
  `sudo docker login` is in `/root/.docker` and belongs to root: log in again without `sudo` as the
  `PUID` user.
- compose-mcp gets every login in that file, with all rights of those tokens.

In both cases, `docker logs compose-mcp` now shows `Registry logins: ghcr.io`. If the line is missing,
the container sees no `config.json` or no token in it (see credential helpers below).

- **Token:** use one that can only read. GitHub: a classic personal access token with just
  `read:packages`. Docker Hub: an access token with "Read-only" (`docker login -u <USER>`, without a
  registry name).
- Repeat the `docker login` for more registries or when a token expires. No restart needed.
- The login is used by `compose_pull`, `compose_up`, `compose_update`, `image_pull` and
  `compose_check_updates`, and only sent to the registry it belongs to.
- The token is stored base64-encoded, not encrypted. compose-mcp never returns or logs it, and the
  file tools refuse `.docker` directories.
- Credential helpers (`credsStore`, `credHelpers`) do not work inside the container.

## Granting extra files (e.g. Traefik)

Besides compose files, Claude can read and write files you grant explicitly. Set them in `.env`,
several separated by `:`. A directory covers everything below it.

```bash
READ_PATHS=/volume1/docker/traefik/traefik.yml   # read only
WRITE_PATHS=/volume1/docker/traefik/dynamic      # read and write (admin tier)
```

- The most specific grant wins: a file or subdirectory in `READ_PATHS` stays read-only inside a
  directory in `WRITE_PATHS`. If the same path is in both lists, read-only wins.

  ```bash
  WRITE_PATHS=/volume1/docker/traefik/dynamic
  READ_PATHS=/volume1/docker/traefik/traefik.yml:/volume1/docker/traefik/dynamic/tls.yml
  ```

- The paths must be visible in the container under the same path: below `STACKS_DIR`, or add a
  1:1 volume in `compose.yaml`. The files must be writable for `PUID`/`PGID`.
- Env files, private keys (`*.key`, `*.pem`, …), `acme*.json` and htpasswd files are never
  accessible, not even inside a granted directory or through a symlink.
- Compose files cannot be written this way; `compose_write_file` validates them.
- Files are written in place, so a file bind-mounted on its own (e.g. `traefik.yml`) stays in sync
  with the container that uses it.
- Traefik reloads its dynamic configuration by itself, but only for files directly in the watched
  directory. Changes to the static configuration need a restart of the Traefik container.
- Secrets written directly into granted files (e.g. inline basic auth users) are readable.

## Connecting clients

**Claude Code**

```bash
claude mcp add --scope user --transport http compose-mcp http://192.168.1.10:8765/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

**Claude Desktop** (`claude_desktop_config.json`, bridged through `mcp-remote`)

```json
{
  "mcpServers": {
    "compose-mcp": {
      "command": "npx",
      "args": ["-y", "mcp-remote", "http://192.168.1.10:8765/mcp",
               "--allow-http", "--header", "Authorization:${AUTH_HEADER}"],
      "env": { "AUTH_HEADER": "Bearer <TOKEN>" }
    }
  }
}
```

**stdio as an alternative** (no HTTP, e.g. over SSH): `docker exec -i compose-mcp /compose-mcp stdio`

## Configuration (env)

| Variable | Default | Meaning |
|---|---|---|
| `COMPOSE_MCP_TIER` | `operate` | `read`, `operate` or `admin` |
| `COMPOSE_MCP_TOKEN` / `COMPOSE_MCP_TOKEN_FILE` | – | Required for HTTP (≥ 24 characters) |
| `COMPOSE_MCP_COMPOSE_ROOTS` | – | Allowed project directories, several separated by `:` |
| `COMPOSE_MCP_READ_PATHS` | – | Extra files/directories readable by Claude, separated by `:` (`READ_PATHS` in `.env`) |
| `COMPOSE_MCP_WRITE_PATHS` | – | Extra files/directories also writable in the admin tier (`WRITE_PATHS` in `.env`) |
| `COMPOSE_MCP_LISTEN` | `0.0.0.0:8765` | Address and port |
| `COMPOSE_MCP_ALLOWED_NETS` | private networks | Comma-separated client networks (CIDR), e.g. `192.168.1.0/24`. Default: `10/8`, `172.16/12`, `192.168/16`, link-local, IPv6 ULA. Loopback is always allowed. Add VPNs such as Tailscale (`100.64.0.0/10`) if needed. Rejected addresses are logged |
| `COMPOSE_MCP_ALLOWED_HOSTS` | empty (off) | Comma-separated allowed `Host` headers |
| `COMPOSE_MCP_COMPOSE_TIMEOUT_SECS` | `600` | Maximum run time of a compose command |
| `COMPOSE_MCP_MAX_OUTPUT_BYTES` | `65536` | Output is truncated, keeping the end |
| `COMPOSE_MCP_LOG` | `info,rmcp=warn` | tracing filter |
| `DOCKER_CONFIG` | `/tmp/.docker` in the image | Directory with the `config.json` that holds registry logins |
| `DOCKER_HOST` | Unix socket | the socket proxy in the compose setup |

## Security: what is protected and what is not

- **LAN only:** Requests from addresses outside `COMPOSE_MCP_ALLOWED_NETS` get a 403, before the token is checked. The port only listens on `BIND_IP`. Requests with an `Origin` header (browsers) are rejected.
- **Token:** HTTP does not start without a token. Do not expose the port through a reverse proxy.
- **Container:** runs as a regular user, without capabilities (`cap_drop: ALL`), with `no-new-privileges` and a read-only filesystem. The socket proxy sits in an internal network without internet access.
- **Socket proxy:** blocks `exec`, `build`, swarm and secrets. `DISTRIBUTION: 1` lets the Docker engine look up image digests in registries (update check). `SYSTEM: 1` only opens `/system/df` (disk usage, read-only). For `read`, set `POST: 0` so the API is read-only at the proxy level, too.
- **Limit of the proxy:** Whoever may create containers (`operate`/`admin` with compose) is effectively root on the host. A compose file can mount `/` or set `privileged: true`. So `admin` means "Claude may do anything".
- **Path guard:** Reading and writing only for `compose*.y(a)ml`/`docker-compose*.y(a)ml` below the roots. `..` is rejected, symlinks are resolved and checked. `.env` cannot be read; `compose_env_set` (admin) can only write single variables into it.
- **Limit of the path guard:** Secrets written directly into compose files are visible through `compose_read_file`. Keep secrets in `.env`: `compose_env_keys` only shows the names.
- **Environment:** docker-compose only gets the variables it needs (`PATH`, `HOME`, `DOCKER_*`, `TZ`), so a compose file cannot interpolate compose-mcp's own settings such as its token.
- **Registry logins:** optional, read from a mounted Docker `config.json` that only compose-mcp and docker-compose see. In the `admin` tier this is no hard limit (see above): whoever may write compose files can mount any host file. Use read-only tokens.
- **Self-protection:** `down`/`stop`/`restart`/`remove`/`force-recreate` on compose-mcp itself is refused.
- **Audit log:** every tool call that changes something is logged with the target `audit`: client address, tool, arguments, duration and outcome. File contents are replaced by their size and `.env` values by `***`. Written compose files and granted files also get a log line with the diff, so secrets written directly into such files end up in the log. Show it with `docker logs compose-mcp 2>&1 | grep audit`.
- **Image builds:** projects with `build:` are not supported (`BUILD: 0`). Use a prebuilt image, e.g. from ghcr.io.

## Releases

Raise `version` in `Cargo.toml` (and `Cargo.lock`) and add a `## X.Y.Z` section to `CHANGELOG.md` in a
pull request. Merging it to `main` builds the image for amd64 and arm64, pushes
`ghcr.io/phischmi/compose-mcp:X.Y.Z`, `:X.Y` and `:latest`, tags `vX.Y.Z` and creates the GitHub release
with that section as its notes. CI fails if the section is missing. Do not push tags by hand.

To try a change before its release, build `:dev` (amd64 only) from a branch: Actions → CI → "Run workflow".

## License

[MIT](LICENSE)

## Development

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
