# compose-mcp

A lean MCP server in Rust that lets Claude manage Docker and Docker Compose on a home server or NAS.
The maintainer runs it on a Ugreen NAS (UGOS, Intel N100, Docker only). It only runs locally in the
LAN and is used from Claude Code and Claude Desktop. It is not behind a reverse proxy and not
reachable from outside. The repository is public (MIT license); images are built for amd64 and arm64.

## Architecture

- `src/main.rs`: CLI modes (HTTP, `stdio`, `healthcheck`), network filter and bearer auth as axum middleware, Streamable HTTP via `rmcp` (stateless, JSON responses, `Origin` header rejected)
- `src/config.rs`: configuration from env (`COMPOSE_MCP_*`), the tiers `read` < `operate` < `admin`, `IpNet` (CIDR without an extra crate)
- `src/server.rs`: all tools with `#[tool_router]`, one router per tier (`read_router`, `operate_router`, `admin_router`), self-protection (`SelfInfo`), `call_tool` wrapper for the audit log
- `src/compose.rs`: project discovery (compose labels plus a filesystem scan of the roots; single projects are looked up by label filter first), path guard, running the bundled `docker-compose` binary, `compose config --format json` for internal checks, `.env` writing
- `src/ports.rs`: host ports in use (from container summaries), ports a project wants (from the resolved compose model), conflict detection
- `src/prompts.rs`: MCP prompts (`health_check`, `troubleshoot`, `updates`, `cleanup`; `new_stack` admin only)
- `src/updates.rs`: update states, digest comparison, keep-tag names, registry error texts
- `src/registry.rs`: registry logins from Docker's `config.json` for calls that go through the engine API
- `src/audit.rs`: audit records (tracing target `audit`), argument sanitizing
- `src/files.rs`: granted extra files (`COMPOSE_MCP_READ_PATHS`/`COMPOSE_MCP_WRITE_PATHS`): path guard, secret-name denylist, listing
- `src/util.rs`: output truncation, env value redaction, formatting, UTC time without chrono, line diff
- `Dockerfile`: native build stage, cross-compiles to musl with cargo-zigbuild (no QEMU), `FROM scratch` runtime
- `.github/workflows/ci.yml`: fmt/clippy/test, then the image: built only (amd64) on pull requests, `:dev` (amd64) via "Run workflow", a multi-arch release on a version bump on `main`. Shared with easy-rustic, dished, dial-in and oxwire: keep everything outside the "project-specific" blocks identical

Libraries: `rmcp` 3.12 (official SDK), `bollard` 0.22, `axum` 0.8, `tokio`. There are no C dependencies, so a static musl build works.

## Design decisions

