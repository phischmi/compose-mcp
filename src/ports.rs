//! Host port bookkeeping: which ports running containers publish, which ports a compose
//! project wants, and where the two collide.

use std::collections::BTreeMap;

use bollard::models::ContainerSummary;
use serde::Serialize;
use serde_json::Value;

const LABEL_PROJECT: &str = "com.docker.compose.project";

/// One published host port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostPort {
    /// Host address; empty means all addresses.
    pub host_ip: String,
    pub port: u16,
    pub protocol: String,
    /// Container name or compose service name
    pub owner: String,
    /// Compose project of the owner, if any
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl HostPort {
    fn all_addresses(&self) -> bool {
        matches!(self.host_ip.as_str(), "" | "0.0.0.0" | "::" | "[::]")
    }

    /// Would both bindings compete for the same socket?
    fn overlaps(&self, other: &HostPort) -> bool {
        self.port == other.port
            && self.protocol == other.protocol
            && (self.all_addresses() || other.all_addresses() || self.host_ip == other.host_ip)
    }

    fn label(&self) -> String {
        let ip = if self.all_addresses() {
            String::new()
        } else {
            format!("{}:", self.host_ip)
        };
        format!("{ip}{}/{}", self.port, self.protocol)
    }
}

/// Host ports published by containers. Docker lists IPv4 and IPv6 bindings separately;
/// those duplicates are merged.
pub fn from_containers(containers: &[ContainerSummary]) -> Vec<HostPort> {
    let mut out: Vec<HostPort> = Vec::new();
    for c in containers {
        let name = c
            .names
            .as_ref()
            .and_then(|n| n.first())
            .map(|n| n.trim_start_matches('/').to_string())
            .unwrap_or_default();
        let project = c
            .labels
            .as_ref()
            .and_then(|l| l.get(LABEL_PROJECT))
            .cloned();
        for p in c.ports.iter().flatten() {
            let Some(port) = p.public_port else { continue };
            let hp = HostPort {
                host_ip: p.ip.clone().unwrap_or_default(),
                port,
                protocol: p.typ.map(|t| t.to_string()).unwrap_or_else(|| "tcp".into()),
                owner: name.clone(),
                project: project.clone(),
            };
            let dup = out.iter().any(|o| {
                o.owner == hp.owner
                    && o.port == hp.port
                    && o.protocol == hp.protocol
                    && (o.host_ip == hp.host_ip || (o.all_addresses() && hp.all_addresses()))
            });
            if !dup {
                out.push(hp);
            }
        }
    }
    out.sort_by(|a, b| (a.port, &a.protocol, &a.owner).cmp(&(b.port, &b.protocol, &b.owner)));
    out
}

/// Host ports a project wants, from `compose config --format json`. Ports without a
/// published host port (random) are skipped; `only` limits the result to some services.
pub fn from_compose_config(config: &Value, only: &[String]) -> Vec<HostPort> {
    let project = config
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut out = Vec::new();
    let Some(services) = config.get("services").and_then(Value::as_object) else {
        return out;
    };
    for (name, svc) in services {
        if !only.is_empty() && !only.contains(name) {
            continue;
        }
        for p in svc
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let published = match p.get("published") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => continue,
            };
            let host_ip = p
                .get("host_ip")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let protocol = p
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("tcp")
                .to_string();
            for port in expand_range(&published) {
                out.push(HostPort {
                    host_ip: host_ip.clone(),
                    port,
                    protocol: protocol.clone(),
                    owner: name.clone(),
                    project: project.clone(),
                });
            }
        }
    }
    out
}

/// "8080" or "9000-9010" (capped at 1024 ports).
fn expand_range(s: &str) -> Vec<u16> {
    let parse = |x: &str| x.trim().parse::<u16>().ok();
    match s.split_once('-') {
        Some((a, b)) => match (parse(a), parse(b)) {
            (Some(a), Some(b)) if a <= b => (a..=b).take(1024).collect(),
            _ => Vec::new(),
        },
        None => parse(s).into_iter().filter(|p| *p != 0).collect(),
    }
}

