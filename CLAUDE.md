# compose-mcp

Schlanker MCP-Server in Rust, über den Claude Docker und Docker Compose auf einer Ugreen-NAS
(UGOS, Intel N100, nur Docker) verwalten kann. Er läuft nur lokal im LAN und wird von Claude Code
und Claude Desktop genutzt. Er läuft nicht über Traefik und ist von außen nicht erreichbar.

## Architektur

- `src/main.rs`: CLI-Modi (HTTP, `stdio`, `healthcheck`), Bearer-Auth-Middleware (axum), Streamable HTTP über `rmcp`
- `src/config.rs`: Konfiguration per Env (`COMPOSE_MCP_*`) und die Stufen `read` < `operate` < `admin`
- `src/server.rs`: alle Tools mit `#[tool_router]`, je Stufe ein eigener Router (`read_router`, `operate_router`, `admin_router`), Selbstschutz (`SelfInfo`)
- `src/compose.rs`: Projekte finden (Compose-Labels plus Dateisystem-Scan der Roots), Pfad-Guard, Aufruf des gebündelten `docker-compose`-Binaries
- `src/util.rs`: Kürzen von Ausgaben, Schwärzen von Env-Werten, Formatierung

Bibliotheken: `rmcp` 3.12 (offizielles SDK), `bollard` 0.22, `axum` 0.8, `tokio`. Es gibt keine C-Abhängigkeiten, deshalb lässt sich musl statisch bauen.

## Designentscheidungen

- Compose läuft über das offizielle `docker-compose`-Binary (aus `docker/compose-bin`) und nicht über eine Eigenimplementierung.
- Der Stacks-Ordner wird **1:1 unter demselben Pfad** gemountet. Nur so stimmen `working_dir` aus den Labels und relative Bind-Mounts.
- Der Zugriff auf die Docker-API läuft über `linuxserver/socket-proxy` (kein exec, kein build).
- Compose-Dateien lassen sich nur lesen/schreiben, wenn sie `compose*`/`docker-compose*` heißen und unterhalb der Roots liegen. `..` und Symlinks nach außen werden abgelehnt, `.env` ist nie lesbar.
- `compose_write_file` prüft die Datei vorher mit `compose config --quiet` und legt ein `.bak` an.
- Down/Stop/Restart/Remove/Force-Recreate auf den eigenen Container oder Service werden abgelehnt.
- Texte für den Nutzer (Fehlermeldungen, README) sind deutsch, Tool-Beschreibungen englisch.

## Stand

- Getestet gegen Docker Engine 29.9 und Compose v5.7, auch im Container: alle Tools, Pfadschutz, Selbstschutz, Healthcheck.
- **Noch nicht getestet:** der eigentliche `docker build` (Dockerfile mit `rust:1-alpine` und `docker/compose-bin:v5.8.1`) und der Betrieb hinter dem Socket-Proxy. Beides ist der erste Schritt auf der NAS.
- Nicht unterstützt: Projekte mit `build:` (dafür vorgebaute Images verwenden).

## Mögliche nächste Schritte

- Build und Deployment auf der NAS verifizieren, Socket-Proxy-Rechte bei Bedarf nachziehen
- GitHub Actions: Image für amd64 bauen und nach ghcr.io pushen
- `compose_up`: Option `wait: false` für Einmal-Jobs, die sich beenden
- ggf. `compose_exec` (dafür muss im Proxy `EXEC: 1` gesetzt sein, nur in der Stufe admin)

## Befehle

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
