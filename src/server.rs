use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{extract::ConnectInfo, http::request::Parts};
use bollard::{
    Docker,
    container::LogOutput,
    models::{ContainerInspectResponse, ContainerStatsResponse, EventMessage},
    query_parameters::{
        CreateImageOptions, DataUsageOptions, EventsOptions, InspectImageOptions,
        ListContainersOptions, ListImagesOptions, ListNetworksOptions, ListVolumesOptions,
        LogsOptions, PruneContainersOptions, PruneImagesOptions, PruneNetworksOptions,
        PruneVolumesOptions, RemoveContainerOptions, RemoveImageOptions, RestartContainerOptions,
        StartContainerOptions, StatsOptions, StopContainerOptions, TagImageOptions,
    },
};
use futures::{StreamExt, TryStreamExt, future::join_all};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{
        router::{prompt::PromptRouter, tool::ToolRouter},
        tool::ToolCallContext,
        wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResponse, Implementation, ServerCapabilities, ServerConfig,
    },
    prompt_handler,
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    audit,
    compose::{Compose, ComposeProject, RunOutput, fmt_roots, random_secret},
    config::{Config, Tier},
    files::Files,
    ports,
    updates::{self, Status},
    util::{
        drop_keys, fmt_unix_utc, human_bytes, line_diff, now_unix, parse_rfc3339, redact_env_list,
        short_id, to_json, truncate_tail,
    },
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
    pub(crate) cfg: Arc<Config>,
    me: Arc<SelfInfo>,
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
    /// Registry digests by image reference, to spare registry rate limits.
    digest_cache: DigestCache,
}

type DigestCache = Arc<Mutex<HashMap<String, (Instant, String)>>>;

