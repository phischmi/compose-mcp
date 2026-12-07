use std::{collections::HashMap, sync::Arc};

use bollard::{
    Docker,
    container::LogOutput,
    models::ContainerStatsResponse,
    query_parameters::{
        CreateImageOptions, ListContainersOptions, ListImagesOptions, ListNetworksOptions,
        ListVolumesOptions, LogsOptions, PruneImagesOptions, RemoveContainerOptions,
        RemoveImageOptions, RestartContainerOptions, StartContainerOptions, StatsOptions,
        StopContainerOptions,
    },
};
use futures::{StreamExt, TryStreamExt, future::join_all};
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    compose::{Compose, ComposeProject, RunOutput, fmt_roots},
    config::{Config, Tier},
    files::Files,
    util::{drop_keys, human_bytes, redact_env_list, short_id, to_json, truncate_tail},
};

type ToolResult = Result<String, String>;

/// Our own container/compose project – protected against being stopped.
#[derive(Debug, Default)]
pub struct SelfInfo {
    pub container_id: Option<String>,
    pub container_name: Option<String>,
    pub project: Option<String>,
    pub service: Option<String>,
}

impl SelfInfo {
    pub async fn detect(docker: &Docker) -> Self {
        let Ok(hostname) = std::fs::read_to_string("/etc/hostname") else {
            return Self::default();
        };
        let Ok(info) = docker.inspect_container(hostname.trim(), None).await else {
            return Self::default();
        };
        let labels = info.config.and_then(|c| c.labels).unwrap_or_default();
        Self {
            container_id: info.id,
            container_name: info.name.map(|n| n.trim_start_matches('/').to_string()),
            project: labels.get("com.docker.compose.project").cloned(),
            service: labels.get("com.docker.compose.service").cloned(),
        }
    }

    fn is_me(&self, container: &str) -> bool {
        let c = container.trim_start_matches('/');
        self.container_name.as_deref() == Some(c)
            || self
                .container_id
                .as_deref()
                .is_some_and(|id| c.len() >= 6 && id.starts_with(c))
    }
}

#[derive(Clone)]
pub struct ComposeMcp {
    docker: Arc<Docker>,
    compose: Compose,
    files: Arc<Files>,
    cfg: Arc<Config>,
    me: Arc<SelfInfo>,
    tool_router: ToolRouter<Self>,
}

