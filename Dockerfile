# syntax=docker/dockerfile:1.7
#
# Multi-stage build producing a static binary in a minimal image.
# The build stage runs natively on the build machine ($BUILDPLATFORM) and
# cross-compiles with cargo-zigbuild to musl, so no slow QEMU emulation is
# involved:
#
#   docker buildx build --platform linux/amd64,linux/arm64 -t compose-mcp .

ARG RUST_VERSION=1.97
ARG COMPOSE_VERSION=v5.8.1

# Static docker-compose binary (Go) from the official image, for the target platform.
FROM docker/compose-bin:${COMPOSE_VERSION} AS compose

FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim-trixie AS builder
ARG TARGETARCH
ARG CARGO_ZIGBUILD_VERSION=0.24.1

RUN apt-get update \
 && apt-get install -y --no-install-recommends python3-pip ca-certificates \
 && pip3 install --break-system-packages --no-cache-dir "cargo-zigbuild==${CARGO_ZIGBUILD_VERSION}" \
 && rm -rf /var/lib/apt/lists/*

RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-musl  > /rust-target ;; \
      arm64) echo aarch64-unknown-linux-musl > /rust-target ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && rustup target add "$(cat /rust-target)"

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo zigbuild --release --locked --target "$(cat /rust-target)" \
 && cp "target/$(cat /rust-target)/release/compose-mcp" /compose-mcp

# Minimal root filesystem for the scratch image: just a writable /tmp
# (HOME and the docker config of docker-compose live there).
RUN mkdir -p /rootfs/tmp && chmod 1777 /rootfs/tmp

# ---------------------------------------------------------------------------

# Nothing but the two static binaries. The image runs as the user that owns
# the stacks directory (`user:` in compose.yaml).
FROM scratch
LABEL org.opencontainers.image.title="compose-mcp" \
      org.opencontainers.image.description="Lean MCP server for Docker and Docker Compose" \
      org.opencontainers.image.licenses="MIT"

COPY --from=builder /rootfs/ /
COPY --from=builder /compose-mcp /compose-mcp
COPY --from=compose /docker-compose /usr/local/bin/docker-compose

ENV PATH=/usr/local/bin \
    HOME=/tmp \
    DOCKER_CONFIG=/tmp/.docker \
    COMPOSE_MCP_COMPOSE_BIN=/usr/local/bin/docker-compose \
    COMPOSE_MCP_LISTEN=0.0.0.0:8765

EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/compose-mcp", "healthcheck"]
ENTRYPOINT ["/compose-mcp"]