/// How long a registry digest is reused.
const DIGEST_TTL: Duration = Duration::from_secs(30 * 60);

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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EventsParams {
    /// Time window back from now: "30m", "6h", "1d" (default "24h") or a unix timestamp
    #[serde(default)]
    pub since: Option<String>,
    /// Only this compose project
    #[serde(default)]
    pub project: Option<String>,
    /// Only this container (name or ID)
    #[serde(default)]
    pub container: Option<String>,
    /// Show every event (images, networks, volumes, health-check execs), not just container
    /// lifecycle (default false)
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnvSetParams {
    /// Compose project name (its compose file must exist; write it first)
    pub project: String,
    /// Variable name, e.g. "DB_PASSWORD"
    pub key: String,
    /// Value to set (single line). Leave out and set generate=true for secrets.
    #[serde(default)]
    pub value: Option<String>,
    /// Generate a random alphanumeric secret instead of passing a value. It is written to
    /// .env only and never shown, not even to you.
    #[serde(default)]
    pub generate: bool,
    /// Length of a generated secret (default 32, 16–128)
    #[serde(default)]
    pub length: Option<u32>,
    /// Replace an existing value (default false). Careful with passwords a service already
    /// initialized its data with: changing them in .env alone locks the service out.
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DockerPruneParams {
    /// "containers" (all stopped containers), "networks" (unused networks) or
    /// "volumes" (unused volumes – DATA LOSS)
    pub target: String,
    /// volumes only: also remove unused *named* volumes, not just anonymous ones
    /// (default false, DATA LOSS)
    #[serde(default)]
    pub all_volumes: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckUpdatesParams {
    /// Only this compose project (default: all containers)
    #[serde(default)]
    pub project: Option<String>,
    /// Ask the registries again instead of reusing answers from the last 30 minutes
    /// (default false; every lookup counts against Docker Hub's anonymous pull limit)
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ComposeUpdateParams {
    /// Compose project name
    pub project: String,
    /// Limit to these services (default: all)
    #[serde(default)]
    pub services: Vec<String>,
    /// Wait until the services are running/healthy, up to 120s (default true).
    /// Set false for one-shot jobs that exit on their own.
    #[serde(default)]
    pub wait: Option<bool>,
    /// Seconds to watch the updated containers before the update counts as good
    /// (default 15, max 300). A crash, restart or unhealthy state in that time rolls back.
    #[serde(default)]
    pub verify_seconds: Option<u32>,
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

/// At most this many events are returned (the newest).
const MAX_EVENTS: usize = 100;

/// Container lifecycle actions worth showing (health-check execs etc. are noise).
const EVENT_ACTIONS: [&str; 11] = [
    "create", "start", "restart", "stop", "die", "kill", "oom", "destroy", "pause", "unpause",
    "update",
];

fn event_line(ev: &EventMessage) -> String {
    let attrs = ev.actor.as_ref().and_then(|a| a.attributes.as_ref());
    let attr = |k: &str| attrs.and_then(|a| a.get(k)).map(String::as_str);
    let name = attr("name")
        .map(str::to_string)
        .or_else(|| {
            ev.actor
                .as_ref()
                .and_then(|a| a.id.as_deref())
                .map(short_id)
        })
        .unwrap_or_default();
    let typ = ev.typ.map(|t| t.to_string()).unwrap_or_default();
    let action = ev.action.as_deref().unwrap_or_default();
    let mut line = format!("{} ", fmt_unix_utc(ev.time.unwrap_or(0)));
    if typ != "container" {
        line.push_str(&format!("{typ} "));
    }
    line.push_str(&format!("{action} {name}"));
    if let Some(code) = attr("exitCode") {
        line.push_str(&format!(" exitCode={code}"));
    }
    if let Some(sig) = attr("signal") {
        line.push_str(&format!(" signal={sig}"));
    }
    line
}

fn event_matches(ev: &EventMessage, p: &EventsParams) -> bool {
    let attrs = ev.actor.as_ref().and_then(|a| a.attributes.as_ref());
    let attr = |k: &str| attrs.and_then(|a| a.get(k)).map(String::as_str);
    if let Some(proj) = &p.project
        && attr("com.docker.compose.project") != Some(proj.as_str())
    {
        return false;
    }
    if let Some(c) = &p.container {
        let c = c.trim_start_matches('/');
        let id = ev.actor.as_ref().and_then(|a| a.id.as_deref());
        if attr("name") != Some(c) && !id.is_some_and(|id| c.len() >= 6 && id.starts_with(c)) {
            return false;
        }
    }
    if p.all {
        return true;
    }
    let is_container = ev.typ.is_some_and(|t| t.to_string() == "container");
    let action = ev.action.as_deref().unwrap_or_default();
    is_container && (EVENT_ACTIONS.contains(&action) || action.starts_with("health_status"))
}

/// A container that did something (or has a problem) within the window, from its state.
/// Unlike the event buffer, this covers any time range.
fn container_activity(c: &ContainerInspectResponse, since: i64) -> Option<Value> {
    let state = c.state.as_ref()?;
    let started = state.started_at.as_deref().and_then(parse_rfc3339);
    let finished = state.finished_at.as_deref().and_then(parse_rfc3339);
    let running = state.running == Some(true);
    let health = state
        .health
        .as_ref()
        .and_then(|h| h.status)
        .map(|s| s.to_string());
    let unhealthy = health.as_deref() == Some("unhealthy");
    let restarting = state.restarting == Some(true);
    let oom = state.oom_killed == Some(true);
    let restart_count = c.restart_count.unwrap_or(0);
    let recent = started.is_some_and(|t| t >= since) || finished.is_some_and(|t| t >= since);
    if !(recent || unhealthy || restarting || (oom && !running)) {
        return None;
    }
    let labels = c.config.as_ref().and_then(|cfg| cfg.labels.as_ref());
    let label = |k: &str| labels.and_then(|l| l.get(k)).cloned();
    let health_output = unhealthy
        .then(|| {
            state
                .health
                .as_ref()?
                .log
                .as_ref()?
                .last()?
                .output
                .as_ref()
                .map(|o| o.trim().chars().take(300).collect::<String>())
        })
        .flatten()
        .filter(|o| !o.is_empty());
    Some(without_nulls(json!({
        "name": c.name.as_deref().map(|n| n.trim_start_matches('/')),
        "project": label("com.docker.compose.project"),
        "service": label("com.docker.compose.service"),
        "state": state.status.map(|s| s.to_string()),
        "health": health,
        "health_output": health_output,
        "started_at": started.map(fmt_unix_utc),
        "finished_at": finished.filter(|_| !running || finished >= started).map(fmt_unix_utc),
        "exit_code": (!running).then_some(state.exit_code).flatten(),
        "oom_killed": oom.then_some(true),
        "restart_count": (restart_count > 0).then_some(restart_count),
        "error": state.error.as_deref().filter(|e| !e.is_empty()),
    })))
}

/// Drops `null` fields of an object: shorter output for sparse records.
fn without_nulls(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
    }
    v
}

/// Size, free space and usage of the filesystems holding the compose roots.
fn filesystems(paths: &[PathBuf]) -> Vec<Value> {
    use std::os::unix::ffi::OsStrExt;
    let mut seen: Vec<(u64, Value)> = Vec::new();
    for path in paths {
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            continue;
        };
        // SAFETY: statvfs only writes into the zeroed struct we pass; the path is a valid
        // NUL-terminated string.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            continue;
        }
        #[allow(clippy::unnecessary_cast)]
        let (fsid, bs, blocks, bavail, bfree) = (
            st.f_fsid as u64,
            st.f_frsize as u64,
            st.f_blocks as u64,
            st.f_bavail as u64,
            st.f_bfree as u64,
        );
        if let Some((_, v)) = seen.iter_mut().find(|(id, _)| *id == fsid) {
            if let Some(Value::Array(a)) = v.get_mut("paths") {
                a.push(json!(path));
            }
            continue;
        }
        let total = blocks * bs;
        let used = blocks.saturating_sub(bfree) * bs;
        let avail = bavail * bs;
        let pct = if used + avail > 0 {
            (used as f64 * 1000.0 / (used + avail) as f64).round() / 10.0
        } else {
            0.0
        };
        seen.push((
            fsid,
            json!({
                "paths": [path],
                "size": human_bytes(total),
                "used": human_bytes(used),
                "available": human_bytes(avail),
                "used_percent": pct,
            }),
        ));
    }
    seen.into_iter().map(|(_, v)| v).collect()
}

fn usage_summary(
    total: Option<i64>,
    reclaimable: Option<i64>,
    count: Option<i64>,
    active: Option<i64>,
) -> Value {
    let b = |v: Option<i64>| human_bytes(v.unwrap_or(0).max(0) as u64);
    json!({
        "count": count.unwrap_or(0),
        "in_use": active.unwrap_or(0),
        "size": b(total),
        "reclaimable": b(reclaimable),
    })
}

/// The largest entries of a `/system/df` item list: (name, size, extra).
fn largest(
    items: &[Value],
    name: impl Fn(&Value) -> String,
    size: impl Fn(&Value) -> i64,
    extra: impl Fn(&Value) -> Value,
) -> Vec<Value> {
    let mut v: Vec<&Value> = items.iter().collect();
    v.sort_by_key(|i| std::cmp::Reverse(size(i)));
    v.into_iter()
        .take(10)
        .filter(|i| size(i) > 0)
        .map(|i| {
            let mut o = json!({ "name": name(i), "size": human_bytes(size(i) as u64) });
            if let (Value::Object(m), Value::Object(e)) = (&mut o, extra(i)) {
                m.extend(e);
            }
            o
        })
        .collect()
}

fn port_conflict_text(project: &str, conflicts: &[String]) -> String {
    format!(
        "✘ Port conflict, '{project}' was not deployed:\n- {}\n\nChange the host port (compose \
         file or .env) or stop the other container. port_list shows the ports in use.",
        conflicts.join("\n- ")
    )
}

/// Diff of a written file for the tool result (shortened) and the audit log.
fn diff_report(tool: &str, path: &std::path::Path, old: &str, new: &str, max: usize) -> String {
    let d = line_diff(old, new, 2);
    if d.text.is_empty() {
        return "\nNo changes to the content.".into();
    }
    audit::file_changed(tool, path, &d);
    let mut text = d.text;
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[… diff truncated …]");
    }
    format!(
        "\nChanges (+{} −{} lines):\n{}",
        d.added,
        d.removed,
        text.trim_end()
    )
}

fn label_of(c: &ContainerInspectResponse, key: &str) -> Option<String> {
    c.config.as_ref()?.labels.as_ref()?.get(key).cloned()
}

fn name_of(c: &ContainerInspectResponse) -> String {
    c.name
        .as_deref()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string()
}

/// The image reference a container was created from, e.g. "nginx:alpine".
fn image_ref_of(c: &ContainerInspectResponse) -> Option<String> {
    c.config.as_ref()?.image.clone()
}

/// Registry digest of an image reference, reused for DIGEST_TTL.
async fn remote_digest(
    docker: &Docker,
    cache: &DigestCache,
    image_ref: &str,
    refresh: bool,
) -> Result<String, String> {
    if !refresh
        && let Some((at, d)) = cache.lock().ok().and_then(|c| c.get(image_ref).cloned())
        && at.elapsed() < DIGEST_TTL
    {
        return Ok(d);
    }
    let info = docker
        .inspect_registry_image(image_ref, None)
        .await
        .map_err(|e| updates::registry_error(&e.to_string()))?;
    let digest = info
        .descriptor
        .digest
        .ok_or("The registry returned no digest")?;
    if let Ok(mut c) = cache.lock() {
        c.insert(image_ref.to_string(), (Instant::now(), digest.clone()));
    }
    Ok(digest)
}

/// What is wrong with a container after an update; `None` if it is fine.
/// One-shot containers that exited with code 0 are fine.
fn container_problem(c: &ContainerInspectResponse) -> Option<String> {
    let st = c.state.as_ref()?;
    let health = st
        .health
        .as_ref()
        .and_then(|h| h.status)
        .map(|s| s.to_string());
    let exit = st.exit_code.unwrap_or(0);
    let restarts = c.restart_count.unwrap_or(0);
    let problem = if st.restarting == Some(true) {
        format!("restarting (exit code {exit})")
    } else if st.oom_killed == Some(true) {
        "killed for lack of memory (OOM)".to_string()
    } else if restarts > 0 && st.running == Some(true) {
        format!("crashed and was restarted {restarts} times")
    } else if restarts > 0 {
        format!("crashed {restarts} times, last exit code {exit}")
    } else if health.as_deref() == Some("unhealthy") {
        "unhealthy".to_string()
    } else if st.running != Some(true) && exit != 0 {
        format!("exited with code {exit}")
    } else {
        return None;
    };
    Some(format!("{}: {problem}", name_of(c)))
}

fn client_addr(ctx: &RequestContext<RoleServer>) -> String {
    ctx.extensions
        .get::<Parts>()
        .and_then(|p| p.extensions.get::<ConnectInfo<SocketAddr>>())
        .map(|ci| ci.0.ip().to_canonical().to_string())
        .unwrap_or_else(|| "stdio".into())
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

    /// What happened recently: crashes, restarts, OOM kills, health changes, deploys.
    /// `containers` comes from each container's state (start/finish time, exit code, restart
    /// count, OOM, health) and covers any time range. `events` comes from Docker's event
    /// buffer, which only holds the last 256 events (health-check probes alone add three per
    /// run) and is cleared when Docker restarts, so it often reaches back only minutes or hours.
    #[tool(annotations(read_only_hint = true))]
    async fn docker_events(&self, Parameters(p): Parameters<EventsParams>) -> ToolResult {
        let since = parse_since(p.since.as_deref().unwrap_or("24h"))? as i64;
        let now = now_unix();

        // Container state: one inspect per (matching) container.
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
                all: true,
                filters: (!filters.is_empty()).then_some(filters),
                ..Default::default()
            }))
            .await
            .map_err(derr)?;
        let ids: Vec<String> = list
            .into_iter()
            .filter(|c| {
                p.container.as_deref().is_none_or(|want| {
                    let want = want.trim_start_matches('/');
                    c.names
                        .iter()
                        .flatten()
                        .any(|n| n.trim_start_matches('/') == want)
                        || c.id
                            .as_deref()
                            .is_some_and(|id| want.len() >= 6 && id.starts_with(want))
                })
            })
            .filter_map(|c| c.id)
            .collect();
        let docker = self.docker.clone();
        let inspected = join_all(ids.iter().map(|id| {
            let docker = docker.clone();
            async move { docker.inspect_container(id, None).await.ok() }
        }))
        .await;
        let mut containers: Vec<Value> = inspected
            .iter()
            .flatten()
            .filter_map(|c| container_activity(c, since))
            .collect();
        containers.sort_by(|a, b| {
            let key = |v: &Value| {
                v["finished_at"]
                    .as_str()
                    .max(v["started_at"].as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            key(b).cmp(&key(a))
        });

        // Event buffer: read all of it once, filter here (also tells us how far back it goes).
        let mut stream = self.docker.events(Some(EventsOptions {
            since: Some("0".into()),
            until: Some(now.to_string()),
            filters: None,
        }));
        let mut oldest: Option<i64> = None;
        let mut total = 0usize;
        let mut events: Vec<String> = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.map_err(derr)?;
            total += 1;
            let t = ev.time.unwrap_or(0);
            oldest = Some(oldest.map_or(t, |o| o.min(t)));
            if t >= since && event_matches(&ev, &p) {
                events.push(event_line(&ev));
            }
        }
        // Keep the newest ones.
        let omitted = events.len().saturating_sub(MAX_EVENTS);
        events.drain(..omitted);
        let buffer_note = match oldest {
            Some(o) if o > since && total >= 200 => Some(format!(
                "Docker only keeps the last 256 events; the oldest one available is from {} UTC. \
                 Earlier events are lost – rely on `containers` for that time.",
                fmt_unix_utc(o)
            )),
            None => Some(
                "Docker's event buffer is empty (it is cleared when Docker restarts).".to_string(),
            ),
            _ => None,
        };
        to_json(&without_nulls(json!({
            "window": format!("{} – {} UTC", fmt_unix_utc(since), fmt_unix_utc(now)),
            "containers": containers,
            "events": events,
            "events_omitted": (omitted > 0).then_some(omitted),
            "event_buffer": buffer_note,
        })))
    }

    /// Disk space: free space on the filesystems of the compose roots, and what Docker uses
    /// for images, containers, volumes and build cache, including what is reclaimable and
    /// the largest images and volumes.
    #[tool(annotations(read_only_hint = true))]
    async fn disk_usage(&self) -> ToolResult {
        let roots = self.compose.roots().to_vec();
        let fs = tokio::task::spawn_blocking(move || filesystems(&roots))
            .await
            .map_err(|e| e.to_string())?;
        let docker = match self
            .docker
            .df(Some(DataUsageOptions {
                verbose: true,
                ..Default::default()
            }))
            .await
        {
            Ok(df) => {
                let img = df.image_usage.unwrap_or_default();
                let con = df.container_usage.unwrap_or_default();
                let vol = df.volume_usage.unwrap_or_default();
                let bc = df.build_cache_usage.unwrap_or_default();
                let str_of = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
                let vol_items = vol.items.clone().unwrap_or_default();
                let unused_volumes: Vec<Value> = vol_items
                    .iter()
                    .filter(|v| v["UsageData"]["RefCount"].as_i64() == Some(0))
                    .take(30)
                    .map(|v| {
                        json!({
                            "name": str_of(v, "Name"),
                            "size": human_bytes(v["UsageData"]["Size"].as_i64().unwrap_or(0).max(0) as u64),
                            "project": v["Labels"]["com.docker.compose.project"].as_str(),
                        })
                    })
                    .collect();
                json!({
                    "images": usage_summary(img.total_size, img.reclaimable, img.total_count, img.active_count),
                    "containers": usage_summary(con.total_size, con.reclaimable, con.total_count, con.active_count),
                    "volumes": usage_summary(vol.total_size, vol.reclaimable, vol.total_count, vol.active_count),
                    "build_cache": usage_summary(bc.total_size, bc.reclaimable, bc.total_count, bc.active_count),
                    "largest_images": largest(
                        &img.items.unwrap_or_default(),
                        |i| i["RepoTags"].as_array().and_then(|t| t.first()).and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| short_id(i["Id"].as_str().unwrap_or_default())),
                        |i| i["Size"].as_i64().unwrap_or(0),
                        |i| json!({ "containers": i["Containers"] }),
                    ),
                    "largest_volumes": largest(
                        &vol_items,
                        |v| str_of(v, "Name"),
                        |v| v["UsageData"]["Size"].as_i64().unwrap_or(0),
                        |v| json!({ "in_use": v["UsageData"]["RefCount"].as_i64().unwrap_or(0) > 0 }),
                    ),
                    "unused_volumes": unused_volumes,
                })
            }
            Err(e) => {
                // The socket proxy blocks /system/df unless SYSTEM=1: fall back to the image list.
                tracing::debug!("system/df unavailable: {e}");
                let imgs = self
                    .docker
                    .list_images(None::<ListImagesOptions>)
                    .await
                    .map_err(derr)?;
                let total: i64 = imgs.iter().map(|i| i.size.max(0)).sum();
                json!({
                    "images": {
                        "count": imgs.len(),
                        "size_upper_bound": human_bytes(total as u64),
                    },
                    "note": "Exact numbers (shared layers, volumes, containers, build cache) \
                        need SYSTEM: 1 in the socket proxy.",
                })
            }
        };
        to_json(&json!({ "filesystems": fs, "docker": docker }))
    }

    /// Host ports published by running containers, sorted by port – use it to pick a free
    /// port for a new service. Ports the host itself uses (e.g. the NAS web interface, SSH)
    /// and ports of containers with network_mode: host are not visible here.
    #[tool(annotations(read_only_hint = true))]
    async fn port_list(&self) -> ToolResult {
        let running = self
            .docker
            .list_containers(None::<ListContainersOptions>)
            .await
            .map_err(derr)?;
        let host_net: Vec<String> = running
            .iter()
            .filter(|c| {
                c.host_config
                    .as_ref()
                    .and_then(|h| h.network_mode.as_deref())
                    == Some("host")
            })
            .filter_map(|c| c.names.as_ref()?.first().cloned())
            .map(|n| n.trim_start_matches('/').to_string())
            .collect();
        let used = ports::from_containers(&running);
        to_json(&json!({
            "ports": ports::overview(&used),
            "host_network_containers": host_net,
        }))
    }

    /// Which running images have a newer version in their registry. Compares the digest of
    /// each container's image with the registry (public images only; registry answers are
    /// reused for 30 minutes). Apply updates per project with compose_update.
    #[tool(annotations(read_only_hint = true))]
    async fn compose_check_updates(
        &self,
        Parameters(p): Parameters<CheckUpdatesParams>,
    ) -> ToolResult {
        let containers = self.inspect_containers(p.project.as_deref()).await?;
        if containers.is_empty() {
            return Err(match p.project {
                Some(proj) => format!("Project '{proj}' has no containers"),
                None => "No containers found".into(),
            });
        }

        // One registry lookup per image reference, a few at a time.
        let refs: Vec<String> = containers
            .iter()
            .filter_map(image_ref_of)
            .filter(|r| !updates::is_pinned(r))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let lookups: Vec<_> = refs
            .iter()
            .cloned()
            .map(|r| {
                let (docker, cache) = (self.docker.clone(), self.digest_cache.clone());
                let refresh = p.refresh;
                async move {
                    let remote = remote_digest(&docker, &cache, &r, refresh).await;
                    let tagged = docker
                        .inspect_image(&r, None::<InspectImageOptions>)
                        .await
                        .ok()
                        .and_then(|i| i.repo_digests)
                        .unwrap_or_default();
                    (r, (remote, tagged))
                }
            })
            .collect();
        let remote: HashMap<String, (Result<String, String>, Vec<String>)> =
            futures::stream::iter(lookups)
                .buffer_unordered(4)
                .collect()
                .await;

        // Digests of the images the containers actually run.
        let ids: HashSet<String> = containers.iter().filter_map(|c| c.image.clone()).collect();
        let running: HashMap<String, Vec<String>> = join_all(ids.into_iter().map(|id| {
            let docker = self.docker.clone();
            async move {
                let d = docker
                    .inspect_image(&id, None::<InspectImageOptions>)
                    .await
                    .ok()
                    .and_then(|i| i.repo_digests)
                    .unwrap_or_default();
                (id, d)
            }
        }))
        .await
        .into_iter()
        .collect();

        let mut rows = Vec::new();
        let mut current = Vec::new();
        for c in &containers {
            let Some(image) = image_ref_of(c) else {
                continue;
            };
            let project = label_of(c, "com.docker.compose.project");
            let service = label_of(c, "com.docker.compose.service");
            let (status, error) = if updates::is_pinned(&image) {
                (Status::Pinned, None)
            } else {
                match remote.get(&image) {
                    Some((Ok(digest), tagged)) => {
                        let run = c
                            .image
                            .as_ref()
                            .and_then(|id| running.get(id))
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        (updates::classify(run, tagged, digest), None)
                    }
                    Some((Err(e), _)) => (Status::Unknown, Some(e.clone())),
                    None => (Status::Unknown, None),
                }
            };
            if status == Status::UpToDate {
                current.push(format!("{} ({image})", name_of(c)));
                continue;
            }
            let is_me = self.me.project.is_some()
                && project == self.me.project
                && service == self.me.service;
            let note = match status {
                Status::UpdatePulled => {
                    Some("already pulled: compose_update recreates the container")
                }
                Status::UpdateAvailable if is_me => {
                    Some("compose-mcp itself: update it outside compose-mcp")
                }
                _ => None,
            };
            rows.push(without_nulls(json!({
                "container": name_of(c),
                "project": project,
                "service": service,
                "image": image,
                "status": status,
                "error": error,
                "note": note,
            })));
        }
        let available = rows
            .iter()
            .filter(|r| r["status"] == "update_available" || r["status"] == "update_pulled")
            .count();
        to_json(&json!({
            "summary": format!(
                "{available} of {} containers can be updated ({} images checked)",
                containers.len(),
                refs.len()
            ),
            "results": rows,
            "up_to_date": current,
        }))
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
        let old = if existed {
            tokio::fs::read_to_string(&path).await.unwrap_or_default()
        } else {
            String::new()
        };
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
        let diff = diff_report(
            "file_write",
            &path,
            &old,
            &p.content,
            self.cfg.max_output_bytes / 4,
        );
        Ok(if existed {
            format!("✔ {} updated (backup: {name}.bak){diff}", path.display())
        } else {
            format!("✔ {} created{diff}", path.display())
        })
    }
}