// ---------- Parameter ----------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContainerRef {
    /// Container name or ID
    pub container: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContainerListParams {
    /// Include stopped containers (default: true)
    #[serde(default)]
    pub all: Option<bool>,
    /// Only containers of this compose project
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LogsParams {
    /// Container name or ID
    pub container: String,
    /// Number of lines from the end (default 100, max 5000)
    #[serde(default)]
    pub tail: Option<u32>,
    /// Only logs newer than this: relative like "15m", "2h", "1d" or a unix timestamp
    #[serde(default)]
    pub since: Option<String>,
    /// Case-insensitive substring filter applied to the lines
    #[serde(default)]
    pub grep: Option<String>,
    /// Prefix lines with timestamps (default false)
    #[serde(default)]
    pub timestamps: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatsParams {
    /// Container name or ID; omit for all running containers
    #[serde(default)]
    pub container: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectRef {
    /// Compose project name (see compose_list_projects)
    pub project: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProjectServices {
    /// Compose project name (see compose_list_projects)
    pub project: String,
    /// Limit to these services (default: all)
    #[serde(default)]
    pub services: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeLogsParams {
    /// Compose project name
    pub project: String,
    /// Limit to these services (default: all)
    #[serde(default)]
    pub services: Vec<String>,
    /// Lines per container from the end (default 100, max 2000)
    #[serde(default)]
    pub tail: Option<u32>,
    /// Only logs newer than this, e.g. "15m", "2h" or an RFC3339 timestamp
    #[serde(default)]
    pub since: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeReadParams {
    /// Compose project name – reads all its compose files
    #[serde(default)]
    pub project: Option<String>,
    /// Alternatively a path to a compose file (absolute, or relative to the first compose root)
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeUpParams {
    /// Compose project name
    pub project: String,
    /// Limit to these services (default: all)
    #[serde(default)]
    pub services: Vec<String>,
    /// Pull policy: "always", "missing" (default) or "never"
    #[serde(default)]
    pub pull: Option<String>,
    /// Recreate containers even if config/image are unchanged
    #[serde(default)]
    pub force_recreate: bool,
    /// Remove containers for services no longer in the compose file
    #[serde(default)]
    pub remove_orphans: bool,
    /// Wait until services are running/healthy, up to 120s (default true).
    /// Set false for one-shot jobs that exit on their own.
    #[serde(default)]
    pub wait: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeDownParams {
    /// Compose project name
    pub project: String,
    /// Also remove named volumes declared in the compose file (admin tier only, DATA LOSS)
    #[serde(default)]
    pub remove_volumes: bool,
    /// Remove containers for services no longer in the compose file
    #[serde(default)]
    pub remove_orphans: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeWriteParams {
    /// Target compose file: absolute path, or relative to the first compose root, e.g. "myapp/compose.yaml".
    /// Missing directories are created. Must be named compose*.yaml/yml or docker-compose*.yaml/yml.
    pub path: String,
    /// Complete new file content (YAML)
    pub content: String,
    /// Run `compose up -d` for the project afterwards (default false)
    #[serde(default)]
    pub deploy: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileRef {
    /// Absolute path of a granted file (see file_list)
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileWriteParams {
    /// Absolute path inside a writable grant (see file_list). New files and missing
    /// directories may be created inside a granted directory.
    pub path: String,
    /// Complete new file content
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImageRef {
    /// Image reference, e.g. "ghcr.io/owner/app:1.2" or "nginx:alpine"
    pub image: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemoveParams {
    /// Container name or ID / image reference
    pub target: String,
    /// Force removal (running container / image in use)
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PruneParams {
    /// Remove all unused images, not just dangling ones (default false)
    #[serde(default)]
    pub all_unused: bool,
}

// ---------- Helpers ----------

fn derr(e: bollard::errors::Error) -> String {
    format!("Docker API: {e}")
}

/// Service names are passed to docker-compose as arguments – flags such as
/// `--follow` or `--force-recreate` must not slip in this way.
fn check_services(services: &[String]) -> Result<(), String> {
    match services
        .iter()
        .find(|s| s.trim().is_empty() || s.starts_with('-'))
    {
        Some(bad) => Err(format!("Invalid service name '{bad}'")),
        None => Ok(()),
    }
}

fn parse_since(s: &str) -> Result<i32, String> {
    let s = s.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return i32::try_from(ts).map_err(|_| "Invalid timestamp".into());
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: i64 = num
        .parse()
        .map_err(|_| format!("'{s}' is not a duration (e.g. 15m, 2h, 1d)"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        _ => return Err(format!("'{s}': expected unit s, m, h or d")),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    i32::try_from(now - secs).map_err(|_| "Duration out of range".into())
}

fn split_image(image: &str) -> (String, String) {
    // Only split off a tag if ':' comes after the last '/' (do not mistake a registry port).
    if image.contains('@') {
        return (image.to_string(), String::new());
    }
    let last_slash = image.rfind('/').map_or(0, |i| i + 1);
    match image[last_slash..].rfind(':') {
        Some(i) => (
            image[..last_slash + i].to_string(),
            image[last_slash + i + 1..].to_string(),
        ),
        None => (image.to_string(), "latest".to_string()),
    }
}

fn run_result(action: &str, project: &str, out: RunOutput) -> ToolResult {
    let head = if out.success {
        format!("✔ compose {action} for '{project}' succeeded")
    } else {
        format!(
            "✘ compose {action} for '{project}' failed (exit code {})",
            out.exit_code.map_or("?".into(), |c| c.to_string())
        )
    };
    let text = if out.output.trim().is_empty() {
        head
    } else {
        format!("{head}\n\n{}", out.output)
    };
    if out.success { Ok(text) } else { Err(text) }
}

fn cpu_percent(s: &ContainerStatsResponse) -> Option<f64> {
    let cpu = s.cpu_stats.as_ref()?;
    let pre = s.precpu_stats.as_ref()?;
    let total = cpu.cpu_usage.as_ref()?.total_usage? as f64;
    let pre_total = pre.cpu_usage.as_ref()?.total_usage.unwrap_or(0) as f64;
    let sys = cpu.system_cpu_usage? as f64;
    let pre_sys = pre.system_cpu_usage.unwrap_or(0) as f64;
    let cpus = cpu.online_cpus.unwrap_or(1) as f64;
    let (dc, ds) = (total - pre_total, sys - pre_sys);
    (ds > 0.0 && dc >= 0.0).then(|| (dc / ds) * cpus * 100.0)
}

fn stats_summary(name: &str, s: &ContainerStatsResponse) -> Value {
    let mem = s.memory_stats.as_ref();
    let usage = mem.and_then(|m| m.usage).unwrap_or(0);
    let cache = mem
        .and_then(|m| m.stats.as_ref())
        .and_then(|st| {
            st.get("inactive_file")
                .or_else(|| st.get("total_inactive_file"))
                .copied()
        })
        .unwrap_or(0);
    let used = usage.saturating_sub(cache);
    let limit = mem.and_then(|m| m.limit).unwrap_or(0);
    let (rx, tx) = s
        .networks
        .as_ref()
        .map(|n| {
            n.values().fold((0u64, 0u64), |(r, t), v| {
                (r + v.rx_bytes.unwrap_or(0), t + v.tx_bytes.unwrap_or(0))
            })
        })
        .unwrap_or((0, 0));
    json!({
        "name": name,
        "cpu_percent": cpu_percent(s).map(|c| (c * 10.0).round() / 10.0),
        "memory": human_bytes(used),
        "memory_limit": if limit > 0 && limit < u64::MAX / 2 { Some(human_bytes(limit)) } else { None },
        "net_rx": human_bytes(rx),
        "net_tx": human_bytes(tx),
        "pids": s.pids_stats.as_ref().and_then(|p| p.current),
    })
}

// ---------- Tools: read ----------

#[tool_router(router = read_router)]
impl ComposeMcp {
    /// Docker engine version, container counts and which compose-mcp tier/compose roots are active.
    #[tool(annotations(read_only_hint = true))]
    async fn docker_info(&self) -> ToolResult {
        let v = self.docker.version().await.map_err(derr)?;
        let info = self.docker.info().await.map_err(derr)?;
        to_json(&json!({
            "engine_version": v.version,
            "api_version": v.api_version,
            "os": info.operating_system,
            "kernel": info.kernel_version,
            "cpus": info.ncpu,
            "memory": info.mem_total.map(|m| human_bytes(m as u64)),
            "containers": info.containers,
            "containers_running": info.containers_running,
            "images": info.images,
            "compose-mcp": {
                "version": env!("CARGO_PKG_VERSION"),
                "tier": self.cfg.tier.as_str(),
                "compose_roots": self.compose.roots(),
                "granted_paths": self.files.grants(),
                "own_container": self.me.container_name,
                "own_project": self.me.project,
            }
        }))
    }

    /// List containers with state, health, image, ports and compose project.
    #[tool(annotations(read_only_hint = true))]
    async fn container_list(&self, Parameters(p): Parameters<ContainerListParams>) -> ToolResult {
        let mut filters = HashMap::new();
        if let Some(proj) = &p.project {
            filters.insert(
                "label".to_string(),
                vec![format!("com.docker.compose.project={proj}")],
            );
        }
        let list = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: p.all.unwrap_or(true),
                filters: (!filters.is_empty()).then_some(filters),
                ..Default::default()
            }))
            .await
            .map_err(derr)?;
        let rows: Vec<Value> = list
            .into_iter()
            .map(|c| {
                let labels = c.labels.unwrap_or_default();
                let ports: Vec<String> = c
                    .ports
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|pt| {
                        pt.public_port.map(|pp| {
                            format!("{}:{}->{}", pt.ip.unwrap_or_default(), pp, pt.private_port)
                        })
                    })
                    .collect();
                json!({
                    "name": c.names.and_then(|n| n.into_iter().next()).map(|n| n.trim_start_matches('/').to_string()),
                    "id": c.id.as_deref().map(short_id),
                    "image": c.image,
                    "state": c.state.map(|s| s.to_string()),
                    "status": c.status,
                    "health": c.health.and_then(|h| h.status).map(|s| s.to_string()),
                    "project": labels.get("com.docker.compose.project"),
                    "service": labels.get("com.docker.compose.service"),
                    "ports": ports,
                })
            })
            .collect();
        to_json(&rows)
    }

    /// Detailed container info (config, state, health log, mounts, networks, restart policy).
    /// Environment variable values are redacted.
    #[tool(annotations(read_only_hint = true))]
    async fn container_inspect(&self, Parameters(p): Parameters<ContainerRef>) -> ToolResult {
        let info = self
            .docker
            .inspect_container(&p.container, None)
            .await
            .map_err(derr)?;
        let mut v = serde_json::to_value(info).map_err(|e| e.to_string())?;
        drop_keys(
            &mut v,
            &[
                "GraphDriver",
                "Storage",
                "ResolvConfPath",
                "HostnamePath",
                "HostsPath",
                "LogPath",
                "ExecIDs",
                "MountLabel",
                "ProcessLabel",
                "AppArmorProfile",
            ],
        );
        if let Some(env) = v.get_mut("Config").and_then(|c| c.get_mut("Env")) {
            redact_env_list(env);
        }
        let s = to_json(&v)?;
        Ok(truncate_tail(&s, self.cfg.max_output_bytes))
    }

    /// Container logs (stdout+stderr). Use tail/since/grep to keep output small.
    #[tool(annotations(read_only_hint = true))]
    async fn container_logs(&self, Parameters(p): Parameters<LogsParams>) -> ToolResult {
        let tail = p.tail.unwrap_or(100).clamp(1, 5000);
        let since = p
            .since
            .as_deref()
            .map(parse_since)
            .transpose()?
            .unwrap_or(0);
        let mut stream = self.docker.logs(
            &p.container,
            Some(LogsOptions {
                stdout: true,
                stderr: true,
                follow: false,
                since,
                timestamps: p.timestamps.unwrap_or(false),
                tail: tail.to_string(),
                ..Default::default()
            }),
        );
        let needle = p.grep.as_ref().map(|g| g.to_lowercase());
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(derr)?;
            let msg = match chunk {
                LogOutput::StdErr { message }
                | LogOutput::StdOut { message }
                | LogOutput::Console { message } => message,
                LogOutput::StdIn { .. } => continue,
            };
            let text = String::from_utf8_lossy(&msg);
            for line in text.split_inclusive('\n') {
                if needle
                    .as_ref()
                    .is_none_or(|n| line.to_lowercase().contains(n))
                {
                    out.push_str(line);
                }
            }
        }
        if out.is_empty() {
            return Ok("(no log lines)".into());
        }
        Ok(truncate_tail(&out, self.cfg.max_output_bytes))
    }

    /// CPU %, memory, network and PIDs for one container or all running containers (takes ~2s).
    #[tool(annotations(read_only_hint = true))]
    async fn container_stats(&self, Parameters(p): Parameters<StatsParams>) -> ToolResult {
        let names: Vec<String> = match p.container {
            Some(c) => vec![c],
            None => self
                .docker
                .list_containers(None::<ListContainersOptions>)
                .await
                .map_err(derr)?
                .into_iter()
                .filter_map(|c| c.names.and_then(|n| n.into_iter().next()))
                .map(|n| n.trim_start_matches('/').to_string())
                .collect(),
        };
        let docker = self.docker.clone();
        let results = join_all(names.into_iter().map(|name| {
            let docker = docker.clone();
            async move {
                let s = docker
                    .stats(
                        &name,
                        Some(StatsOptions {
                            stream: false,
                            one_shot: false,
                        }),
                    )
                    .try_next()
                    .await;
                match s {
                    Ok(Some(s)) => stats_summary(&name, &s),
                    Ok(None) => json!({ "name": name, "error": "no data" }),
                    Err(e) => json!({ "name": name, "error": e.to_string() }),
                }
            }
        }))
        .await;
        to_json(&results)
    }

    /// List local images (tags, size, created, containers using it).
    #[tool(annotations(read_only_hint = true))]
    async fn image_list(&self) -> ToolResult {
        let imgs = self
            .docker
            .list_images(Some(ListImagesOptions {
                all: false,
                ..Default::default()
            }))
            .await
            .map_err(derr)?;
        let rows: Vec<Value> = imgs
            .into_iter()
            .map(|i| {
                json!({
                    "id": short_id(&i.id),
                    "tags": i.repo_tags,
                    "size": human_bytes(i.size.max(0) as u64),
                    "created": i.created,
                    "containers": i.containers,
                })
            })
            .collect();
        to_json(&rows)
    }

    /// List Docker networks.
    #[tool(annotations(read_only_hint = true))]
    async fn network_list(&self) -> ToolResult {
        let nets = self
            .docker
            .list_networks(None::<ListNetworksOptions>)
            .await
            .map_err(derr)?;
        let rows: Vec<Value> = nets
            .into_iter()
            .map(|n| {
                json!({
                    "name": n.name,
                    "driver": n.driver,
                    "scope": n.scope,
                    "internal": n.internal,
                    "subnets": n.ipam.and_then(|i| i.config).unwrap_or_default().into_iter().filter_map(|c| c.subnet).collect::<Vec<_>>(),
                    "project": n.labels.and_then(|l| l.get("com.docker.compose.project").cloned()),
                })
            })
            .collect();
        to_json(&rows)
    }

    /// List Docker volumes.
    #[tool(annotations(read_only_hint = true))]
    async fn volume_list(&self) -> ToolResult {
        let vols = self
            .docker
            .list_volumes(None::<ListVolumesOptions>)
            .await
            .map_err(derr)?;
        let rows: Vec<Value> = vols
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|v| {
                json!({
                    "name": v.name,
                    "driver": v.driver,
                    "mountpoint": v.mountpoint,
                    "project": v.labels.get("com.docker.compose.project"),
                })
            })
            .collect();
        to_json(&rows)
    }

    /// List compose projects: running ones (via labels) and stopped ones found under the compose roots.
    /// `managed: true` means compose-mcp may control it.
    #[tool(annotations(read_only_hint = true))]
    async fn compose_list_projects(&self) -> ToolResult {
        let list = self.compose.discover().await?;
        to_json(&json!({
            "compose_roots": self.compose.roots(),
            "projects": list,
        }))
    }

    /// `compose ps` for a project (all services incl. stopped, JSON lines).
    #[tool(annotations(read_only_hint = true))]
    async fn compose_ps(&self, Parameters(p): Parameters<ProjectRef>) -> ToolResult {
        let proj = self.compose.managed_project(&p.project).await?;
        let out = self
            .compose
            .run(
                &proj,
                &[
                    "ps".into(),
                    "--all".into(),
                    "--format".into(),
                    "json".into(),
                ],
            )
            .await?;
        run_result("ps", &proj.name, out)
    }

    /// Logs of all (or selected) services of a compose project.
    #[tool(annotations(read_only_hint = true))]
    async fn compose_logs(&self, Parameters(p): Parameters<ComposeLogsParams>) -> ToolResult {
        check_services(&p.services)?;
        let proj = self.compose.managed_project(&p.project).await?;
        let mut args = vec![
            "logs".to_string(),
            "--no-color".into(),
            "--tail".into(),
            p.tail.unwrap_or(100).clamp(1, 2000).to_string(),
        ];
        if let Some(since) = p.since {
            args.push(format!("--since={since}"));
        }
        args.extend(p.services);
        let out = self.compose.run(&proj, &args).await?;
        run_result("logs", &proj.name, out)
    }

    /// Read compose file(s) – either all files of a project or a single file by path.
    /// Only files named compose*/docker-compose* (.yaml/.yml) below the compose roots are readable.
    #[tool(annotations(read_only_hint = true))]
    async fn compose_read_file(&self, Parameters(p): Parameters<ComposeReadParams>) -> ToolResult {
        let files = match (p.project, p.path) {
            (Some(name), None) => {
                let proj = self.compose.managed_project(&name).await?;
                proj.config_files
            }
            (None, Some(path)) => vec![self.compose.resolve_compose_file(&path, false)?],
            _ => return Err("Give exactly one of 'project' or 'path'".into()),
        };
        let mut out = String::new();
        for f in files {
            let f = self
                .compose
                .resolve_compose_file(&f.to_string_lossy(), false)?;
            let content = tokio::fs::read_to_string(&f)
                .await
                .map_err(|e| format!("{}: {e}", f.display()))?;
            out.push_str(&format!("# ===== {} =====\n{content}\n", f.display()));
        }
        Ok(truncate_tail(&out, self.cfg.max_output_bytes))
    }

    /// Variable names defined in a project's .env file (values are never shown), which of them
    /// are empty, and which variables the compose files use without a default but .env lacks.
    #[tool(annotations(read_only_hint = true))]
    async fn compose_env_keys(&self, Parameters(p): Parameters<ProjectRef>) -> ToolResult {
        let proj = self.compose.managed_project(&p.project).await?;
        to_json(&self.compose.env_overview(&proj).await?)
    }
}

// ---------- Tools: granted files ----------

#[tool_router(router = files_read_router)]
impl ComposeMcp {
    /// List the extra files and directories the user granted (e.g. a Traefik configuration),
    /// with the files in them and whether they are writable. Secret files are never listed.
    #[tool(annotations(read_only_hint = true))]
    async fn file_list(&self) -> ToolResult {
        let files = self.files.clone();
        let list = tokio::task::spawn_blocking(move || files.list())
            .await
            .map_err(|e| e.to_string())?;
        to_json(&list)
    }

    /// Read a granted file (absolute path, see file_list). Text files only.
    #[tool(annotations(read_only_hint = true))]
    async fn file_read(&self, Parameters(p): Parameters<FileRef>) -> ToolResult {
        let path = self.files.resolve(&p.path, false)?;
        let size = tokio::fs::metadata(&path)
            .await
            .map_err(|e| e.to_string())?
            .len();
        if size > self.cfg.max_output_bytes as u64 {
            return Err(format!(
                "{} is too large ({}, limit COMPOSE_MCP_MAX_OUTPUT_BYTES)",
                path.display(),
                human_bytes(size)
            ));
        }
        let bytes = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|_| format!("{} is not a text file", path.display()))
    }
}

#[tool_router(router = files_write_router)]
impl ComposeMcp {
    /// Create or overwrite a file inside a writable grant (absolute path, see file_list).
    /// The previous version is kept as <file>.bak. The content is not validated, so read the
    /// file first and keep its format. Traefik reloads files placed directly in its watched
    /// directory by itself (not in subdirectories); other services, and Traefik's static
    /// configuration, need container_restart to pick up the change.
    #[tool(annotations(destructive_hint = true))]
    async fn file_write(&self, Parameters(p): Parameters<FileWriteParams>) -> ToolResult {
        let mut path = self.files.resolve(&p.path, true)?;
        let existed = path.exists();
        if !existed {
            let dir = path.parent().ok_or("Path has no directory")?;
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| e.to_string())?;
            // Check again now that the directories exist (rules out symlink tricks).
            path = self.files.resolve(&p.path, true)?;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if existed {
            tokio::fs::copy(&path, path.with_file_name(format!("{name}.bak")))
                .await
                .map_err(|e| format!("Backup failed: {e}"))?;
        }
        // Written in place, not via rename: a file bind-mounted on its own into another
        // container (e.g. traefik.yml) keeps its inode, so the container sees the change.
        tokio::fs::write(&path, &p.content)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(if existed {
            format!("✔ {} updated (backup: {name}.bak)", path.display())
        } else {
            format!("✔ {} created", path.display())
        })
    }
}

// ---------- Tools: operate ----------

impl ComposeMcp {
    fn guard_self_container(&self, container: &str, action: &str) -> Result<(), String> {
        if self.me.is_me(container) {
            return Err(format!(
                "'{container}' is compose-mcp itself – {action} would cut the current connection. Please do it manually."
            ));
        }
        Ok(())
    }

    /// Blocks actions that would hit our own container
    /// (our whole project, or explicitly our own service).
    fn guard_self_project(
        &self,
        project: &ComposeProject,
        services: &[String],
        action: &str,
    ) -> Result<(), String> {
        let own_project = self.me.project.as_deref() == Some(project.name.as_str());
        let hits_me = services.is_empty()
            || self
                .me
                .service
                .as_ref()
                .is_none_or(|s| services.contains(s));
        if own_project && hits_me {
            return Err(format!(
                "Project '{}' contains compose-mcp itself – {action} would cut the current connection. Please do it manually.",
                project.name
            ));
        }
        Ok(())
    }

    async fn simple_compose(
        &self,
        action: &str,
        p: ProjectServices,
        protect_self: bool,
    ) -> ToolResult {
        check_services(&p.services)?;
        let proj = self.compose.managed_project(&p.project).await?;
        if protect_self {
            self.guard_self_project(&proj, &p.services, &format!("compose {action}"))?;
        }
        let mut args = vec![action.to_string()];
        args.extend(p.services);
        let out = self.compose.run(&proj, &args).await?;
        run_result(action, &proj.name, out)
    }
}

#[tool_router(router = operate_router)]
impl ComposeMcp {
    /// Start a stopped container.
    #[tool(annotations(destructive_hint = false))]
    async fn container_start(&self, Parameters(p): Parameters<ContainerRef>) -> ToolResult {
        self.docker
            .start_container(&p.container, None::<StartContainerOptions>)
            .await
            .map_err(derr)?;
        Ok(format!("✔ {} started", p.container))
    }

    /// Stop a running container (10s grace period).
    #[tool(annotations(destructive_hint = false))]
    async fn container_stop(&self, Parameters(p): Parameters<ContainerRef>) -> ToolResult {
        self.guard_self_container(&p.container, "stopping")?;
        self.docker
            .stop_container(
                &p.container,
                Some(StopContainerOptions {
                    t: Some(10),
                    signal: None,
                }),
            )
            .await
            .map_err(derr)?;
        Ok(format!("✔ {} stopped", p.container))
    }

    /// Restart a container.
    #[tool(annotations(destructive_hint = false))]
    async fn container_restart(&self, Parameters(p): Parameters<ContainerRef>) -> ToolResult {
        self.guard_self_container(&p.container, "restarting")?;
        self.docker
            .restart_container(
                &p.container,
                Some(RestartContainerOptions {
                    t: Some(10),
                    signal: None,
                }),
            )
            .await
            .map_err(derr)?;
        Ok(format!("✔ {} restarted", p.container))
    }

    /// Pull an image from its registry.
    #[tool(annotations(destructive_hint = false))]
    async fn image_pull(&self, Parameters(p): Parameters<ImageRef>) -> ToolResult {
        let (repo, tag) = split_image(&p.image);
        let mut stream = self.docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(repo),
                tag: (!tag.is_empty()).then_some(tag),
                ..Default::default()
            }),
            None,
            None,
        );
        let mut last = String::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.map_err(derr)?;
            if let Some(s) = ev.status {
                last = s;
            }
        }
        Ok(format!("✔ {}: {last}", p.image))
    }

    /// `compose up -d` – create/update and start a project (or selected services).
    #[tool(annotations(destructive_hint = false))]
    async fn compose_up(&self, Parameters(p): Parameters<ComposeUpParams>) -> ToolResult {
        check_services(&p.services)?;
        let proj = self.compose.managed_project(&p.project).await?;
        let pull = p.pull.as_deref().unwrap_or("missing");
        if !["always", "missing", "never"].contains(&pull) {
            return Err("pull must be 'always', 'missing' or 'never'".into());
        }
        if p.force_recreate {
            self.guard_self_project(&proj, &p.services, "compose up --force-recreate")?;
        }
        let mut args = vec!["up".to_string(), "-d".into(), "--pull".into(), pull.into()];
        if p.wait.unwrap_or(true) {
            args.extend(["--wait".into(), "--wait-timeout".into(), "120".into()]);
        }
        if p.force_recreate {
            args.push("--force-recreate".into());
        }
        if p.remove_orphans {
            args.push("--remove-orphans".into());
        }
        args.extend(p.services);
        let out = self.compose.run(&proj, &args).await?;
        run_result("up", &proj.name, out)
    }

    /// `compose down` – stop and remove a project's containers and networks (volumes are kept
    /// unless remove_volumes=true, which needs the admin tier).
    #[tool(annotations(destructive_hint = true))]
    async fn compose_down(&self, Parameters(p): Parameters<ComposeDownParams>) -> ToolResult {
        if p.remove_volumes && self.cfg.tier < Tier::Admin {
            return Err("remove_volumes requires COMPOSE_MCP_TIER=admin".into());
        }
        let proj = self.compose.managed_project(&p.project).await?;
        self.guard_self_project(&proj, &[], "compose down")?;
        let mut args = vec!["down".to_string()];
        if p.remove_volumes {
            args.push("--volumes".into());
        }
        if p.remove_orphans {
            args.push("--remove-orphans".into());
        }
        let out = self.compose.run(&proj, &args).await?;
        run_result("down", &proj.name, out)
    }

    /// `compose restart` for a project or selected services.
    #[tool(annotations(destructive_hint = false))]
    async fn compose_restart(&self, Parameters(p): Parameters<ProjectServices>) -> ToolResult {
        self.simple_compose("restart", p, true).await
    }

    /// `compose stop` for a project or selected services (containers are kept).
    #[tool(annotations(destructive_hint = false))]
    async fn compose_stop(&self, Parameters(p): Parameters<ProjectServices>) -> ToolResult {
        self.simple_compose("stop", p, true).await
    }

    /// `compose start` for a project or selected services (existing containers only).
    #[tool(annotations(destructive_hint = false))]
    async fn compose_start(&self, Parameters(p): Parameters<ProjectServices>) -> ToolResult {
        self.simple_compose("start", p, false).await
    }

    /// `compose pull` – fetch newer images for a project without restarting.
    /// Follow with compose_up to apply.
    #[tool(annotations(destructive_hint = false))]
    async fn compose_pull(&self, Parameters(p): Parameters<ProjectServices>) -> ToolResult {
        self.simple_compose("pull", p, false).await
    }
}

// ---------- Tools: admin ----------

#[tool_router(router = admin_router)]
impl ComposeMcp {
    /// Create or overwrite a compose file. The content is validated with `compose config` first;
    /// the previous version is kept as <file>.bak. Optionally deploys right away.
    #[tool(annotations(destructive_hint = true))]
    async fn compose_write_file(
        &self,
        Parameters(p): Parameters<ComposeWriteParams>,
    ) -> ToolResult {
        let path = self.compose.resolve_compose_file(&p.path, true)?;
        let dir = path.parent().ok_or("Path has no directory")?.to_path_buf();
        // Remember the directories we create – they are removed again on errors.
        let mut created: Vec<std::path::PathBuf> = Vec::new();
        let mut d = dir.as_path();
        while !d.exists() {
            created.push(d.to_path_buf());
            d = d.parent().ok_or("Path has no directory")?;
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        let cleanup = |dirs: Vec<std::path::PathBuf>| async move {
            for d in dirs {
                let _ = tokio::fs::remove_dir(&d).await;
            }
        };
        // Check again after creating (rules out symlinks in the new path).
        if !self.compose.is_within_roots(&dir) {
            cleanup(created).await;
            return Err("Target directory is outside the compose roots".into());
        }

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("compose.yaml");
        let tmp = dir.join(format!(".compose-mcp-{file_name}.tmp"));
        tokio::fs::write(&tmp, &p.content)
            .await
            .map_err(|e| e.to_string())?;
        let check = self.compose.validate(&dir, &tmp).await;
        let check = match check {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                cleanup(created).await;
                return Err(e);
            }
        };
        if !check.success {
            let _ = tokio::fs::remove_file(&tmp).await;
            cleanup(created).await;
            return Err(format!(
                "✘ Validation failed, nothing written:\n{}",
                check.output
            ));
        }

        let existed = path.exists();
        if existed {
            let bak = dir.join(format!("{file_name}.bak"));
            tokio::fs::copy(&path, &bak)
                .await
                .map_err(|e| format!("Backup failed: {e}"))?;
        }
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| e.to_string())?;
        let mut msg = format!(
            "✔ {} {} (validated{})",
            path.display(),
            if existed { "updated" } else { "created" },
            if existed {
                format!(", Backup: {file_name}.bak")
            } else {
                String::new()
            }
        );

        if p.deploy {
            // Resolve the project afresh via the filesystem (the name may come from `name:`).
            let all = self.compose.discover().await?;
            let proj = all
                .into_iter()
                .find(|pr| pr.managed && pr.config_files.iter().any(|f| f == &path))
                .ok_or(
                    "Written, but the project for deploy was not found – call compose_up yourself",
                )?;
            let out = self
                .compose
                .run(
                    &proj,
                    &[
                        "up".into(),
                        "-d".into(),
                        "--wait".into(),
                        "--wait-timeout".into(),
                        "120".into(),
                    ],
                )
                .await?;
            let res = run_result("up", &proj.name, out);
            msg = match res {
                Ok(t) => format!("{msg}\n\n{t}"),
                Err(t) => return Err(format!("{msg}\n\n{t}")),
            };
        }
        Ok(msg)
    }

    /// Remove a container.
    #[tool(annotations(destructive_hint = true))]
    async fn container_remove(&self, Parameters(p): Parameters<RemoveParams>) -> ToolResult {
        self.guard_self_container(&p.target, "removing")?;
        self.docker
            .remove_container(
                &p.target,
                Some(RemoveContainerOptions {
                    force: p.force,
                    v: false,
                    link: false,
                }),
            )
            .await
            .map_err(derr)?;
        Ok(format!("✔ Container {} removed", p.target))
    }

    /// Remove an image.
    #[tool(annotations(destructive_hint = true))]
    async fn image_remove(&self, Parameters(p): Parameters<RemoveParams>) -> ToolResult {
        let res = self
            .docker
            .remove_image(
                &p.target,
                Some(RemoveImageOptions {
                    force: p.force,
                    ..Default::default()
                }),
                None,
            )
            .await
            .map_err(derr)?;
        Ok(format!("✔ {} removed ({} entries)", p.target, res.len()))
    }

    /// Remove unused images (dangling only, or all unused with all_unused=true).
    #[tool(annotations(destructive_hint = true))]
    async fn image_prune(&self, Parameters(p): Parameters<PruneParams>) -> ToolResult {
        let mut filters = HashMap::new();
        filters.insert("dangling".to_string(), vec![(!p.all_unused).to_string()]);
        let res = self
            .docker
            .prune_images(Some(PruneImagesOptions {
                filters: Some(filters),
            }))
            .await
            .map_err(derr)?;
        Ok(format!(
            "✔ {} images removed, {} reclaimed",
            res.images_deleted.map_or(0, |d| d.len()),
            human_bytes(res.space_reclaimed.unwrap_or(0).max(0) as u64)
        ))
    }
}

// ---------- Handler ----------

impl ComposeMcp {
    pub fn new(cfg: Arc<Config>, docker: Arc<Docker>, me: Arc<SelfInfo>) -> Self {
        let files = Arc::new(Files::new(cfg.grants.clone()));
        let mut router = Self::read_router();
        if !files.grants().is_empty() {
            router += Self::files_read_router();
        }
        if cfg.tier >= Tier::Operate {
            router += Self::operate_router();
        }
        if cfg.tier >= Tier::Admin {
            router += Self::admin_router();
            if files.any_writable() {
                router += Self::files_write_router();
            }
        }
        Self {
            compose: Compose::new(cfg.clone(), docker.clone()),
            files,
            docker,
            cfg,
            me,
            tool_router: router,
        }
    }

    pub fn tool_count(&self) -> usize {
        self.tool_router.list_all().len()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ComposeMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "compose-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(format!(
                "Manages Docker and Docker Compose on a home server. Tier: {}. Compose roots: {}. \
                 Prefer compose_* tools for containers that belong to a compose project. \
                 Before changing a compose file, read it with compose_read_file. \
                 compose_env_keys shows which .env variables exist (names only). \
                 Keep log output small with tail/since/grep.{}",
                self.cfg.tier.as_str(),
                fmt_roots(self.compose.roots()),
                if self.files.grants().is_empty() {
                    ""
                } else {
                    " The user granted extra files (e.g. a reverse proxy configuration): \
                     file_list shows them; read a file before changing it."
                }
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_split() {
        assert_eq!(split_image("nginx"), ("nginx".into(), "latest".into()));
        assert_eq!(
            split_image("nginx:alpine"),
            ("nginx".into(), "alpine".into())
        );
        assert_eq!(
            split_image("registry.local:5000/app"),
            ("registry.local:5000/app".into(), "latest".into())
        );
        assert_eq!(
            split_image("ghcr.io/o/app:1.2"),
            ("ghcr.io/o/app".into(), "1.2".into())
        );
    }

    #[test]
    fn services() {
        assert!(check_services(&[]).is_ok());
        assert!(check_services(&["web".into(), "db-1".into()]).is_ok());
        assert!(check_services(&["--follow".into()]).is_err());
        assert!(check_services(&["-f".into()]).is_err());
        assert!(check_services(&[" ".into()]).is_err());
    }

    #[test]
    fn since() {
        assert!(parse_since("15m").is_ok());
        assert!(parse_since("1700000000").is_ok());
        assert!(parse_since("abc").is_err());
        assert!(parse_since("5x").is_err());
    }
}
