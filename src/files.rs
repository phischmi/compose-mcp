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

    /// The grant that decides about a canonical path: the most specific one covering it.
    /// So a file or subdirectory in READ_PATHS stays read-only inside a directory in
    /// WRITE_PATHS. If the same path is in both lists, read-only wins.
    fn grant_for(&self, canon: &Path) -> Option<&Grant> {
        self.grants
            .iter()
            .filter(|g| {
                if g.dir {
                    canon.starts_with(&g.path)
                } else {
                    canon == g.path
                }
            })
            .max_by_key(|g| (g.path.components().count(), !g.writable))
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
        check_docker_login(raw)?;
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
            check_docker_login(&canon)?;
            return match self.grant_for(&canon) {
                Some(g) if write && !g.writable => Err(read_only(raw)),
                Some(_) => Ok(canon),
                None => Err(not_granted()),
            };
        }
        if !write {
            return Err(format!("{} does not exist", raw.display()));
        }

        // New file: the grant deciding about the nearest existing ancestor must be a
        // writable directory grant.
        let mut existing = raw.parent().ok_or("Path has no parent directory")?;
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or("No existing parent directory found")?;
        }
        let canon = std::fs::canonicalize(existing).map_err(|e| e.to_string())?;
        match self.grant_for(&canon) {
            Some(g) if g.writable && g.dir => {}
            Some(g) if !g.writable => return Err(read_only(raw)),
            _ => return Err(not_granted()),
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
                // Each file is listed under the grant that decides about it.
                files.retain(|f| {
                    std::fs::canonicalize(&f.path)
                        .is_ok_and(|c| self.grant_for(&c).is_some_and(|d| std::ptr::eq(d, g)))
                });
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

fn read_only(path: &Path) -> String {
    format!(
        "{} is read-only (covered by a READ_PATHS grant, or the tier is below admin)",
        path.display()
    )
}

/// `.docker` directories hold registry logins (`config.json`).
fn check_docker_login(path: &Path) -> Result<(), String> {
    if path.components().any(|c| c.as_os_str() == ".docker") {
        return Err(format!(
            "{} lies in a .docker directory (registry logins) and is never accessible",
            path.display()
        ));
    }
    Ok(())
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
        std::fs::create_dir_all(base.join("dyn/.docker")).unwrap();
        for f in [
            "dyn/.docker/config.json",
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
        assert!(files.resolve(&p("dyn/.docker/config.json"), false).is_err()); // registry logins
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

    #[test]
    fn most_specific_grant_wins() {
        let base = std::env::temp_dir().join(format!("compose-mcp-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dyn/locked")).unwrap();
        for f in ["dyn/a.yml", "dyn/fixed.yml", "dyn/locked/b.yml"] {
            std::fs::write(base.join(f), "x: 1\n").unwrap();
        }
        let base = std::fs::canonicalize(&base).unwrap();
        let grant = |p: &str, dir: bool, writable: bool| Grant {
            path: base.join(p),
            dir,
            writable,
        };
        let files = Files::new(vec![
            grant("dyn", true, true),
            grant("dyn/fixed.yml", false, false),
            grant("dyn/locked", true, false),
        ]);
        let p = |s: &str| base.join(s).to_string_lossy().into_owned();

        assert!(files.resolve(&p("dyn/a.yml"), true).is_ok());
        assert!(files.resolve(&p("dyn/new.yml"), true).is_ok());
        assert!(files.resolve(&p("dyn/fixed.yml"), false).is_ok());
        assert!(files.resolve(&p("dyn/fixed.yml"), true).is_err());
        assert!(files.resolve(&p("dyn/locked/b.yml"), false).is_ok());
        assert!(files.resolve(&p("dyn/locked/b.yml"), true).is_err());
        assert!(files.resolve(&p("dyn/locked/new.yml"), true).is_err());
        assert!(files.resolve(&p("dyn/locked/sub/new.yml"), true).is_err());

        // Same path in both lists: read-only wins.
        let both = Files::new(vec![grant("dyn", true, true), grant("dyn", true, false)]);
        assert!(both.resolve(&p("dyn/a.yml"), true).is_err());

        // Every file appears once, under the grant that decides about it.
        let listed: Vec<(bool, Vec<String>)> = files
            .list()
            .into_iter()
            .map(|g| {
                let names = g
                    .files
                    .iter()
                    .map(|f| {
                        f.path
                            .strip_prefix(&base)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                (g.writable, names)
            })
            .collect();
        assert_eq!(
            listed,
            [
                (true, vec!["dyn/a.yml".to_string()]),
                (false, vec!["dyn/fixed.yml".to_string()]),
                (false, vec!["dyn/locked/b.yml".to_string()]),
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