- Compose runs through the official `docker-compose` binary (from `docker/compose-bin`), not a reimplementation.
- The stacks directory is mounted **1:1 under the same path**. Only then do `working_dir` from the labels and relative bind mounts match.
- Docker API access goes through `linuxserver/socket-proxy` (no exec, no build).
- Compose files can only be read/written if they are named `compose*`/`docker-compose*` and lie below the roots. `..` and symlinks pointing outside are rejected, `.env` is never readable.
- `compose_write_file` validates with `compose config --format json` first (one run serves the validation and the port check; it rejects the same files as `--quiet`) and keeps a `.bak`.
- Extra files only through explicit grants. The most specific grant decides (a READ_PATHS file inside a WRITE_PATHS directory stays read-only; on a tie read-only wins). Secret-looking names (`.env*`, keys, `acme*.json`, htpasswd) are never accessible, also via symlinks. `file_write` refuses compose files, keeps a `.bak` and writes in place (keeps the inode for single-file bind mounts). File tools are only offered when grants exist; `file_write` only in the admin tier.
- `compose_env_keys` shows `.env` variable names, never values. `compose_env_set` (admin) writes single variables, never reads values back; `generate` creates secrets Claude never sees. Single-line values only; plain values unquoted, others single-quoted (literal in compose), values with `'` refused. Existing keys need `overwrite`; `.env.bak` is kept; a new `.env` gets mode 0600.
- Port check: `compose_up` refuses, `compose_write_file` warns (and skips `deploy`) when host ports collide with running containers of other projects or within the project. The resolved model from `compose config --format json` contains env values: it is parsed internally and never returned. If the check cannot run, compose gets its chance.
- `docker_events`: Docker keeps only the last 256 events in memory (health-check execs add three per probe, so that is often only minutes). Container state from inspect (start/finish, exit code, restart count, OOM, health) is therefore the primary source; events are read in full once and filtered locally, which also shows how far back the buffer reaches.
- Audit log: every non-read-only tool call is logged (target `audit`) with client IP (from axum `ConnectInfo` in the rmcp request parts; "stdio" otherwise), arguments (`content` → size, `value` → `***`), duration and outcome. File writes add a diff record. No audit file: the container is read-only, the log goes to `docker logs`.
- `disk_usage` uses `/system/df` (needs `SYSTEM: 1` in the proxy, only that endpoint exists under `/system`); without it, a fallback from the image list. Filesystem stats via `libc::statvfs` on the compose roots.
- Updates: `compose_check_updates` compares the registry digest (`/distribution/…/json` through the engine, `DISTRIBUTION: 1`) with the `RepoDigests` of the image the container runs (from inspect, `Config.Image` is the reference; works with the containerd image store too). The distribution endpoint fetches the manifest, which counts against Docker Hub's pull limit, so digests are cached for 30 minutes in memory (`refresh` bypasses). No own HTTPS client (would need a TLS crate).
- Private images: logins come from `$DOCKER_CONFIG/config.json` (a mounted `.docker` directory created with `docker --config`), not from an env variable: docker-compose reads that file by itself, and an env variable (`DOCKER_AUTH_CONFIG`) could be interpolated by compose files. `registry.rs` reads the same file for `compose_check_updates` and `image_pull`, on every use, so a new login works without a restart. Only plain `auths` entries, no credential helpers. File tools refuse `.docker` directories.
- `compose_update`: record service → (reference, image ID), `compose pull`, find services whose reference now points to another ID, tag the old ID as `<repo>:compose-mcp-prev-<project>-<service>`, `up -d --pull never --wait` only those services, then watch them for `verify_seconds` (restarting, restart count > 0, OOM, unhealthy, exited ≠ 0). On failure: tag the old IDs back to the references, restore the keep tags to what they pointed to before (so a failed update never loses the version kept by a successful one), `up` again. `compose_rollback` swaps reference and keep tag, so calling it twice switches back. Both refuse to touch compose-mcp itself.
- docker-compose runs with a cleared environment (only `PATH`, `HOME`, `TZ`, `DOCKER_*`), so compose files cannot interpolate `COMPOSE_MCP_TOKEN`.
- Down/stop/restart/remove/force-recreate on our own container or service are refused.
- Service names starting with `-` are rejected (otherwise flags such as `--follow` could reach docker-compose as arguments).
- HTTP only from `COMPOSE_MCP_ALLOWED_NETS` (default: private networks), checked before the token.
- No web UI: settings stay env variables in `.env`. A UI would need its own sign-in and write access to the configuration, which adds attack surface.
- Everything is in English: code comments, error and log messages, tool descriptions, README.

## Releases

- Raise `version` in `Cargo.toml` (and `Cargo.lock`) in the PR, patch for fixes, minor for features, and add a `## X.Y.Z` section to `CHANGELOG.md`. Merging it to `main` builds `:X.Y.Z`, `:X.Y`, `:latest`, tags `vX.Y.Z` and creates the GitHub release with that section as its notes; CI fails if the section is missing. Do not push tags by hand.
- Bump the version when a PR is worth deploying, not for every small one. Other pushes to `main` build no image.

## Status

- Tested against Docker Engine 29.9 and Compose v5.7: all tools, path guard, self-protection, healthcheck.
- `compose_check_updates`, `compose_update` (success, nothing new, crash after start, unhealthy, first and later updates) and `compose_rollback` tested with a local registry, directly and behind `linuxserver/socket-proxy` (December 2026).
- `docker_events`, `disk_usage` (with and without `SYSTEM`), `port_list`, port check, `compose_env_set`, `docker_prune`, prompts and audit log tested against Docker 29.9 and behind `linuxserver/socket-proxy` (December 2026).
- Private images: `image_pull`, `compose_up`, `compose_pull`, `compose_check_updates` and `compose_update` tested against a password-protected local registry behind `linuxserver/socket-proxy`, also without, with a wrong and with an unreadable login (December 2026).
- Image build (amd64 and arm64) and the full stack behind `linuxserver/socket-proxy` are tested (December 2026).
  The proxy needs `ALLOW_LOGS: 1` (otherwise logs get a 403) and `DISABLE_IPV6: 1` (hosts without IPv6 in containers).
- The GitHub workflow runs (tests, multi-arch image). Still open: deployment on the NAS itself.
- Not supported: projects with `build:` (use prebuilt images).

## Possible next steps

- Verify the deployment on the NAS with the ghcr.io image
- Verify the Traefik grants on the NAS
- Maybe `compose_exec` (requires `EXEC: 1` in the proxy, admin tier only)
- Verify a ghcr.io login for private images on the NAS

## Commands

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