// ---------- Tools: operate ----------

impl ComposeMcp {
    /// Inspect all containers, or those of one compose project (without one-off containers
    /// from `compose run`).
    async fn inspect_containers(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<ContainerInspectResponse>, String> {
        let filters = project.map(|p| {
            HashMap::from([(
                "label".to_string(),
                vec![format!("com.docker.compose.project={p}")],
            )])
        });
        let list = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters,
                ..Default::default()
            }))
            .await
            .map_err(derr)?;
        let docker = self.docker.clone();
        let inspected = join_all(list.into_iter().filter_map(|c| c.id).map(|id| {
            let docker = docker.clone();
            async move { docker.inspect_container(&id, None).await.ok() }
        }))
        .await;
        Ok(inspected
            .into_iter()
            .flatten()
            .filter(|c| {
                label_of(c, "com.docker.compose.oneoff")
                    .is_none_or(|v| !v.eq_ignore_ascii_case("true"))
            })
            .collect())
    }

    /// Point an image reference ("nginx:alpine") at an image ID.
    async fn tag_image(&self, id: &str, image_ref: &str) -> Result<(), String> {
        let (repo, tag) = split_image(image_ref);
        self.docker
            .tag_image(
                id,
                Some(TagImageOptions {
                    repo: Some(repo),
                    tag: Some(tag),
                }),
            )
            .await
            .map_err(derr)
    }

    /// `compose up -d --pull never` for some services, optionally waiting for them.
    async fn up_services(
        &self,
        proj: &ComposeProject,
        services: &[String],
        wait: bool,
    ) -> Result<RunOutput, String> {
        let mut args = vec![
            "up".to_string(),
            "-d".into(),
            "--pull".into(),
            "never".into(),
        ];
        if wait {
            args.extend(["--wait".into(), "--wait-timeout".into(), "120".into()]);
        }
        args.extend(services.iter().cloned());
        self.compose.run(proj, &args).await
    }

    /// Watch services for a while; returns what went wrong.
    async fn verify_services(&self, project: &str, services: &[String], secs: u32) -> Vec<String> {
        if secs > 0 {
            tokio::time::sleep(Duration::from_secs(secs.into())).await;
        }
        let containers = match self.inspect_containers(Some(project)).await {
            Ok(c) => c,
            Err(e) => return vec![format!("could not check the containers: {e}")],
        };
        let mut problems = Vec::new();
        for svc in services {
            let mine: Vec<&ContainerInspectResponse> = containers
                .iter()
                .filter(|c| label_of(c, "com.docker.compose.service").as_ref() == Some(svc))
                .collect();
            if mine.is_empty() {
                problems.push(format!("{svc}: no container"));
            }
            problems.extend(mine.into_iter().filter_map(container_problem));
        }
        problems
    }

    /// Host ports the resolved compose model wants that collide with each other or with
    /// running containers of other projects.
    async fn port_conflicts(
        &self,
        config: &Value,
        services: &[String],
    ) -> Result<Vec<String>, String> {
        let wanted = ports::from_compose_config(config, services);
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let running = self
            .docker
            .list_containers(None::<ListContainersOptions>)
            .await
            .map_err(derr)?;
        Ok(ports::conflicts(&wanted, &ports::from_containers(&running)))
    }

    /// Refuse to deploy a project whose host ports are taken (compose would fail halfway).
    /// If the check itself cannot run, compose gets its chance.
    async fn check_project_ports(
        &self,
        proj: &ComposeProject,
        services: &[String],
    ) -> Result<(), String> {
        let config = match self
            .compose
            .config_json(&proj.working_dir, &proj.config_files, Some(&proj.name))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(project = %proj.name, "port check skipped: {e}");
                return Ok(());
            }
        };
        let conflicts = self.port_conflicts(&config, services).await?;
        if conflicts.is_empty() {
            Ok(())
        } else {
            Err(port_conflict_text(&proj.name, &conflicts))
        }
    }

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
        self.check_project_ports(&proj, &p.services).await?;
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

    /// Update a project to the newest images, safely: pull, recreate only the services whose
    /// image changed, wait until they run (healthy), watch them for verify_seconds, and roll
    /// back to the previous images automatically if anything fails. The previous image of
    /// each updated service is kept (tag compose-mcp-prev-…) for compose_rollback.
    #[tool(annotations(destructive_hint = false))]
    async fn compose_update(&self, Parameters(p): Parameters<ComposeUpdateParams>) -> ToolResult {
        check_services(&p.services)?;
        let proj = self.compose.managed_project(&p.project).await?;
        self.guard_self_project(&proj, &p.services, "compose update")?;
        let wait = p.wait.unwrap_or(true);
        let verify = p.verify_seconds.unwrap_or(15).min(300);

        // Images the services run now: service → (image reference, image ID).
        let before: BTreeMap<String, (String, String)> = self
            .inspect_containers(Some(&proj.name))
            .await?
            .iter()
            .filter_map(|c| {
                let svc = label_of(c, "com.docker.compose.service")?;
                let image = image_ref_of(c)?;
                let id = c.image.clone()?;
                (p.services.is_empty() || p.services.contains(&svc)).then_some((svc, (image, id)))
            })
            .collect();
        if before.is_empty() {
            return Err(format!(
                "'{}' has no containers to update yet – start it with compose_up",
                proj.name
            ));
        }

        let mut pull = vec!["pull".to_string()];
        pull.extend(p.services.iter().cloned());
        let out = self.compose.run(&proj, &pull).await?;
        if !out.success {
            return Err(format!(
                "✘ Pull failed, nothing was changed:\n{}",
                out.output
            ));
        }

        // Which services now have a different image under their reference?
        // (service, reference, old ID, new ID)
        let mut changed: Vec<(String, String, String, String)> = Vec::new();
        for (svc, (image, old)) in &before {
            if updates::is_pinned(image) {
                continue;
            }
            if let Ok(img) = self
                .docker
                .inspect_image(image, None::<InspectImageOptions>)
                .await
                && let Some(new) = img.id
                && &new != old
            {
                changed.push((svc.clone(), image.clone(), old.clone(), new));
            }
        }
        if changed.is_empty() {
            return Ok(format!(
                "✔ '{}' is up to date: no newer images, nothing was restarted.",
                proj.name
            ));
        }

        // Keep the previous images under a tag of their own (for compose_rollback; it also
        // protects them from image_prune).
        // What the keep tags pointed to before: a failed update restores them, so the
        // version kept by an earlier successful update stays available.
        let mut notes = Vec::new();
        let mut kept_before: Vec<(String, Option<String>)> = Vec::new();
        for (svc, image, old, _) in &changed {
            let (repo, _) = split_image(image);
            let keep = format!("{repo}:{}", updates::prev_tag(&proj.name, svc));
            let earlier = self
                .docker
                .inspect_image(&keep, None::<InspectImageOptions>)
                .await
                .ok()
                .and_then(|i| i.id);
            match self.tag_image(old, &keep).await {
                Ok(()) => kept_before.push((keep, earlier)),
                Err(e) => notes.push(format!("⚠ {svc}: previous image not kept ({e})")),
            }
        }

        let services: Vec<String> = changed.iter().map(|c| c.0.clone()).collect();
        let summary = changed
            .iter()
            .map(|(svc, image, old, new)| {
                format!("{svc} ({image}: {} → {})", short_id(old), short_id(new))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let up = self.up_services(&proj, &services, wait).await?;
        let failure = if !up.success {
            let last = up
                .output
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("no output");
            Some(format!("compose up failed: {last}"))
        } else {
            let problems = self.verify_services(&proj.name, &services, verify).await;
            (!problems.is_empty()).then(|| {
                format!(
                    "the updated containers did not run cleanly for {verify}s:\n- {}",
                    problems.join("\n- ")
                )
            })
        };

        let Some(reason) = failure else {
            let mut msg = format!(
                "✔ '{}' updated: {summary}. The updated containers ran fine for {verify}s.\n\
                 The previous images are kept; compose_rollback switches back to them.",
                proj.name
            );
            for n in notes {
                msg.push_str(&format!("\n{n}"));
            }
            return Ok(msg);
        };

        // Roll back: point the references at the old images again and recreate.
        let mut tag_errors = Vec::new();
        for (svc, image, old, _) in &changed {
            if let Err(e) = self.tag_image(old, image).await {
                tag_errors.push(format!("{svc}: {e}"));
            }
        }
        for (keep, earlier) in &kept_before {
            let _ = match earlier {
                Some(id) => self.tag_image(id, keep).await,
                None => self
                    .docker
                    .remove_image(
                        keep,
                        Some(RemoveImageOptions {
                            noprune: true,
                            ..Default::default()
                        }),
                        None,
                    )
                    .await
                    .map(|_| ())
                    .map_err(derr),
            };
        }
        let back = self.up_services(&proj, &services, wait).await;
        let rollback = match back {
            Ok(o) if o.success && tag_errors.is_empty() => {
                let problems = self.verify_services(&proj.name, &services, 0).await;
                if problems.is_empty() {
                    "↩ Rolled back to the previous images; the containers run again. The \
                     failed version is still the newest in the registry, so \
                     compose_check_updates keeps offering it: pin the working version in the \
                     compose file, or wait for a fixed release."
                        .to_string()
                } else {
                    format!(
                        "↩ Rolled back to the previous images, but there are still problems:\n- {}",
                        problems.join("\n- ")
                    )
                }
            }
            Ok(o) => format!(
                "✘ The rollback failed too{}:\n{}",
                if tag_errors.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", tag_errors.join("; "))
                },
                o.output
            ),
            Err(e) => format!("✘ The rollback failed too: {e}"),
        };
        Err(format!(
            "✘ Update of '{}' failed: {reason}\nTried: {summary}\n{rollback}\n\n\
             Output of the update:\n{}",
            proj.name, up.output
        ))
    }

    /// Switch services back to the image they ran before the last compose_update. The image
    /// replaced now is kept in its place, so calling compose_rollback again switches forward.
    /// To stay on the old version, pin it in the compose file; otherwise the next update
    /// brings the new one back.
    #[tool(annotations(destructive_hint = false))]
    async fn compose_rollback(&self, Parameters(p): Parameters<ProjectServices>) -> ToolResult {
        check_services(&p.services)?;
        let proj = self.compose.managed_project(&p.project).await?;
        self.guard_self_project(&proj, &p.services, "compose rollback")?;

        // service → (image reference, current ID, previous reference, previous ID)
        let mut swaps: BTreeMap<String, (String, String, String, String)> = BTreeMap::new();
        let mut already = Vec::new();
        for c in self.inspect_containers(Some(&proj.name)).await? {
            let (Some(svc), Some(image), Some(current)) = (
                label_of(&c, "com.docker.compose.service"),
                image_ref_of(&c),
                c.image.clone(),
            ) else {
                continue;
            };
            if (!p.services.is_empty() && !p.services.contains(&svc))
                || updates::is_pinned(&image)
                || swaps.contains_key(&svc)
            {
                continue;
            }
            let (repo, _) = split_image(&image);
            let prev_ref = format!("{repo}:{}", updates::prev_tag(&proj.name, &svc));
            if let Ok(prev) = self
                .docker
                .inspect_image(&prev_ref, None::<InspectImageOptions>)
                .await
                && let Some(prev_id) = prev.id
            {
                if prev_id == current {
                    already.push(svc);
                } else {
                    swaps.insert(svc, (image, current, prev_ref, prev_id));
                }
            }
        }
        if swaps.is_empty() && !already.is_empty() {
            return Err(format!(
                "{} already run(s) the kept previous image – nothing to switch.",
                already.join(", ")
            ));
        }
        if swaps.is_empty() {
            return Err(format!(
                "No previous image recorded for '{}'{} – compose_update keeps one for each \
                 service it updates.",
                proj.name,
                if p.services.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", p.services.join(", "))
                }
            ));
        }
        for (image, current, prev_ref, prev_id) in swaps.values() {
            self.tag_image(current, prev_ref).await?;
            self.tag_image(prev_id, image).await?;
        }
        let services: Vec<String> = swaps.keys().cloned().collect();
        let summary = swaps
            .iter()
            .map(|(svc, (image, cur, _, prev))| {
                format!("{svc} ({image}: {} → {})", short_id(cur), short_id(prev))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let out = self.up_services(&proj, &services, true).await?;
        if out.success {
            Ok(format!(
                "↩ '{}' switched to the kept images: {summary}.\nThe replaced images are \
                 kept in turn, so compose_rollback again switches back. Pin the version in the \
                 compose file to stay on this one.",
                proj.name
            ))
        } else {
            Err(format!(
                "✘ Rollback of '{}' ({summary}) failed to start:\n{}",
                proj.name, out.output
            ))
        }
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
        // Port check on the new content (resolved with the project's .env). A conflict does
        // not stop the write – the file is valid – but it stops a deploy.
        let conflicts = match self
            .compose
            .config_json(&dir, std::slice::from_ref(&tmp), None)
            .await
        {
            Ok(cfg) => self.port_conflicts(&cfg, &[]).await.unwrap_or_default(),
            Err(e) => {
                tracing::warn!("port check skipped: {e}");
                Vec::new()
            }
        };

        let existed = path.exists();
        let old = if existed {
            tokio::fs::read_to_string(&path).await.unwrap_or_default()
        } else {
            String::new()
        };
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
            "✔ {} {} (validated{}){}",
            path.display(),
            if existed { "updated" } else { "created" },
            if existed {
                format!(", Backup: {file_name}.bak")
            } else {
                String::new()
            },
            diff_report(
                "compose_write_file",
                &path,
                &old,
                &p.content,
                self.cfg.max_output_bytes / 4
            )
        );
        if !conflicts.is_empty() {
            let warn = format!(
                "⚠ Port conflicts:\n- {}\nChange the host port or stop the other container \
                 before deploying (port_list shows the ports in use).",
                conflicts.join("\n- ")
            );
            if p.deploy {
                return Err(format!("{msg}\n\n{warn}\nNot deployed."));
            }
            msg = format!("{msg}\n\n{warn}");
        }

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

    /// Remove all stopped containers, unused networks or unused volumes. Stopped containers
    /// of compose projects are removed too (compose_up recreates them). Volumes: by default
    /// only anonymous ones; all_volumes=true also removes unused named volumes (DATA LOSS).
    /// Check disk_usage first.
    #[tool(annotations(destructive_hint = true))]
    async fn docker_prune(&self, Parameters(p): Parameters<DockerPruneParams>) -> ToolResult {
        match p.target.as_str() {
            "containers" => {
                let res = self
                    .docker
                    .prune_containers(None::<PruneContainersOptions>)
                    .await
                    .map_err(derr)?;
                let deleted = res.containers_deleted.unwrap_or_default();
                Ok(format!(
                    "✔ {} stopped containers removed, {} reclaimed",
                    deleted.len(),
                    human_bytes(res.space_reclaimed.unwrap_or(0).max(0) as u64)
                ))
            }
            "networks" => {
                let res = self
                    .docker
                    .prune_networks(None::<PruneNetworksOptions>)
                    .await
                    .map_err(derr)?;
                let deleted = res.networks_deleted.unwrap_or_default();
                Ok(format!(
                    "✔ {} unused networks removed{}",
                    deleted.len(),
                    if deleted.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", deleted.join(", "))
                    }
                ))
            }
            "volumes" => {
                let filters = p
                    .all_volumes
                    .then(|| HashMap::from([("all".to_string(), vec!["true".to_string()])]));
                let res = self
                    .docker
                    .prune_volumes(Some(PruneVolumesOptions { filters }))
                    .await
                    .map_err(derr)?;
                let deleted = res.volumes_deleted.unwrap_or_default();
                Ok(format!(
                    "✔ {} unused {}volumes removed, {} reclaimed{}",
                    deleted.len(),
                    if p.all_volumes { "" } else { "anonymous " },
                    human_bytes(res.space_reclaimed.unwrap_or(0).max(0) as u64),
                    if deleted.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", deleted.join(", "))
                    }
                ))
            }
            other => Err(format!(
                "Unknown target '{other}' (allowed: containers, networks, volumes; images: image_prune)"
            )),
        }
    }

    /// Set a variable in a project's .env file – for secrets with generate=true, so the value
    /// is never shown. Values are never read back. Keeps the previous file as .env.bak and
    /// creates .env (mode 0600) if missing. Apply with compose_up (recreates the containers).
    #[tool(annotations(destructive_hint = true))]
    async fn compose_env_set(&self, Parameters(p): Parameters<EnvSetParams>) -> ToolResult {
        let proj = self.compose.managed_project(&p.project).await?;
        let (value, how) = match (p.value, p.generate) {
            (Some(_), true) => return Err("Give either value or generate=true, not both".into()),
            (None, false) => return Err("Give a value, or generate=true for a secret".into()),
            (Some(v), false) => (v, "value set".to_string()),
            (None, true) => {
                let len = p.length.unwrap_or(32);
                if !(16..=128).contains(&len) {
                    return Err("length must be between 16 and 128".into());
                }
                (
                    random_secret(len as usize)?,
                    format!("generated a random {len}-character value, not shown"),
                )
            }
        };
        let replaced = self
            .compose
            .env_set(&proj, p.key.trim(), &value, p.overwrite)
            .await?;
        let ov = self.compose.env_overview(&proj).await?;
        let mut msg = format!(
            "✔ {} {} in {} ({how}). Apply it with compose_up – containers that use it are recreated.",
            p.key.trim(),
            if replaced { "replaced" } else { "added" },
            ov.file.display(),
        );
        if !ov.missing.is_empty() {
            msg.push_str(&format!(
                "\nStill missing in .env: {}",
                ov.missing.join(", ")
            ));
        }
        Ok(msg)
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
        let mut prompts = Self::prompt_router();
        if cfg.tier >= Tier::Admin {
            prompts += Self::admin_prompt_router();
        }
        Self {
            compose: Compose::new(cfg.clone(), docker.clone()),
            files,
            docker,
            cfg,
            me,
            tool_router: router,
            prompt_router: prompts,
            digest_cache: Arc::default(),
        }
    }

    pub fn tool_count(&self) -> usize {
        self.tool_router.list_all().len()
    }
}

