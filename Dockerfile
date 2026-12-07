# syntax=docker/dockerfile:1

# Compose-Binary (statisch, Go) aus dem offiziellen Image
ARG COMPOSE_VERSION=v5.8.1
FROM docker/compose-bin:${COMPOSE_VERSION} AS compose

# ---- Build: statisches musl-Binary ----
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src

# Abhängigkeiten in einer eigenen Schicht cachen (Dummy-main)
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/deps/compose_mcp-* target/release/.fingerprint/compose-mcp-*

# touch: COPY übernimmt die (ältere) mtime aus dem Checkout – ohne touch hielte cargo
# den Dummy-Build für aktuell und würde ihn ausliefern.
COPY src ./src
RUN touch src/main.rs \
 && cargo build --release --locked \
 && mkdir -p /out/tmp && chmod 1777 /out/tmp \
 && cp target/release/compose-mcp /out/compose-mcp

# ---- Runtime: nichts außer den zwei Binaries ----
FROM scratch
LABEL org.opencontainers.image.title="compose-mcp" \
      org.opencontainers.image.description="Schlanker MCP-Server für Docker und Docker Compose"
COPY --from=build /out/ /
COPY --from=compose /docker-compose /usr/local/bin/docker-compose

ENV PATH=/usr/local/bin \
    HOME=/tmp \
    DOCKER_CONFIG=/tmp/.docker \
    COMPOSE_MCP_COMPOSE_BIN=/usr/local/bin/docker-compose \
    COMPOSE_MCP_LISTEN=0.0.0.0:8765

EXPOSE 8765
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/compose-mcp", "healthcheck"]
ENTRYPOINT ["/compose-mcp"]
