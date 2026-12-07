use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};

/// Berechtigungsstufe. Jede Stufe enthält alle Tools der darunterliegenden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Nur lesen: Listen, Inspect, Logs, Stats, Compose-Dateien lesen.
    Read,
    /// Zusätzlich Lifecycle: Start/Stop/Restart, Pull, compose up/down/restart.
    Operate,
    /// Zusätzlich Schreiben/Löschen: Compose-Dateien schreiben, Container/Images entfernen, Prune.
    Admin,
}

impl Tier {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "read" | "readonly" | "read-only" => Tier::Read,
            "operate" | "lifecycle" => Tier::Operate,
            "admin" | "full" => Tier::Admin,
            other => {
                bail!("Unbekannter COMPOSE_MCP_TIER '{other}' (erlaubt: read, operate, admin)")
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Read => "read",
            Tier::Operate => "operate",
            Tier::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub tier: Tier,
    pub listen: SocketAddr,
    pub token: Option<String>,
    pub allowed_hosts: Vec<String>,
    /// Verzeichnisse, unter denen Compose-Projekte liegen dürfen (1:1 zum Host gemountet).
    pub compose_roots: Vec<PathBuf>,
    pub compose_bin: String,
    pub compose_timeout: Duration,
    pub max_output_bytes: usize,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

impl Config {
    pub fn from_env(stdio: bool) -> Result<Self> {
        let tier = Tier::parse(&env("COMPOSE_MCP_TIER").unwrap_or_else(|| "operate".into()))?;

        let listen = env("COMPOSE_MCP_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:8765".into())
            .parse()
            .context("COMPOSE_MCP_LISTEN ist keine gültige Adresse (z. B. 0.0.0.0:8765)")?;

        let token = match env("COMPOSE_MCP_TOKEN_FILE") {
            Some(path) => Some(
                std::fs::read_to_string(&path)
                    .with_context(|| format!("Token-Datei {path} nicht lesbar"))?
                    .trim()
                    .to_string(),
            ),
            None => env("COMPOSE_MCP_TOKEN"),
        };
        if let Some(t) = &token
            && t.len() < 24
        {
            bail!("COMPOSE_MCP_TOKEN ist zu kurz (mind. 24 Zeichen, z. B. `openssl rand -hex 32`)");
        }
        let allow_no_auth =
            env("COMPOSE_MCP_ALLOW_NO_AUTH").is_some_and(|v| v == "true" || v == "1");
        if !stdio && token.is_none() && !allow_no_auth {
            bail!(
                "Kein COMPOSE_MCP_TOKEN gesetzt. Für HTTP ist ein Token Pflicht \
                 (oder explizit COMPOSE_MCP_ALLOW_NO_AUTH=true setzen)."
            );
        }

        let allowed_hosts = env("COMPOSE_MCP_ALLOWED_HOSTS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let compose_roots: Vec<PathBuf> = env("COMPOSE_MCP_COMPOSE_ROOTS")
            .map(|v| {
                v.split(':')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let mut canonical_roots = Vec::new();
        for root in compose_roots {
            if !root.is_absolute() {
                bail!(
                    "COMPOSE_MCP_COMPOSE_ROOTS: '{}' ist kein absoluter Pfad",
                    root.display()
                );
            }
            match std::fs::canonicalize(&root) {
                Ok(p) => canonical_roots.push(p),
                Err(e) => tracing::warn!("Compose-Root {} nicht verfügbar: {e}", root.display()),
            }
        }

        let compose_timeout = Duration::from_secs(
            env("COMPOSE_MCP_COMPOSE_TIMEOUT_SECS")
                .map(|v| v.parse())
                .transpose()
                .context("COMPOSE_MCP_COMPOSE_TIMEOUT_SECS muss eine Zahl sein")?
                .unwrap_or(600),
        );

        let max_output_bytes = env("COMPOSE_MCP_MAX_OUTPUT_BYTES")
            .map(|v| v.parse())
            .transpose()
            .context("COMPOSE_MCP_MAX_OUTPUT_BYTES muss eine Zahl sein")?
            .unwrap_or(64 * 1024);

        Ok(Self {
            tier,
            listen,
            token,
            allowed_hosts,
            compose_roots: canonical_roots,
            compose_bin: env("COMPOSE_MCP_COMPOSE_BIN").unwrap_or_else(|| "docker-compose".into()),
            compose_timeout,
            max_output_bytes,
        })
    }
}