/// Conflicts of the wanted ports with each other and with ports published by running
/// containers of other projects (the project's own containers get replaced on deploy).
pub fn conflicts(wanted: &[HostPort], in_use: &[HostPort]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, w) in wanted.iter().enumerate() {
        for other in &wanted[..i] {
            if w.overlaps(other) {
                out.push(format!(
                    "{} is published twice: by service '{}' and service '{}'",
                    w.label(),
                    other.owner,
                    w.owner
                ));
            }
        }
        for used in in_use {
            let same_project = w.project.is_some() && used.project == w.project;
            if !same_project && w.overlaps(used) {
                let by = match &used.project {
                    Some(p) => format!("container '{}' (project '{p}')", used.owner),
                    None => format!("container '{}'", used.owner),
                };
                out.push(format!(
                    "{} (service '{}') is already in use by {by}",
                    w.label(),
                    w.owner
                ));
            }
        }
    }
    out.dedup();
    out
}

/// Ports in use grouped for a compact overview: "8080/tcp" → ["web (project app)"].
pub fn overview(in_use: &[HostPort]) -> BTreeMap<u16, Vec<String>> {
    let mut map: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for p in in_use {
        let ip = if p.all_addresses() {
            String::new()
        } else {
            format!(" on {}", p.host_ip)
        };
        let proj = p
            .project
            .as_ref()
            .map(|pr| format!(", project {pr}"))
            .unwrap_or_default();
        map.entry(p.port)
            .or_default()
            .push(format!("{}{ip} → {}{proj}", p.protocol, p.owner));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hp(ip: &str, port: u16, proto: &str, owner: &str, project: Option<&str>) -> HostPort {
        HostPort {
            host_ip: ip.into(),
            port,
            protocol: proto.into(),
            owner: owner.into(),
            project: project.map(str::to_string),
        }
    }

    #[test]
    fn parse_compose_config() {
        let cfg = json!({
            "name": "app",
            "services": {
                "web": { "ports": [
                    {"target": 80, "published": "8080", "protocol": "tcp"},
                    {"target": 443, "protocol": "tcp"},
                    {"host_ip": "127.0.0.1", "target": 9000, "published": "9000-9001", "protocol": "udp"}
                ]},
                "db": {}
            }
        });
        let ports = from_compose_config(&cfg, &[]);
        assert_eq!(
            ports,
            vec![
                hp("", 8080, "tcp", "web", Some("app")),
                hp("127.0.0.1", 9000, "udp", "web", Some("app")),
                hp("127.0.0.1", 9001, "udp", "web", Some("app")),
            ]
        );
        assert!(from_compose_config(&cfg, &["db".into()]).is_empty());
    }

    #[test]
    fn find_conflicts() {
        let in_use = vec![
            hp("0.0.0.0", 8080, "tcp", "other-web-1", Some("other")),
            hp("0.0.0.0", 9000, "tcp", "app-web-1", Some("app")),
            hp("192.168.1.10", 53, "udp", "dns", None),
        ];
        let wanted = vec![
            hp("", 8080, "tcp", "web", Some("app")), // taken by another project
            hp("", 9000, "tcp", "web", Some("app")), // own container: fine
            hp("", 8080, "udp", "web", Some("app")), // other protocol: fine
            hp("127.0.0.1", 53, "udp", "dns", Some("app")), // other address: fine
            hp("", 53, "udp", "dns2", Some("app")),  // all addresses: conflict
            hp("", 7000, "tcp", "a", Some("app")),
            hp("", 7000, "tcp", "b", Some("app")), // twice within the project
        ];
        let c = conflicts(&wanted, &in_use);
        assert_eq!(c.len(), 4, "{c:?}");
        assert!(c[0].contains("8080/tcp") && c[0].contains("other-web-1"));
        assert!(c[1].contains("53/udp is published twice") && c[1].contains("'dns2'"));
        assert!(c[2].contains("53/udp (service 'dns2')") && c[2].contains("container 'dns'"));
        assert!(c[3].contains("7000/tcp is published twice"));
    }

    #[test]
    fn ranges() {
        assert_eq!(expand_range("80"), vec![80]);
        assert_eq!(expand_range("80-82"), vec![80, 81, 82]);
        assert!(expand_range("x").is_empty());
        assert!(expand_range("0").is_empty());
    }
}
