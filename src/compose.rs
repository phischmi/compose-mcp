//! Compose support: discover projects (labels + filesystem), guard paths,
//! run the bundled `docker-compose` binary.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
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

/// File names that may be read/written as a compose file.
pub fn is_compose_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem_ok = lower.starts_with("compose") || lower.starts_with("docker-compose");
    let ext_ok = lower.ends_with(".yaml") || lower.ends_with(".yml");
    stem_ok && ext_ok && !lower.contains('/')
}

/// Environment variables of compose-mcp that docker-compose gets to see.
const PASSED_ENV: [&str; 7] = [
    "PATH",
    "HOME",
    "TZ",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
];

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
    /// Lies below an allowed compose root, so it may be controlled.
    pub managed: bool,
    pub containers_running: usize,
    pub containers_total: usize,
    /// "labels", "filesystem" or "labels+filesystem"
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

    /// Is the canonical path below a compose root?
    pub fn is_within_roots(&self, path: &Path) -> bool {
        match std::fs::canonicalize(path) {
            Ok(p) => self.cfg.compose_roots.iter().any(|r| p.starts_with(r)),
            Err(_) => false,
        }
    }

    /// All known compose projects (running ones via labels, stopped ones via a filesystem scan).
    pub async fn discover(&self) -> Result<Vec<ComposeProject>, String> {
        let mut projects: BTreeMap<String, ComposeProject> = BTreeMap::new();

        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(|e| format!("Docker API: {e}"))?;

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

    /// Fast path: find a project by its containers' labels only (one API call, no
    /// filesystem scan). `None` if there is no container with complete labels.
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
            .map_err(|e| format!("Docker API: {e}"))?;
        let Some(labels) = containers.iter().find_map(|c| c.labels.as_ref()) else {
            return Ok(None);
        };
        let p = project_from_labels(name, labels);
        let complete = !p.working_dir.as_os_str().is_empty() && !p.config_files.is_empty();
        Ok(complete.then_some(p))
    }

    /// Find a project by name and check that it may be controlled.
    pub async fn managed_project(&self, name: &str) -> Result<ComposeProject, String> {
        let mut p = match self.project_by_labels(name).await? {
            Some(p) => p,
            None => self
                .discover()
                .await?
                .into_iter()
                .find(|p| p.name == name)
                .ok_or_else(|| {
                    format!("Compose project '{name}' not found (compose_list_projects lists all)")
                })?,
        };
        if !self.is_managed(&p) {
            return Err(format!(
                "Project '{name}' is outside the allowed compose roots ({}), or its files are not \
                 mounted under the same path inside the container ({})",
                fmt_roots(self.roots()),
                p.working_dir.display()
            ));
        }
        p.managed = true;
        Ok(p)
    }

    /// Run `docker-compose` for a project.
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

    /// Check syntax/schema of a compose file without starting anything.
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

    /// `compose config --format json` for a set of files: the fully resolved model
    /// (interpolated with the project's `.env`). Only for internal checks – it contains
    /// environment values and must never be returned to the client.
    pub async fn config_json(
        &self,
        project_dir: &Path,
        files: &[PathBuf],
        project_name: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let mut cmd = Command::new(&self.cfg.compose_bin);
        cmd.arg("--ansi")
            .arg("never")
            .arg("--project-directory")
            .arg(project_dir);
        if let Some(name) = project_name {
            cmd.arg("--project-name").arg(name);
        }
        for f in files {
            cmd.arg("-f").arg(f);
        }
        cmd.arg("config").arg("--format").arg("json");
        let out = self.exec_output(cmd).await?;
        if !out.status.success() {
            return Err(truncate_tail(
                &String::from_utf8_lossy(&out.stderr),
                self.cfg.max_output_bytes,
            ));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("compose config: {e}"))
    }

    async fn exec(&self, cmd: Command) -> Result<RunOutput, String> {
        let out = self.exec_output(cmd).await?;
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

    async fn exec_output(&self, mut cmd: Command) -> Result<std::process::Output, String> {
        // Only pass on what docker-compose needs: compose files must not be able to
        // interpolate compose-mcp's own settings such as ${COMPOSE_MCP_TOKEN}.
        cmd.env_clear();
        for key in PASSED_ENV {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("COMPOSE_ANSI", "never")
            .env("COMPOSE_STATUS_STDOUT", "1");
        tracing::info!(?cmd, "compose");
        let child = cmd
            .spawn()
            .map_err(|e| format!("Could not start '{}': {e}", self.cfg.compose_bin))?;
        let out = tokio::time::timeout(self.cfg.compose_timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                format!(
                    "Timed out after {}s (COMPOSE_MCP_COMPOSE_TIMEOUT_SECS)",
                    self.cfg.compose_timeout.as_secs()
                )
            })?
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Names in the project's `.env` (never the values) and the variables its compose
    /// files need but `.env` does not define.
    pub async fn env_overview(&self, project: &ComposeProject) -> Result<EnvOverview, String> {
        let env_path = project.working_dir.join(".env");
        let mut ov = EnvOverview {
            file: env_path.clone(),
            exists: env_path.is_file(),
            ..Default::default()
        };
        if ov.exists {
            if !self.is_within_roots(&env_path) {
                return Err(".env is a symlink pointing outside the compose roots".into());
            }
            let content = tokio::fs::read_to_string(&env_path)
                .await
                .map_err(|e| format!("{}: {e}", env_path.display()))?;
            (ov.defined, ov.empty) = env_file_keys(&content);
        }
        let mut needed = BTreeSet::new();
        for f in &project.config_files {
            let f = self.resolve_compose_file(&f.to_string_lossy(), false)?;
            let content = tokio::fs::read_to_string(&f)
                .await
                .map_err(|e| format!("{}: {e}", f.display()))?;
            needed.extend(vars_without_default(&content));
        }
        ov.missing = needed
            .into_iter()
            .filter(|v| !ov.defined.contains(v))
            .collect();
        Ok(ov)
    }

    /// Set one variable in the project's `.env` (created with mode 0600 if missing).
    /// The previous file is kept as `.env.bak`. Returns whether the key existed before.
    pub async fn env_set(
        &self,
        project: &ComposeProject,
        key: &str,
        value: &str,
        overwrite: bool,
    ) -> Result<bool, String> {
        let env_path = project.working_dir.join(".env");
        let line = env_line(key, value)?;
        let existed_file = env_path.exists();
        let old = if existed_file {
            if !env_path.is_file() || !self.is_within_roots(&env_path) {
                return Err(".env is not a regular file inside the compose roots".into());
            }
            tokio::fs::read_to_string(&env_path)
                .await
                .map_err(|e| format!("{}: {e}", env_path.display()))?
        } else {
            String::new()
        };
        let (new, existed_key) = replace_env_key(&old, key, &line);
        if existed_key && !overwrite {
            return Err(format!(
                "{key} is already set in .env. Pass overwrite=true to replace it – careful with \
                 passwords a service has already initialized its data with (e.g. a database)."
            ));
        }
        if existed_file {
            let bak = project.working_dir.join(".env.bak");
            tokio::fs::copy(&env_path, &bak)
                .await
                .map_err(|e| format!("Backup failed: {e}"))?;
            // Written in place: keeps owner, mode and inode of the existing file.
            tokio::fs::write(&env_path, new)
                .await
                .map_err(|e| format!("{}: {e}", env_path.display()))?;
        } else {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let path = env_path.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                    .and_then(|mut f| f.write_all(new.as_bytes()))
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{}: {e}", env_path.display()))?;
        }
        Ok(existed_key)
    }

    /// Resolve and guard the path of a compose file (absolute, or relative to the first root).
    /// `allow_missing`: the file (and missing parent directories) may not exist yet.
    pub fn resolve_compose_file(
        &self,
        input: &str,
        allow_missing: bool,
    ) -> Result<PathBuf, String> {
        let first_root = self
            .cfg
            .compose_roots
            .first()
            .ok_or("No COMPOSE_MCP_COMPOSE_ROOTS configured")?;
        let raw = Path::new(input.trim());
        if raw.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("'..' is not allowed in paths".into());
        }
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            first_root.join(raw)
        };
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Path has no file name")?;
        if !is_compose_filename(file_name) {
            return Err(format!(
                "'{file_name}' is not a compose file name (allowed: compose*.yaml/yml, docker-compose*.yaml/yml)"
            ));
        }

        // Canonicalize the nearest existing ancestor and check it against the roots.
        let mut existing = path
            .parent()
            .ok_or("Path has no parent directory")?
            .to_path_buf();
        while !existing.exists() {
            if !allow_missing {
                return Err(format!("Directory {} does not exist", existing.display()));
            }
            existing = existing
                .parent()
                .ok_or("No existing parent directory found")?
                .to_path_buf();
        }
        let canon = std::fs::canonicalize(&existing).map_err(|e| e.to_string())?;
        if !self.cfg.compose_roots.iter().any(|r| canon.starts_with(r)) {
            return Err(format!(
                "{} is outside the allowed compose roots ({})",
                path.display(),
                fmt_roots(self.roots())
            ));
        }
        if path.exists() {
            // Also check the symlink target of the file itself.
            let target = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
            if !self.cfg.compose_roots.iter().any(|r| target.starts_with(r)) {
                return Err("File is a symlink pointing outside the compose roots".into());
            }
        } else if !allow_missing {
            return Err(format!("{} does not exist", path.display()));
        }
        Ok(path)
    }
}

