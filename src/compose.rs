//! Compose-Unterstützung: Projekte finden (Labels + Dateisystem), Pfade absichern,
//! das gebündelte `docker-compose`-Binary ausführen.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use bollard::{Docker, query_parameters::ListContainersOptions};
use serde::Serialize;
use tokio::process::Command;

use crate::{config::Config, util::truncate_tail};

const LABEL_PROJECT: &str = "com.docker.compose.project";
const LABEL_WORKDIR: &str = "com.docker.compose.project.working_dir";
const LABEL_FILES: &str = "com.docker.compose.project.config_files";

/// Dateinamen, die als Compose-Datei gelesen/geschrieben werden dürfen.
pub fn is_compose_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem_ok = lower.starts_with("compose") || lower.starts_with("docker-compose");
    let ext_ok = lower.ends_with(".yaml") || lower.ends_with(".yml");
    stem_ok && ext_ok && !lower.contains('/')
}

const DEFAULT_FILES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

#[derive(Debug, Clone, Serialize)]
pub struct ComposeProject {
    pub name: String,
    pub working_dir: PathBuf,
    pub config_files: Vec<PathBuf>,
    /// Liegt unter einem erlaubten Compose-Root → darf gesteuert werden.
    pub managed: bool,
    pub containers_running: usize,
    pub containers_total: usize,
    /// "labels", "filesystem" oder "labels+filesystem"
    pub source: String,
}

#[derive(Clone)]
pub struct Compose {
    cfg: Arc<Config>,
    docker: Arc<Docker>,
}

pub struct RunOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub output: String,
}

impl Compose {
    pub fn new(cfg: Arc<Config>, docker: Arc<Docker>) -> Self {
        Self { cfg, docker }
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.cfg.compose_roots
    }

    /// Kanonischen Pfad prüfen: liegt er unter einem Compose-Root?
    pub fn is_within_roots(&self, path: &Path) -> bool {
        match std::fs::canonicalize(path) {
            Ok(p) => self.cfg.compose_roots.iter().any(|r| p.starts_with(r)),
            Err(_) => false,
        }
    }

