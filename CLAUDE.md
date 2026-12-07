# compose-mcp

Schlanker MCP-Server in Rust, über den Claude Docker und Docker Compose auf einer Ugreen-NAS
(UGOS, Intel N100, nur Docker) verwalten kann. Er läuft nur lokal im LAN und wird von Claude Code
und Claude Desktop genutzt. Er läuft nicht über Traefik und ist von außen nicht erreichbar.

## Architektur

- `src/main.rs`: CLI-Modi (HTTP, `stdio`, `healthcheck`), Netz-Filter und Bearer-Auth als axum-Middleware, Streamable HTTP über `rmcp` (zustandslos, JSON-Antworten, Origin-Header wird abgelehnt)
- `src/config.rs`: Konfiguration per Env (`COMPOSE_MCP_*`), die Stufen `read` < `operate` < `admin`, `IpNet` (CIDR ohne Zusatz-Crate)
- `src/server.rs`: alle Tools mit `#[tool_router]`, je Stufe ein eigener Router (`read_router`, `operate_router`, `admin_router`), Selbstschutz (`SelfInfo`)
- `src/compose.rs`: Projekte finden (Compose-Labels plus Dateisystem-Scan der Roots; für einzelne Projekte zuerst nur per Label-Filter), Pfad-Guard, Aufruf des gebündelten `docker-compose`-Binaries
- `.github/workflows/ci.yml`: fmt/clippy/test, danach Image für amd64 nach ghcr.io (Tag `vX.Y.Z` → `:X.Y.Z`, `:X.Y`, `:latest`; `main` → `:main`)
- `src/util.rs`: Kürzen von Ausgaben, Schwärzen von Env-Werten, Formatierung

Bibliotheken: `rmcp` 3.12 (offizielles SDK), `bollard` 0.22, `axum` 0.8, `tokio`. Es gibt keine C-Abhängigkeiten, deshalb lässt sich musl statisch bauen.

## Designentscheidungen

- Compose läuft über das offizielle `docker-compose`-Binary (aus `docker/compose-bin`) und nicht über eine Eigenimplementierung.
- Der Stacks-Ordner wird **1:1 unter demselben Pfad** gemountet. Nur so stimmen `working_dir` aus den Labels und relative Bind-Mounts.
- Der Zugriff auf die Docker-API läuft über `linuxserver/socket-proxy` (kein exec, kein build).
- Compose-Dateien lassen sich nur lesen/schreiben, wenn sie `compose*`/`docker-compose*` heißen und unterhalb der Roots liegen. `..` und Symlinks nach außen werden abgelehnt, `.env` ist nie lesbar.
- `compose_write_file` prüft die Datei vorher mit `compose config --quiet` und legt ein `.bak` an.
- Down/Stop/Restart/Remove/Force-Recreate auf den eigenen Container oder Service werden abgelehnt.
- Service-Namen, die mit `-` beginnen, werden abgelehnt (sonst könnten Flags wie `--follow` als Argument an docker-compose gelangen).
- HTTP nur aus `COMPOSE_MCP_ALLOWED_NETS` (Standard: private Netze), geprüft vor dem Token.
- Kein Web-Interface: Einstellungen bleiben Env-Variablen in `.env`. Eine Oberfläche bräuchte eigene Anmeldung und Schreibrechte auf die Konfiguration und wäre zusätzliche Angriffsfläche.
- Texte für den Nutzer (Fehlermeldungen, README) sind deutsch, Tool-Beschreibungen englisch.

## Stand

- Getestet gegen Docker Engine 29.9 und Compose v5.7: alle Tools, Pfadschutz, Selbstschutz, Healthcheck.
- `docker build` und der komplette Stack hinter `linuxserver/socket-proxy` sind getestet (Dezember 2026).
  Der Proxy braucht `ALLOW_LOGS: 1` (sonst 403 bei Logs) und `DISABLE_IPV6: 1` (Hosts ohne IPv6 in Containern).
- Noch offen: erster Lauf der GitHub Action und Deployment auf der NAS selbst.
- Nicht unterstützt: Projekte mit `build:` (dafür vorgebaute Images verwenden).

## Mögliche nächste Schritte

- Deployment auf der NAS mit dem ghcr.io-Image verifizieren
- ggf. `compose_exec` (dafür muss im Proxy `EXEC: 1` gesetzt sein, nur in der Stufe admin)

## Befehle

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
