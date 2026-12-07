use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};

/// Permission tier. Each tier includes all tools of the tiers below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Read only: lists, inspect, logs, stats, reading compose files.
    Read,
    /// Plus lifecycle: start/stop/restart, pull, compose up/down/restart.
    Operate,
    /// Plus write/delete: write compose files, remove containers/images, prune.
    Admin,
}

impl Tier {
    fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "read" | "readonly" | "read-only" => Tier::Read,
            "operate" | "lifecycle" => Tier::Operate,
            "admin" | "full" => Tier::Admin,
            other => {
                bail!("Unknown COMPOSE_MCP_TIER '{other}' (allowed: read, operate, admin)")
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

/// IP network in CIDR notation (`192.168.178.0/24`, `fd00::/8`, a single address without `/`).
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
            .with_context(|| format!("'{s}' is not an IP address or network"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = if p.is_empty() {
            max
        } else {
            p.parse()
                .ok()
                .filter(|&n| n <= max)
                .with_context(|| format!("'{s}': invalid prefix length"))?
        };
        Ok(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        // Treat IPv4-mapped IPv6 (::ffff:192.168.1.2) like IPv4.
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

/// Default for `COMPOSE_MCP_ALLOWED_NETS`: loopback, private and link-local networks.
const PRIVATE_NETS: &str =
    "127.0.0.0/8,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,::1/128,fc00::/7,fe80::/10";

#[derive(Debug, Clone)]
pub struct Config {
    pub tier: Tier,
    pub listen: SocketAddr,
    pub token: Option<String>,
    pub allowed_hosts: Vec<String>,
    /// Networks HTTP clients may connect from.
    pub allowed_nets: Vec<IpNet>,
    /// Directories that may contain compose projects (mounted 1:1 from the host).
    pub compose_roots: Vec<PathBuf>,
    /// Extra files and directories the user granted explicitly.
    pub grants: Vec<Grant>,
    pub compose_bin: String,
    pub compose_timeout: Duration,
    pub max_output_bytes: usize,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// `:`-separated absolute paths, canonicalized. Missing paths are skipped with a warning.
fn path_list(key: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for raw in env(key).unwrap_or_default().split(':').map(str::trim) {
        if raw.is_empty() {
            continue;
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            bail!("{key}: '{raw}' is not an absolute path");
        }
        match std::fs::canonicalize(path) {
            Ok(p) => out.push(p),
            Err(e) => tracing::warn!("{key}: {raw} not available: {e}"),
        }
    }
    Ok(out)
}

/// A file or directory granted via COMPOSE_MCP_READ_PATHS / COMPOSE_MCP_WRITE_PATHS.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Grant {
    /// Canonical path
    pub path: PathBuf,
    /// Directory: everything below it is covered
    pub dir: bool,
    pub writable: bool,
}

impl Config {
    pub fn from_env(stdio: bool) -> Result<Self> {
        let tier = Tier::parse(&env("COMPOSE_MCP_TIER").unwrap_or_else(|| "operate".into()))?;

        let listen = env("COMPOSE_MCP_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:8765".into())
            .parse()
            .context("COMPOSE_MCP_LISTEN is not a valid address (e.g. 0.0.0.0:8765)")?;

        let token = match env("COMPOSE_MCP_TOKEN_FILE") {
            Some(path) => Some(
                std::fs::read_to_string(&path)
                    .with_context(|| format!("Cannot read token file {path}"))?
                    .trim()
                    .to_string(),
            ),
            None => env("COMPOSE_MCP_TOKEN"),
        };
        if let Some(t) = &token
            && t.len() < 24
        {
            bail!(
                "COMPOSE_MCP_TOKEN is too short (at least 24 characters, e.g. `openssl rand -hex 32`)"
            );
        }
        let allow_no_auth =
            env("COMPOSE_MCP_ALLOW_NO_AUTH").is_some_and(|v| v == "true" || v == "1");
        if !stdio && token.is_none() && !allow_no_auth {
            bail!(
                "COMPOSE_MCP_TOKEN is not set. HTTP requires a token \
                 (or set COMPOSE_MCP_ALLOW_NO_AUTH=true explicitly)."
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
            bail!("COMPOSE_MCP_ALLOWED_NETS contains no network");
        }

        let compose_roots = path_list("COMPOSE_MCP_COMPOSE_ROOTS")?;

        // Extra files/directories (e.g. a Traefik configuration). Write grants are
        // only writable in the admin tier, below that they are read-only.
        let mut grants = Vec::new();
        for (key, writable) in [
            ("COMPOSE_MCP_READ_PATHS", false),
            ("COMPOSE_MCP_WRITE_PATHS", tier >= Tier::Admin),
        ] {
            for path in path_list(key)? {
                if path == Path::new("/") {
                    bail!("{key}: granting / is not allowed");
                }
                grants.push(Grant {
                    dir: path.is_dir(),
                    path,
                    writable,
                });
            }
        }

        let compose_timeout = Duration::from_secs(
            env("COMPOSE_MCP_COMPOSE_TIMEOUT_SECS")
                .map(|v| v.parse())
                .transpose()
                .context("COMPOSE_MCP_COMPOSE_TIMEOUT_SECS must be a number")?
                .unwrap_or(600),
        );

        let max_output_bytes = env("COMPOSE_MCP_MAX_OUTPUT_BYTES")
            .map(|v| v.parse())
            .transpose()
            .context("COMPOSE_MCP_MAX_OUTPUT_BYTES must be a number")?
            .unwrap_or(64 * 1024);

        Ok(Self {
            tier,
            listen,
            token,
            allowed_hosts,
            allowed_nets,
            compose_roots,
            grants,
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