    /// Alle bekannten Compose-Projekte (laufende über Labels, gestoppte über Dateisystem-Scan).
    pub async fn discover(&self) -> Result<Vec<ComposeProject>, String> {
        let mut projects: BTreeMap<String, ComposeProject> = BTreeMap::new();

        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(|e| format!("Docker-API: {e}"))?;

        for c in containers {
            let Some(labels) = c.labels else { continue };
            let Some(name) = labels.get(LABEL_PROJECT) else {
                continue;
            };
            let running = matches!(
                c.state,
                Some(bollard::models::ContainerSummaryStateEnum::RUNNING)
            );
            let entry = projects
                .entry(name.clone())
                .or_insert_with(|| project_from_labels(name, &labels));
            entry.containers_total += 1;
            if running {
                entry.containers_running += 1;
            }
        }

        let roots = self.cfg.compose_roots.clone();
        let found = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for root in &roots {
                scan_dir(root, 0, &mut out);
            }
            out
        })
        .await
        .map_err(|e| e.to_string())?;

        for (dir, file) in found {
            let name = project_name_for(&dir, &file);
            match projects.get_mut(&name) {
                Some(p) => {
                    if p.source == "labels" {
                        p.source = "labels+filesystem".into();
                    }
                    if p.working_dir.as_os_str().is_empty() {
                        p.working_dir = dir.clone();
                    }
                    if p.config_files.is_empty() {
                        p.config_files = vec![file];
                    }
                }
                None => {
                    projects.insert(
                        name.clone(),
                        ComposeProject {
                            name,
                            working_dir: dir,
                            config_files: vec![file],
                            managed: false,
                            containers_running: 0,
                            containers_total: 0,
                            source: "filesystem".into(),
                        },
                    );
                }
            }
        }

        let mut list: Vec<ComposeProject> = projects.into_values().collect();
        for p in &mut list {
            p.managed = self.is_managed(p);
        }
        Ok(list)
    }

    fn is_managed(&self, p: &ComposeProject) -> bool {
        !p.working_dir.as_os_str().is_empty()
            && !p.config_files.is_empty()
            && self.is_within_roots(&p.working_dir)
            && p.config_files.iter().all(|f| self.is_within_roots(f))
    }

    /// Schneller Weg: Projekt nur über die Labels seiner Container finden (ein API-Aufruf,
    /// kein Dateisystem-Scan). `None`, wenn es keine Container mit vollständigen Labels gibt.
    async fn project_by_labels(&self, name: &str) -> Result<Option<ComposeProject>, String> {
        let filters =
            HashMap::from([("label".to_string(), vec![format!("{LABEL_PROJECT}={name}")])]);
        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .map_err(|e| format!("Docker-API: {e}"))?;
        let Some(labels) = containers.iter().find_map(|c| c.labels.as_ref()) else {
            return Ok(None);
        };
        let p = project_from_labels(name, labels);
        let complete = !p.working_dir.as_os_str().is_empty() && !p.config_files.is_empty();
        Ok(complete.then_some(p))
    }

    /// Projekt per Name finden und prüfen, dass es gesteuert werden darf.
    pub async fn managed_project(&self, name: &str) -> Result<ComposeProject, String> {
        let mut p = match self.project_by_labels(name).await? {
            Some(p) => p,
            None => self
                .discover()
                .await?
                .into_iter()
                .find(|p| p.name == name)
                .ok_or_else(|| {
                    format!(
                        "Compose-Projekt '{name}' nicht gefunden (compose_list_projects zeigt alle)"
                    )
                })?,
        };
        if !self.is_managed(&p) {
            return Err(format!(
                "Projekt '{name}' liegt außerhalb der erlaubten Compose-Roots ({}) oder die Dateien sind \
                 im Container nicht unter demselben Pfad gemountet ({})",
                fmt_roots(self.roots()),
                p.working_dir.display()
            ));
        }
        p.managed = true;
        Ok(p)
    }

    /// `docker-compose` für ein Projekt ausführen.
    pub async fn run(
        &self,
        project: &ComposeProject,
        args: &[String],
    ) -> Result<RunOutput, String> {
        let mut cmd = Command::new(&self.cfg.compose_bin);
        cmd.arg("--ansi")
            .arg("never")
            .arg("--progress")
            .arg("plain")
            .arg("--project-name")
            .arg(&project.name)
            .arg("--project-directory")
            .arg(&project.working_dir);
        for f in &project.config_files {
            cmd.arg("-f").arg(f);
        }
        cmd.args(args);
        self.exec(cmd).await
    }

    /// Syntax/Schema einer Compose-Datei prüfen, ohne etwas zu starten.
    pub async fn validate(&self, project_dir: &Path, file: &Path) -> Result<RunOutput, String> {
        let mut cmd = Command::new(&self.cfg.compose_bin);
        cmd.arg("--ansi")
            .arg("never")
            .arg("--project-directory")
            .arg(project_dir)
            .arg("-f")
            .arg(file)
            .arg("config")
            .arg("--quiet");
        self.exec(cmd).await
    }

    async fn exec(&self, mut cmd: Command) -> Result<RunOutput, String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("COMPOSE_ANSI", "never")
            .env("COMPOSE_STATUS_STDOUT", "1");
        tracing::info!(?cmd, "compose");
        let child = cmd
            .spawn()
            .map_err(|e| format!("Konnte '{}' nicht starten: {e}", self.cfg.compose_bin))?;
        let out = tokio::time::timeout(self.cfg.compose_timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                format!(
                    "Timeout nach {}s (COMPOSE_MCP_COMPOSE_TIMEOUT_SECS)",
                    self.cfg.compose_timeout.as_secs()
                )
            })?
            .map_err(|e| e.to_string())?;

        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        let err = String::from_utf8_lossy(&out.stderr);
        if !err.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&err);
        }
        Ok(RunOutput {
            success: out.status.success(),
            exit_code: out.status.code(),
            output: truncate_tail(&text, self.cfg.max_output_bytes),
        })
    }

    /// Pfad einer Compose-Datei auflösen (absolut oder relativ zum ersten Root) und absichern.
    /// `allow_missing`: Datei (und fehlende Elternordner) dürfen noch nicht existieren.
    pub fn resolve_compose_file(
        &self,
        input: &str,
        allow_missing: bool,
    ) -> Result<PathBuf, String> {
        let first_root = self
            .cfg
            .compose_roots
            .first()
            .ok_or("Keine COMPOSE_MCP_COMPOSE_ROOTS konfiguriert")?;
        let raw = Path::new(input.trim());
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("'..' ist in Pfaden nicht erlaubt".into());
        }
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            first_root.join(raw)
        };
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Pfad ohne Dateinamen")?;
        if !is_compose_filename(file_name) {
            return Err(format!(
                "'{file_name}' ist kein Compose-Dateiname (erlaubt: compose*.yaml/yml, docker-compose*.yaml/yml)"
            ));
        }

        // Nächsten existierenden Vorfahren kanonisieren und gegen die Roots prüfen.
        let mut existing = path.parent().ok_or("Pfad ohne Elternordner")?.to_path_buf();
        while !existing.exists() {
            if !allow_missing {
                return Err(format!("Ordner {} existiert nicht", existing.display()));
            }
            existing = existing
                .parent()
                .ok_or("Kein existierender Elternordner gefunden")?
                .to_path_buf();
        }
        let canon = std::fs::canonicalize(&existing).map_err(|e| e.to_string())?;
        if !self.cfg.compose_roots.iter().any(|r| canon.starts_with(r)) {
            return Err(format!(
                "{} liegt außerhalb der erlaubten Compose-Roots ({})",
                path.display(),
                fmt_roots(self.roots())
            ));
        }
        if path.exists() {
            // Symlink-Ziel der Datei selbst ebenfalls prüfen.
            let target = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
            if !self.cfg.compose_roots.iter().any(|r| target.starts_with(r)) {
                return Err("Datei ist ein Symlink außerhalb der Compose-Roots".into());
            }
        } else if !allow_missing {
            return Err(format!("{} existiert nicht", path.display()));
        }
        Ok(path)
    }
}

