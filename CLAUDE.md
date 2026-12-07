# compose-mcp

A lean MCP server in Rust that lets Claude manage Docker and Docker Compose on a home server or NAS.
The maintainer runs it on a Ugreen NAS (UGOS, Intel N100, Docker only). It only runs locally in the
LAN and is used from Claude Code and Claude Desktop. It is not behind a reverse proxy and not
reachable from outside. The repository is public (MIT license); images are built for amd64 and arm64.

## Architecture

- `src/main.rs`: CLI modes (HTTP, `stdio`, `healthcheck`), network filter and bearer auth as axum middleware, Streamable HTTP via `rmcp` (stateless, JSON responses, `Origin` header rejected)
- `src/config.rs`: configuration from env (`COMPOSE_MCP_*`), the tiers `read` < `operate` < `admin`, `IpNet` (CIDR without an extra crate)
- `src/server.rs`: all tools with `#[tool_router]`, one router per tier (`read_router`, `operate_router`, `admin_router`), self-protection (`SelfInfo`)
- `src/compose.rs`: project discovery (compose labels plus a filesystem scan of the roots; single projects are looked up by label filter first), path guard, running the bundled `docker-compose` binary
- `src/files.rs`: granted extra files (`COMPOSE_MCP_READ_PATHS`/`COMPOSE_MCP_WRITE_PATHS`): path guard, secret-name denylist, listing
- `src/util.rs`: output truncation, env value redaction, formatting
- `Dockerfile`: native build stage, cross-compiles to musl with cargo-zigbuild (no QEMU), `FROM scratch` runtime
- `.github/workflows/ci.yml`: fmt/clippy/test, then a multi-arch image to ghcr.io (tag `vX.Y.Z` → `:X.Y.Z`, `:X.Y`, `:latest`; `main` → `:main`)

Libraries: `rmcp` 3.12 (official SDK), `bollard` 0.22, `axum` 0.8, `tokio`. There are no C dependencies, so a static musl build works.

## Design decisions

- Compose runs through the official `docker-compose` binary (from `docker/compose-bin`), not a reimplementation.
- The stacks directory is mounted **1:1 under the same path**. Only then do `working_dir` from the labels and relative bind mounts match.
- Docker API access goes through `linuxserver/socket-proxy` (no exec, no build).
- Compose files can only be read/written if they are named `compose*`/`docker-compose*` and lie below the roots. `..` and symlinks pointing outside are rejected, `.env` is never readable.
- `compose_write_file` validates with `compose config --quiet` first and keeps a `.bak`.
- Extra files only through explicit grants. The most specific grant decides (a READ_PATHS file inside a WRITE_PATHS directory stays read-only; on a tie read-only wins). Secret-looking names (`.env*`, keys, `acme*.json`, htpasswd) are never accessible, also via symlinks. `file_write` refuses compose files, keeps a `.bak` and writes in place (keeps the inode for single-file bind mounts). File tools are only offered when grants exist; `file_write` only in the admin tier.
- `compose_env_keys` shows `.env` variable names, never values.
- docker-compose runs with a cleared environment (only `PATH`, `HOME`, `TZ`, `DOCKER_*`), so compose files cannot interpolate `COMPOSE_MCP_TOKEN`.
- Down/stop/restart/remove/force-recreate on our own container or service are refused.
- Service names starting with `-` are rejected (otherwise flags such as `--follow` could reach docker-compose as arguments).
- HTTP only from `COMPOSE_MCP_ALLOWED_NETS` (default: private networks), checked before the token.
- No web UI: settings stay env variables in `.env`. A UI would need its own sign-in and write access to the configuration, which adds attack surface.
- Everything is in English: code comments, error and log messages, tool descriptions, README.

## Status

- Tested against Docker Engine 29.9 and Compose v5.7: all tools, path guard, self-protection, healthcheck.
- Image build (amd64 and arm64) and the full stack behind `linuxserver/socket-proxy` are tested (December 2026).
  The proxy needs `ALLOW_LOGS: 1` (otherwise logs get a 403) and `DISABLE_IPV6: 1` (hosts without IPv6 in containers).
- Still open: first run of the GitHub workflow and deployment on the NAS itself.
- Not supported: projects with `build:` (use prebuilt images).

## Possible next steps

- Verify the deployment on the NAS with the ghcr.io image
- Verify the Traefik grants on the NAS
- Maybe `compose_exec` (requires `EXEC: 1` in the proxy, admin tier only)

## Commands

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
