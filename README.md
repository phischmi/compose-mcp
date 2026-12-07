# compose-mcp

A lean MCP server for Docker and Docker Compose, written in Rust.
Made to run locally on a home server or NAS and to be used from Claude Code and Claude Desktop.

- **Image:** `FROM scratch` for amd64 and arm64, with just two static binaries: compose-mcp (~4 MB) and docker-compose (~45 MB)
- **Transport:** Streamable HTTP (`/mcp`, stateless) with a bearer token, LAN only; stdio as an alternative
- **Compose:** full support through the bundled official `docker-compose`
- **Guarded:** permission tiers, socket proxy, path guard, protection against shutting itself down

## Tools

| Tier | Tools |
|---|---|
| `read` | `docker_info`, `container_list`, `container_inspect` (env values redacted), `container_logs` (tail/since/grep), `container_stats`, `image_list`, `network_list`, `volume_list`, `compose_list_projects`, `compose_ps`, `compose_logs`, `compose_read_file` |
| `operate` | + `container_start/stop/restart`, `image_pull`, `compose_up` (waits for healthy, `wait: false` for one-shot jobs), `compose_down`, `compose_restart/stop/start/pull` |
| `admin` | + `compose_write_file` (validated with `compose config`, keeps a `.bak`, can deploy right away), `container_remove`, `image_remove`, `image_prune`, `compose_down` with `remove_volumes` |

Each tier includes the ones before it. Tools of higher tiers are not offered at all.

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
| `COMPOSE_MCP_LISTEN` | `0.0.0.0:8765` | Address and port |
| `COMPOSE_MCP_ALLOWED_NETS` | private networks | Comma-separated client networks (CIDR), e.g. `192.168.1.0/24`. Default: `10/8`, `172.16/12`, `192.168/16`, link-local, IPv6 ULA. Loopback is always allowed. Add VPNs such as Tailscale (`100.64.0.0/10`) if needed. Rejected addresses are logged |
| `COMPOSE_MCP_ALLOWED_HOSTS` | empty (off) | Comma-separated allowed `Host` headers |
| `COMPOSE_MCP_COMPOSE_TIMEOUT_SECS` | `600` | Maximum run time of a compose command |
| `COMPOSE_MCP_MAX_OUTPUT_BYTES` | `65536` | Output is truncated, keeping the end |
| `COMPOSE_MCP_LOG` | `info,rmcp=warn` | tracing filter |
| `DOCKER_HOST` | Unix socket | the socket proxy in the compose setup |

## Security: what is protected and what is not

- **LAN only:** Requests from addresses outside `COMPOSE_MCP_ALLOWED_NETS` get a 403, before the token is checked. The port only listens on `BIND_IP`. Requests with an `Origin` header (browsers) are rejected.
- **Token:** HTTP does not start without a token. Do not expose the port through a reverse proxy.
- **Container:** runs as a regular user, without capabilities (`cap_drop: ALL`), with `no-new-privileges` and a read-only filesystem. The socket proxy sits in an internal network without internet access.
- **Socket proxy:** blocks `exec`, `build`, swarm, secrets and system endpoints. For `read`, set `POST: 0` so the API is read-only at the proxy level, too.
- **Limit of the proxy:** Whoever may create containers (`operate`/`admin` with compose) is effectively root on the host. A compose file can mount `/` or set `privileged: true`. So `admin` means "Claude may do anything".
- **Path guard:** Reading and writing only for `compose*.y(a)ml`/`docker-compose*.y(a)ml` below the roots. `..` is rejected, symlinks are resolved and checked. `.env` cannot be read.
- **Limit of the path guard:** Secrets written directly into compose files are visible through `compose_read_file`. Keep secrets in `.env`.
- **Self-protection:** `down`/`stop`/`restart`/`remove`/`force-recreate` on compose-mcp itself is refused.
- **Image builds:** projects with `build:` are not supported (`BUILD: 0`). Use a prebuilt image, e.g. from ghcr.io.

## Releases

Bump the version in `Cargo.toml`, commit, then push a tag (or publish a GitHub release with that tag):

```bash
git tag v0.2.0 && git push origin v0.2.0
```

The workflow builds the image for amd64 and arm64 and pushes `ghcr.io/phischmi/compose-mcp:0.2.0`,
`:0.2` and `:latest`. Every push to `main` also produces `:main`. If the tag does not match the
version in `Cargo.toml`, the build fails.

## Development

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