/// Project from a container's compose labels (without container counts).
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

#[derive(Debug, Default, Serialize)]
pub struct EnvOverview {
    pub file: PathBuf,
    pub exists: bool,
    /// Variable names defined in `.env`
    pub defined: Vec<String>,
    /// Defined, but with an empty value
    pub empty: Vec<String>,
    /// Used in the compose files without a default, but not defined in `.env`
    pub missing: Vec<String>,
}

/// Variable names of an env file and those of them with an empty value.
fn env_file_keys(content: &str) -> (Vec<String>, Vec<String>) {
    let (mut defined, mut empty) = (Vec::new(), Vec::new());
    for line in content.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value.starts_with('#') || value == "\"\"" || value == "''" {
            empty.push(key.to_string());
        }
        defined.push(key.to_string());
    }
    (defined, empty)
}

/// A valid `KEY=value` line for compose's .env parser. Plain values stay unquoted;
/// anything else is single-quoted (taken literally, no `$` interpolation).
fn env_line(key: &str, value: &str) -> Result<String, String> {
    let key_ok = !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !key_ok {
        return Err(format!(
            "'{key}' is not a valid variable name (letters, digits, _; not starting with a digit)"
        ));
    }
    if value.contains(['\n', '\r', '\0']) {
        return Err("The value must be a single line".into());
    }
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.,:/@+%=~^".contains(c));
    if plain {
        Ok(format!("{key}={value}"))
    } else if !value.contains('\'') {
        Ok(format!("{key}='{value}'"))
    } else {
        Err("Values containing a single quote are not supported here; set it by hand".into())
    }
}

