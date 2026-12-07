//! Extra files beyond compose files: paths the user grants explicitly via
//! COMPOSE_MCP_READ_PATHS / COMPOSE_MCP_WRITE_PATHS, e.g. a Traefik configuration.

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::{compose::is_compose_filename, config::Grant};

/// Directory depth and number of files `list` walks through, per grant.
const LIST_MAX_DEPTH: usize = 4;
const LIST_MAX_FILES: usize = 500;

/// File names that are never readable or writable, even inside a granted directory:
/// env files, private keys, ACME certificate stores, password files.
pub fn is_secret_name(name: &str) -> bool {
    let mut n = name.to_ascii_lowercase();
    // `acme.json.bak` is as secret as `acme.json`.
    for suffix in [".bak", ".old", ".orig", "~"] {
        while let Some(stripped) = n.strip_suffix(suffix) {
            n = stripped.to_string();
        }
    }
    n.starts_with(".env")
        || (n.starts_with("acme") && n.ends_with(".json"))
        || n.contains("htpasswd")
        || ["id_rsa", "id_ecdsa", "id_ed25519"]
            .iter()
            .any(|p| n.starts_with(p))
        || [".key", ".pem", ".p12", ".pfx", ".jks", ".kdbx"]
            .iter()
            .any(|e| n.ends_with(e))
}

