use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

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

/// IP-Netz in CIDR-Schreibweise (`192.168.178.0/24`, `fd00::/8`, einzelne Adresse ohne `/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        let (a, p) = s.split_once('/').unwrap_or((s, ""));
        let addr: IpAddr = a
            .parse()
            .with_context(|| format!("'{s}' ist keine IP-Adresse/kein Netz"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = if p.is_empty() {
            max
        } else {
            p.parse()
                .ok()
                .filter(|&n| n <= max)
                .with_context(|| format!("'{s}': ungültige Präfixlänge"))?
        };
        Ok(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        // IPv4-mapped IPv6 (::ffff:192.168.1.2) wie IPv4 behandeln.
        let ip = ip.to_canonical();
        let same = |a: u128, b: u128, bits: u32| {
            self.prefix == 0 || (a ^ b) >> (bits - u32::from(self.prefix)) == 0
        };
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => same(u32::from(n).into(), u32::from(i).into(), 32),
            (IpAddr::V6(n), IpAddr::V6(i)) => same(n.into(), i.into(), 128),
            _ => false,
        }
    }
}

/// Standard für `COMPOSE_MCP_ALLOWED_NETS`: Loopback, private und link-lokale Netze.
const PRIVATE_NETS: &str =
    "127.0.0.0/8,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,::1/128,fc00::/7,fe80::/10";

#[derive(Debug, Clone)]
pub struct Config {
    pub tier: Tier,
    pub listen: SocketAddr,
    pub token: Option<String>,
    pub allowed_hosts: Vec<String>,
    /// Netze, aus denen HTTP-Clients zugreifen dürfen.
    pub allowed_nets: Vec<IpNet>,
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

        let allowed_nets = env("COMPOSE_MCP_ALLOWED_NETS")
            .unwrap_or_else(|| PRIVATE_NETS.into())
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(IpNet::parse)
            .collect::<Result<Vec<_>>>()
            .context("COMPOSE_MCP_ALLOWED_NETS")?;
        if allowed_nets.is_empty() {
            bail!("COMPOSE_MCP_ALLOWED_NETS enthält kein Netz");
        }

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
            allowed_nets,
            compose_roots: canonical_roots,
            compose_bin: env("COMPOSE_MCP_COMPOSE_BIN").unwrap_or_else(|| "docker-compose".into()),
            compose_timeout,
            max_output_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn ipnet() {
        let lan = IpNet::parse("192.168.178.0/24").unwrap();
        assert!(lan.contains(ip("192.168.178.20")));
        assert!(!lan.contains(ip("192.168.179.20")));
        assert!(lan.contains(ip("::ffff:192.168.178.20")));
        assert!(!lan.contains(ip("fd00::1")));
        assert!(IpNet::parse("0.0.0.0/0").unwrap().contains(ip("8.8.8.8")));
        assert!(IpNet::parse("10.0.0.5").unwrap().contains(ip("10.0.0.5")));
        assert!(IpNet::parse("fc00::/7").unwrap().contains(ip("fd12::1")));
        assert!(IpNet::parse("10.0.0.0/33").is_err());
        assert!(IpNet::parse("lan").is_err());
    }

    #[test]
    fn private_default() {
        let nets: Vec<IpNet> = PRIVATE_NETS
            .split(',')
            .map(|s| IpNet::parse(s).unwrap())
            .collect();
        let ok = |s: &str| nets.iter().any(|n| n.contains(ip(s)));
        assert!(ok("192.168.178.20") && ok("172.18.0.1") && ok("127.0.0.1") && ok("::1"));
        assert!(!ok("8.8.8.8") && !ok("172.32.0.1") && !ok("2a00:1450::1"));
    }
}