/// Replace every definition of `key` with `line` (at the position of the first one) or
/// append it. Returns the new content and whether the key was defined before.
fn replace_env_key(content: &str, key: &str, line: &str) -> (String, bool) {
    let mut out = String::with_capacity(content.len() + line.len() + 1);
    let mut found = false;
    for l in content.lines() {
        let t = l.trim_start();
        let t = t.strip_prefix("export ").unwrap_or(t);
        let is_key = t
            .split_once('=')
            .is_some_and(|(k, _)| k.trim() == key && !t.starts_with('#'));
        if is_key {
            if !found {
                out.push_str(line);
                out.push('\n');
                found = true;
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    if !found {
        out.push_str(line);
        out.push('\n');
    }
    (out, found)
}

/// Random alphanumeric string from the OS RNG.
pub fn random_secret(len: usize) -> Result<String, String> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        getrandom::fill(&mut buf).map_err(|e| format!("No randomness available: {e}"))?;
        for b in buf {
            // Rejection sampling: 248 = 4 * 62, keeps the distribution uniform.
            if b < 248 && out.len() < len {
                out.push(CHARS[(b % 62) as usize] as char);
            }
        }
    }
    Ok(out)
}

/// Variables a compose file interpolates without a default (`${A}`, `$A`, `${A:?err}`;
/// not `${A:-x}`, `${A-x}`, `${A:+x}`, `$$A`). Comment lines are skipped.
fn vars_without_default(content: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in content.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let b = line.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] != b'$' {
                i += 1;
                continue;
            }
            if b.get(i + 1) == Some(&b'$') {
                i += 2;
                continue;
            }
            let braced = b.get(i + 1) == Some(&b'{');
            let start = i + 1 + usize::from(braced);
            let mut end = start;
            while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
                end += 1;
            }
            if end > start && !b[start].is_ascii_digit() {
                let rest = &line[end..];
                let has_default =
                    braced && [":-", "-", ":+", "+"].iter().any(|op| rest.starts_with(op));
                if !has_default {
                    out.insert(line[start..end].to_string());
                }
            }
            i = end.max(i + 1);
        }
    }
    out
}

