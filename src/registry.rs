//! Registry logins for private images: reads the `auths` of Docker's own `config.json`, the
//! file `docker login` writes and docker-compose uses by itself. Only lookups and pulls that
//! go through the engine API need it here. The credentials are never returned or logged.

use std::{collections::BTreeMap, path::PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use bollard::auth::DockerCredentials;
use serde::Deserialize;

/// Docker Hub's key in `config.json`.
const HUB_KEY: &str = "https://index.docker.io/v1/";
const HUB: &str = "docker.io";

#[derive(Default, Deserialize)]
struct DockerConfig {
    #[serde(default)]
    auths: BTreeMap<String, AuthEntry>,
    #[serde(default, rename = "credsStore")]
    creds_store: String,
    #[serde(default, rename = "credHelpers")]
    cred_helpers: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
struct AuthEntry {
    /// base64 of `user:password`
    #[serde(default)]
    auth: String,
    #[serde(default)]
    identitytoken: String,
}

/// `$DOCKER_CONFIG/config.json`, by default `~/.docker/config.json`.
fn config_path() -> Option<PathBuf> {
    let var = |key| std::env::var_os(key).filter(|v| !v.is_empty());
    let dir = var("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".docker")))?;
    Some(dir.join("config.json"))
}

/// Read on every use, so a new `docker login` works without a restart.
fn load() -> Result<DockerConfig, String> {
    let Some(path) = config_path() else {
        return Ok(DockerConfig::default());
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DockerConfig::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // Without serde's message: it can quote the content.
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "{}: not a valid Docker config (line {})",
            path.display(),
            e.line()
        )
    })
}

/// What the startup log says about registry logins: the registries, or why there are none.
pub fn summary() -> Result<String, String> {
    let cfg = load()?;
    let hosts = hosts(&cfg);
    if !hosts.is_empty() {
        return Ok(hosts.join(", "));
    }
    let path = config_path().unwrap_or_default();
    let reason = if !path.exists() {
        "not found"
    } else if !cfg.creds_store.is_empty() || !cfg.cred_helpers.is_empty() {
        "keeps its logins in a credential helper, which is not supported"
    } else {
        "contains no login"
    };
    Ok(format!("none ({} {reason})", path.display()))
}

/// Registries with a usable login.
fn hosts(cfg: &DockerConfig) -> Vec<String> {
    let mut hosts: Vec<String> = cfg
        .auths
        .iter()
        .filter(|(key, entry)| credentials(key, entry).is_some())
        .map(|(key, _)| key_host(key).to_string())
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The login for an image's registry, if there is one.
pub fn login_for(image_ref: &str) -> Option<DockerCredentials> {
    match load() {
        Ok(cfg) => find(&cfg, image_ref),
        Err(e) => {
            tracing::warn!("Registry logins not readable: {e}");
            None
        }
    }
}

fn find(cfg: &DockerConfig, image_ref: &str) -> Option<DockerCredentials> {
    let host = image_host(image_ref);
    let exact = if host == HUB { HUB_KEY } else { host };
    // The exact key first: `docker login` also stores helper entries for Docker Hub
    // (…/v1/access-token) that would match by host.
    cfg.auths
        .get_key_value(exact)
        .into_iter()
        .chain(cfg.auths.iter().filter(|(key, _)| key_host(key) == host))
        .find_map(|(key, entry)| credentials(key, entry))
}

fn credentials(key: &str, entry: &AuthEntry) -> Option<DockerCredentials> {
    let decoded = STANDARD.decode(entry.auth.trim()).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, password) = decoded.split_once(':').unwrap_or_default();
    let filled = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let creds = DockerCredentials {
        username: filled(user),
        password: filled(password.trim_end_matches('\0')),
        identitytoken: filled(&entry.identitytoken),
        serveraddress: Some(key.to_string()),
        ..Default::default()
    };
    (creds.password.is_some() || creds.identitytoken.is_some()).then_some(creds)
}

/// Registry host of an image reference; `docker.io` if it names none.
fn image_host(image_ref: &str) -> &str {
    match image_ref.split_once('/') {
        Some((host, _)) if host.contains(['.', ':']) || host == "localhost" => canonical(host),
        _ => HUB,
    }
}

/// Host of a key in `auths`: a plain host, or a URL for Docker Hub and old entries.
fn key_host(key: &str) -> &str {
    let key = key
        .strip_prefix("https://")
        .or_else(|| key.strip_prefix("http://"))
        .unwrap_or(key);
    canonical(key.split('/').next().unwrap_or(key))
}

fn canonical(host: &str) -> &str {
    match host {
        "index.docker.io" | "registry-1.docker.io" => HUB,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(json: &str) -> DockerConfig {
        serde_json::from_str(json).unwrap()
    }

    fn user(cfg: &DockerConfig, image: &str) -> Option<String> {
        find(cfg, image)?.username
    }

    #[test]
    fn host_names() {
        assert_eq!(image_host("nginx:alpine"), HUB);
        assert_eq!(image_host("me/app"), HUB);
        assert_eq!(image_host("docker.io/me/app"), HUB);
        assert_eq!(image_host("ghcr.io/me/app:1"), "ghcr.io");
        assert_eq!(image_host("nas:5000/app"), "nas:5000");
        assert_eq!(image_host("localhost/app"), "localhost");
        assert_eq!(key_host(HUB_KEY), HUB);
        assert_eq!(key_host("https://ghcr.io"), "ghcr.io");
    }

    #[test]
    fn finds_login() {
        // alice:s3:cret, hub:pw, helper:pw
        let c = cfg(r#"{"auths": {
                "ghcr.io": {"auth": "YWxpY2U6czM6Y3JldA=="},
                "https://index.docker.io/v1/": {"auth": "aHViOnB3"},
                "https://index.docker.io/v1/access-token": {"auth": "aGVscGVyOnB3"}
            }, "currentContext": "x"}"#);
        let ghcr = find(&c, "ghcr.io/me/app:1").unwrap();
        assert_eq!(ghcr.username.as_deref(), Some("alice"));
        assert_eq!(ghcr.password.as_deref(), Some("s3:cret"));
        assert_eq!(user(&c, "me/app").as_deref(), Some("hub"));
        assert_eq!(hosts(&c), ["docker.io", "ghcr.io"]);
        // A login never goes to another registry.
        assert!(find(&c, "quay.io/me/app").is_none());
        assert!(find(&c, "ghcr.io.evil.example/me/app").is_none());
    }

    #[test]
    fn unusable_entries() {
        // Credential helpers leave an empty entry behind.
        let c = cfg(
            r#"{"auths": {"ghcr.io": {}, "quay.io": {"auth": "%%"}}, "credsStore": "desktop"}"#,
        );
        assert!(hosts(&c).is_empty());
        assert_eq!(c.creds_store, "desktop");
        assert!(find(&c, "ghcr.io/me/app").is_none());
        assert!(find(&c, "quay.io/me/app").is_none());
        assert!(find(&cfg("{}"), "nginx").is_none());
    }
}
