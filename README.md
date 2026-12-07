# compose-mcp

Schlanker MCP-Server für Docker und Docker Compose, geschrieben in Rust.
Gedacht für den lokalen Betrieb auf der NAS, angebunden an Claude Code und Claude Desktop.

- **Image:** `FROM scratch`, enthält nur zwei statische Binaries: compose-mcp (~5 MB) und docker-compose (~45 MB)
- **Transport:** Streamable HTTP (`/mcp`) mit Bearer-Token, alternativ stdio
- **Compose:** volle Unterstützung über das gebündelte offizielle `docker-compose`
- **Abgesichert:** Berechtigungsstufen, Socket-Proxy, Pfadschutz, Schutz vor Selbstabschuss

## Tools

| Stufe | Tools |
|---|---|
| `read` | `docker_info`, `container_list`, `container_inspect` (Env-Werte geschwärzt), `container_logs` (tail/since/grep), `container_stats`, `image_list`, `network_list`, `volume_list`, `compose_list_projects`, `compose_ps`, `compose_logs`, `compose_read_file` |
| `operate` | + `container_start/stop/restart`, `image_pull`, `compose_up` (mit `--wait`), `compose_down`, `compose_restart/stop/start/pull` |
| `admin` | + `compose_write_file` (validiert per `compose config`, legt `.bak` an, optional direkt deployen), `container_remove`, `image_remove`, `image_prune`, `compose_down` mit `remove_volumes` |

Jede Stufe schließt die vorherigen ein. Tools höherer Stufen werden gar nicht erst angeboten.

## Installation auf der NAS

```bash
# Repo nach z. B. /volume1/docker/compose-mcp kopieren
cd /volume1/docker/compose-mcp
cp .env.example .env
openssl rand -hex 32        # → als COMPOSE_MCP_TOKEN in .env eintragen
# STACKS_DIR, PUID/PGID in .env anpassen
docker compose up -d --build
docker logs compose-mcp        # "compose-mcp … bereit", Tool-Anzahl, erkannte Roots
```

Der erste Build dauert auf dem N100 ein paar Minuten (Release-Build mit LTO).

**Pfade 1:1 mounten:** `STACKS_DIR` wird im Container unter demselben Pfad eingehängt wie auf dem Host.
Nur so stimmen `working_dir` aus den Compose-Labels und relative Bind-Mounts (`./data`) der verwalteten Projekte.
Projekte außerhalb von `STACKS_DIR` werden zwar angezeigt (`managed: false`), lassen sich aber nicht steuern.

## Clients einbinden

**Claude Code**

```bash
claude mcp add --scope user --transport http compose-mcp http://192.168.178.58:8765/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

**Claude Desktop** (`claude_desktop_config.json`, Brücke über `mcp-remote`)

```json
{
  "mcpServers": {
    "compose-mcp": {
      "command": "npx",
      "args": ["-y", "mcp-remote", "http://192.168.178.58:8765/mcp",
               "--allow-http", "--header", "Authorization:${DW_AUTH}"],
      "env": { "DW_AUTH": "Bearer <TOKEN>" }
    }
  }
}
```

**Alternative stdio** (ohne HTTP, z. B. per SSH): `docker exec -i compose-mcp /compose-mcp stdio`

## Konfiguration (Env)

| Variable | Standard | Bedeutung |
|---|---|---|
| `COMPOSE_MCP_TIER` | `operate` | `read`, `operate` oder `admin` |
| `COMPOSE_MCP_TOKEN` / `COMPOSE_MCP_TOKEN_FILE` | – | Pflicht für HTTP (≥ 24 Zeichen) |
| `COMPOSE_MCP_COMPOSE_ROOTS` | – | Erlaubte Projekt-Ordner, mehrere mit `:` getrennt |
| `COMPOSE_MCP_LISTEN` | `0.0.0.0:8765` | Adresse und Port |
| `COMPOSE_MCP_ALLOWED_HOSTS` | leer (aus) | Komma-Liste erlaubter `Host`-Header |
| `COMPOSE_MCP_COMPOSE_TIMEOUT_SECS` | `600` | Maximale Laufzeit eines Compose-Befehls |
| `COMPOSE_MCP_MAX_OUTPUT_BYTES` | `65536` | Ausgaben werden auf das Ende gekürzt |
| `COMPOSE_MCP_LOG` | `info,rmcp=warn` | tracing-Filter |
| `DOCKER_HOST` | Unix-Socket | im Compose-Setup der Socket-Proxy |

## Sicherheit: was geschützt ist und was nicht

- **Token und LAN:** HTTP startet nur mit Token. Den Port nicht über Traefik nach außen geben.
- **Socket-Proxy:** blockiert `exec`, `build`, Swarm, Secrets und System-Endpunkte. Für `read` den Wert `POST: 0` setzen, dann ist die API auch auf Proxy-Ebene schreibgeschützt.
- **Grenze des Proxys:** Wer Container anlegen darf (`operate`/`admin` mit Compose), ist faktisch root auf der NAS. Ein Compose-File kann `/` mounten oder `privileged: true` setzen. `admin` heißt also „Claude darf alles“.
- **Pfadschutz:** Lesen und Schreiben nur für `compose*.y(a)ml`/`docker-compose*.y(a)ml` unterhalb der Roots. `..` wird abgelehnt, Symlinks werden aufgelöst und geprüft. `.env` ist nicht lesbar.
- **Grenze des Pfadschutzes:** Direkt in Compose-Dateien eingetragene Secrets sind über `compose_read_file` sichtbar. Secrets daher besser in `.env` auslagern.
- **Selbstschutz:** `down`/`stop`/`restart`/`remove`/`force-recreate` auf compose-mcp selbst wird abgelehnt.
- **Image-Builds:** `build:`-Projekte werden nicht unterstützt (`BUILD: 0`). Dafür ist ein vorgebautes Image nötig, z. B. aus ghcr.io.

## Entwicklung

```bash
cargo test && cargo clippy --all-targets
COMPOSE_MCP_TOKEN=$(openssl rand -hex 32) COMPOSE_MCP_COMPOSE_ROOTS=$PWD/stacks cargo run
```