pub fn fmt_roots(roots: &[PathBuf]) -> String {
    if roots.is_empty() {
        return "none configured".into();
    }
    roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Search directories up to depth 3 for compose files. The search stops at a project
/// directory (below it there is usually only data).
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

/// Project name as compose derives it: top-level `name:` from the file, else the normalized directory name.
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
    fn env_keys() {
        let (defined, empty) =
            env_file_keys("# comment\nA=1\nexport B=\"x\"\nC=\nD=''\n\nnot a line\nE = 2 # c\n");
        assert_eq!(defined, ["A", "B", "C", "D", "E"]);
        assert_eq!(empty, ["C", "D"]);
    }

    #[test]
    fn needed_vars() {
        let v = vars_without_default(
            "image: app:${TAG}\n\
             # ${COMMENTED}\n\
             x: ${HOST:-localhost} ${PORT-80} ${OPT:+y} $$ESCAPED $PLAIN ${REQ:?missing}\n\
             y: $1 ${_UNDER}",
        );
        let v: Vec<&str> = v.iter().map(String::as_str).collect();
        assert_eq!(v, ["PLAIN", "REQ", "TAG", "_UNDER"]);
    }

    #[test]
    fn env_lines() {
        assert_eq!(env_line("A", "x1-_.:/@").unwrap(), "A=x1-_.:/@");
        assert_eq!(env_line("A", "").unwrap(), "A=");
        assert_eq!(env_line("A", "a b$c#d").unwrap(), "A='a b$c#d'");
        assert!(env_line("A", "it's").is_err());
        assert!(env_line("A", "x\ny").is_err());
        assert!(env_line("1A", "x").is_err());
        assert!(env_line("A-B", "x").is_err());
        assert!(env_line("", "x").is_err());
    }

    #[test]
    fn env_replace() {
        let (s, f) = replace_env_key("A=1\n# B=old\nexport B=2\nC=3\nB=4", "B", "B=new");
        assert!(f);
        assert_eq!(s, "A=1\n# B=old\nB=new\nC=3\n");
        let (s, f) = replace_env_key("A=1", "BB", "BB=x");
        assert!(!f);
        assert_eq!(s, "A=1\nBB=x\n");
        let (s, _) = replace_env_key("", "A", "A=x");
        assert_eq!(s, "A=x\n");
    }

    #[test]
    fn secrets() {
        let a = random_secret(32).unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, random_secret(32).unwrap());
    }

    #[test]
    fn names() {
        assert_eq!(normalize_name("My App.v2"), "myappv2");
        assert_eq!(normalize_name("_oxwire"), "oxwire");
    }
}