#[tool_handler(router = self.tool_router)]
#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for ComposeMcp {
    /// Runs the tool and writes an audit record for every tool that is not read-only.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let read_only = self
            .tool_router
            .get(&request.name)
            .and_then(|t| t.annotations.as_ref())
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false);
        if read_only {
            return self
                .tool_router
                .call(ToolCallContext::new(self, request, context))
                .await;
        }
        let client = client_addr(&context);
        let tool = request.name.to_string();
        let args = audit::sanitize_args(request.arguments.as_ref());
        let started = Instant::now();
        let res = self
            .tool_router
            .call(ToolCallContext::new(self, request, context))
            .await;
        let ms = started.elapsed().as_millis() as u64;
        let (failed, outcome) = match &res {
            Ok(CallToolResponse::Complete(r)) => {
                let failed = r.is_error == Some(true);
                let text = r
                    .content
                    .first()
                    .and_then(|c| c.as_text())
                    .map(|t| t.text.as_str())
                    .unwrap_or_default();
                (failed, audit::outcome(text, failed))
            }
            Ok(_) => (false, "pending".to_string()),
            Err(e) => (true, audit::outcome(&e.message, true)),
        };
        audit::tool_call(&client, &tool, &args, ms, failed, &outcome);
        res
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new(
            "compose-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(format!(
            "Manages Docker and Docker Compose on a home server. Tier: {}. Compose roots: {}. \
                 Prefer compose_* tools for containers that belong to a compose project. \
                 Before changing a compose file, read it with compose_read_file. \
                 compose_env_keys shows which .env variables exist (names only). \
                 Keep log output small with tail/since/grep. \
                 For \"what happened\" questions use docker_events; for free ports port_list; \
                 for disk space disk_usage; for image updates compose_check_updates.{}{}{}",
            self.cfg.tier.as_str(),
            fmt_roots(self.compose.roots()),
            if self.cfg.tier >= Tier::Operate {
                " Apply image updates with compose_update (it rolls back by itself if the new \
                 version fails), not with compose_pull + compose_up."
            } else {
                ""
            },
            if self.cfg.tier >= Tier::Admin {
                " Secrets belong in .env, never in a compose file: reference them as ${VAR} \
                     and create them with compose_env_set generate=true."
            } else {
                ""
            },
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