/// Projekt aus den Compose-Labels eines Containers (ohne Containerzähler).
fn project_from_labels(name: &str, labels: &HashMap<String, String>) -> ComposeProject {
    ComposeProject {
        name: name.to_string(),
        working_dir: labels
            .get(LABEL_WORKDIR)
            .map(PathBuf::from)
            .unwrap_or_default(),
        config_files: labels
            .get(LABEL_FILES)
            .map(|f| {
                f.split(',')
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default(),
        managed: false,
        containers_running: 0,
        containers_total: 0,
        source: "labels".into(),
    }
}

pub fn fmt_roots(roots: &[PathBuf]) -> String {
    if roots.is_empty() {
        return "keine konfiguriert".into();
    }
    roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Ordner bis Tiefe 3 nach Compose-Dateien durchsuchen. Unterhalb eines Projektordners
/// wird nicht weiter gesucht (dort liegen meist nur Daten).
fn scan_dir(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    for f in DEFAULT_FILES {
        let candidate = dir.join(f);
        if candidate.is_file() {
            out.push((dir.to_path_buf(), candidate));
            return;
        }
    }
    if depth >= 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.starts_with('@') || name == "node_modules" {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            scan_dir(&entry.path(), depth + 1, out);
        }
    }
}

/// Projektname wie Compose ihn bildet: top-level `name:` aus der Datei, sonst Ordnername normalisiert.
fn project_name_for(dir: &Path, file: &Path) -> String {
    if let Ok(content) = std::fs::read_to_string(file) {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("name:") {
                let n = rest.trim().trim_matches(['"', '\'']);
                if !n.is_empty() && !n.contains('$') {
                    return normalize_name(n);
                }
            }
        }
    }
    normalize_name(
        &dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    )
}

fn normalize_name(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect::<String>()
        .trim_start_matches(['_', '-'])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_filenames() {
        assert!(is_compose_filename("compose.yaml"));
        assert!(is_compose_filename("docker-compose.override.yml"));
        assert!(!is_compose_filename(".env"));
        assert!(!is_compose_filename("compose.json"));
        assert!(!is_compose_filename("evil.yaml"));
    }

    #[test]
    fn names() {
        assert_eq!(normalize_name("My App.v2"), "myappv2");
        assert_eq!(normalize_name("_oxwire"), "oxwire");
    }
}