#[derive(Debug, Serialize)]
pub struct ListedFile {
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct ListedGrant {
    pub path: PathBuf,
    pub writable: bool,
    pub files: Vec<ListedFile>,
    /// The listing stopped at LIST_MAX_FILES.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

pub struct Files {
    grants: Vec<Grant>,
}

impl Files {
    pub fn new(grants: Vec<Grant>) -> Self {
        Self { grants }
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    pub fn any_writable(&self) -> bool {
        self.grants.iter().any(|g| g.writable)
    }

    /// Does a grant cover this canonical path (for writing: a writable grant)?
    fn covered(&self, canon: &Path, write: bool) -> bool {
        self.grants.iter().any(|g| {
            (!write || g.writable)
                && if g.dir {
                    canon.starts_with(&g.path)
                } else {
                    canon == g.path
                }
        })
    }

    /// Resolve an absolute path inside a grant. Reading needs an existing regular file.
    /// Writing may create a new file (and missing directories) below a writable directory grant.
    pub fn resolve(&self, input: &str, write: bool) -> Result<PathBuf, String> {
        let raw = Path::new(input.trim());
        if !raw.is_absolute() {
            return Err("Path must be absolute (file_list shows the granted files)".into());
        }
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("'..' is not allowed in paths".into());
        }
        let name = raw
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Path has no file name")?;
        check_name(name, write)?;
        let not_granted = || {
            format!(
                "{} is not {} (COMPOSE_MCP_{}_PATHS)",
                raw.display(),
                if write {
                    "granted for writing"
                } else {
                    "granted"
                },
                if write { "WRITE" } else { "READ" }
            )
        };

        if raw.exists() {
            let canon = std::fs::canonicalize(raw).map_err(|e| e.to_string())?;
            if !canon.is_file() {
                return Err(format!("{} is not a regular file", raw.display()));
            }
            // A symlink may point to a secret file or out of the grant.
            if let Some(target) = canon.file_name().and_then(|n| n.to_str()) {
                check_name(target, write)?;
            }
            if !self.covered(&canon, write) {
                return Err(not_granted());
            }
            return Ok(canon);
        }
        if !write {
            return Err(format!("{} does not exist", raw.display()));
        }

        // New file: the nearest existing ancestor must lie in a writable directory grant.
        let mut existing = raw.parent().ok_or("Path has no parent directory")?;
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or("No existing parent directory found")?;
        }
        let canon = std::fs::canonicalize(existing).map_err(|e| e.to_string())?;
        let in_dir_grant = self
            .grants
            .iter()
            .any(|g| g.writable && g.dir && canon.starts_with(&g.path));
        if !in_dir_grant {
            return Err(not_granted());
        }
        Ok(raw.to_path_buf())
    }

    /// All files below the grants (without hidden and secret files).
    pub fn list(&self) -> Vec<ListedGrant> {
        self.grants
            .iter()
            .map(|g| {
                let mut files = Vec::new();
                if g.dir {
                    walk(&g.path, &g.path, 0, &mut files);
                } else if let Ok(meta) = std::fs::metadata(&g.path) {
                    files.push(ListedFile {
                        path: g.path.clone(),
                        size: meta.len(),
                    });
                }
                let truncated = files.len() > LIST_MAX_FILES;
                files.truncate(LIST_MAX_FILES);
                ListedGrant {
                    path: g.path.clone(),
                    writable: g.writable,
                    files,
                    truncated,
                }
            })
            .collect()
    }
}

fn check_name(name: &str, write: bool) -> Result<(), String> {
    if is_secret_name(name) {
        return Err(format!(
            "'{name}' looks like a secret (env file, key, certificate store) and is never accessible"
        ));
    }
    if write && is_compose_filename(name) {
        return Err(format!(
            "'{name}' is a compose file: use compose_write_file, which validates it"
        ));
    }
    Ok(())
}

/// Collects files below `dir`. Symlinked directories are not followed (no loops),
/// symlinked files only if they point inside the grant `root`.
fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<ListedFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() > LIST_MAX_FILES {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || is_secret_name(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if depth + 1 < LIST_MAX_DEPTH {
                walk(root, &entry.path(), depth + 1, out);
            }
        } else if let Ok(meta) = std::fs::metadata(entry.path())
            && meta.is_file()
            && (!ft.is_symlink()
                || std::fs::canonicalize(entry.path()).is_ok_and(|c| c.starts_with(root)))
        {
            out.push(ListedFile {
                path: entry.path(),
                size: meta.len(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names() {
        for n in [
            ".env",
            ".env.prod",
            "acme.json",
            "acme-staging.json",
            "acme.json.bak",
            "server.key",
            "cert.PEM",
            "users.htpasswd",
            "id_ed25519",
        ] {
            assert!(is_secret_name(n), "{n}");
        }
        for n in [
            "traefik.yml",
            "dynamic.yaml",
            "middlewares.toml",
            "config.json",
        ] {
            assert!(!is_secret_name(n), "{n}");
        }
    }

    fn setup() -> (PathBuf, Files) {
        let base = std::env::temp_dir().join(format!("compose-mcp-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dyn/sub")).unwrap();
        std::fs::create_dir_all(base.join("other")).unwrap();
        for f in [
            "traefik.yml",
            "acme.json",
            "dyn/a.yml",
            "dyn/sub/b.yml",
            "dyn/.hidden",
            "other/x.yml",
        ] {
            std::fs::write(base.join(f), "x: 1\n").unwrap();
        }
        std::os::unix::fs::symlink(base.join("other/x.yml"), base.join("dyn/link.yml")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let files = Files::new(vec![
            Grant {
                path: base.join("traefik.yml"),
                dir: false,
                writable: false,
            },
            Grant {
                path: base.join("dyn"),
                dir: true,
                writable: true,
            },
        ]);
        (base, files)
    }

    #[test]
    fn resolve_and_list() {
        let (base, files) = setup();
        let p = |s: &str| base.join(s).to_string_lossy().into_owned();

        assert!(files.resolve(&p("traefik.yml"), false).is_ok());
        assert!(files.resolve(&p("traefik.yml"), true).is_err()); // read-only grant
        assert!(files.resolve(&p("dyn/sub/b.yml"), true).is_ok());
        assert!(files.resolve(&p("dyn/new/c.yml"), true).is_ok()); // new file in write grant
        assert!(files.resolve(&p("dyn/new/c.yml"), false).is_err()); // does not exist
        assert!(files.resolve(&p("acme.json"), false).is_err()); // secret
        assert!(files.resolve(&p("other/x.yml"), false).is_err()); // not granted
        assert!(files.resolve(&p("dyn/link.yml"), false).is_err()); // symlink out of the grant
        assert!(files.resolve(&p("dyn/../other/x.yml"), false).is_err());
        assert!(files.resolve("dyn/a.yml", false).is_err()); // relative
        assert!(files.resolve(&p("dyn/compose.yaml"), true).is_err()); // compose file

        let listed = files.list();
        let names: Vec<String> = listed
            .iter()
            .flat_map(|g| &g.files)
            .map(|f| {
                f.path
                    .strip_prefix(&base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["traefik.yml", "dyn/a.yml", "dyn/sub/b.yml"]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
