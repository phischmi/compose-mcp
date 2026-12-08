//! MCP prompts: ready-made workflows the user can pick in the client (e.g. as slash
//! commands in Claude Code). They only describe the steps; the tools do the work.

use rmcp::{
    handler::server::wrapper::Parameters,
    model::{GetPromptResult, PromptMessage, Role},
    prompt, prompt_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{config::Tier, server::ComposeMcp};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TroubleshootArgs {
    /// Compose project or container that misbehaves
    pub target: String,
    /// What is wrong, in your words (optional)
    #[serde(default)]
    pub symptom: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NewStackArgs {
    /// What to deploy, e.g. "Paperless-ngx with PostgreSQL and Redis"
    pub app: String,
    /// Wishes such as a port, domain or storage location (optional)
    #[serde(default)]
    pub notes: Option<String>,
}

fn user(text: String) -> GetPromptResult {
    GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
}

#[prompt_router(vis = "pub(crate)")]
impl ComposeMcp {
    /// Check the Docker host for problems: unhealthy or crashing containers, restarts,
    /// OOM kills, disk space.
    #[prompt(name = "health_check")]
    async fn health_check(&self) -> GetPromptResult {
        user(
            "Check the health of my Docker host with the compose-mcp tools and report back.\n\n\
             1. container_list: containers that are unhealthy, restarting, or exited with an \
             error.\n\
             2. docker_events with since \"24h\": crashes, restarts, OOM kills and health \
             changes.\n\
             3. disk_usage: free space and what Docker uses.\n\
             4. For each problem, look a little deeper (container_logs with tail and grep, \
             container_inspect) to find the likely cause.\n\n\
             Report problems first, most serious first, each with the likely cause and a \
             suggested fix. Then one short line for what is fine. Do not change anything; \
             ask me first."
                .to_string(),
        )
    }

    /// Find out why a compose project or container misbehaves and propose a fix.
    #[prompt(name = "troubleshoot")]
    async fn troubleshoot(&self, Parameters(a): Parameters<TroubleshootArgs>) -> GetPromptResult {
        let symptom = a
            .symptom
            .map(|s| format!(" The symptom: {s}"))
            .unwrap_or_default();
        user(format!(
            "Find out why '{target}' on my Docker host misbehaves.{symptom}\n\n\
             1. Work out whether '{target}' is a compose project (compose_list_projects) or a \
             single container, and get its state (compose_ps or container_list).\n\
             2. docker_events for it: crashes, restarts, OOM kills, health changes.\n\
             3. Logs: compose_logs or container_logs, small tail first, then grep for \
             error/warn/fatal.\n\
             4. container_inspect for the health log, exit code, mounts and restart policy.\n\
             5. Read the compose file (compose_read_file) and check compose_env_keys for \
             missing variables. Check port_list if a port may be taken.\n\n\
             Explain the cause in plain words and propose a fix. Ask me before changing or \
             restarting anything.",
            target = a.target
        ))
    }

    /// Check all containers for newer images and update them safely, one project at a time.
    #[prompt(name = "updates")]
    async fn updates(&self) -> GetPromptResult {
        let act = if self.cfg.tier >= Tier::Operate {
            "3. Ask me which projects to update. Then update them one at a time with \
             compose_update: it pulls, recreates only what changed, watches the containers and \
             rolls back by itself if the new version fails. Do not use compose_pull + \
             compose_up for this.\n\
             4. Report per project: updated, already current, or rolled back with the reason \
             (look at the logs of a failed update with compose_logs). If I am unhappy with an \
             update later, compose_rollback switches back."
        } else {
            "3. compose-mcp runs in the read tier, so do not update anything: tell me which \
             projects have updates."
        };
        user(format!(
            "Check my Docker host for image updates.\n\n\
             1. compose_check_updates. If the registry rate limit is hit, say so and stop.\n\
             2. List the projects with updates (update_available or update_pulled), with \
             their images. Mention images that could not be checked, briefly.\n\
             {act}"
        ))
    }

    /// Find what takes up disk space and propose a cleanup.
    #[prompt(name = "cleanup")]
    async fn cleanup(&self) -> GetPromptResult {
        let act = if self.cfg.tier >= Tier::Admin {
            "After I confirm, clean up with docker_prune and image_prune. Never prune volumes \
             without my explicit confirmation for exactly that step: volumes hold data."
        } else {
            "compose-mcp does not run in the admin tier, so do not clean up yourself: tell me \
             which commands to run (e.g. docker image prune)."
        };
        user(format!(
            "Find out what takes up disk space on my Docker host and propose a cleanup.\n\n\
             1. disk_usage: free space on the stack storage, and the space of images, \
             containers, volumes and build cache, including what is reclaimable.\n\
             2. image_list and container_list (all): unused images, old stopped containers.\n\
             3. Unused volumes: list them with their size and say which project they probably \
             belonged to.\n\n\
             Propose the cleanup as a list ordered by space gained, with what each step \
             deletes and whether it is safe. {act}"
        ))
    }
}

#[prompt_router(router = "admin_prompt_router", vis = "pub(crate)")]
impl ComposeMcp {
    /// Set up a new compose stack in the style of the existing ones, with generated secrets.
    #[prompt(name = "new_stack")]
    async fn new_stack(&self, Parameters(a): Parameters<NewStackArgs>) -> GetPromptResult {
        let notes = a
            .notes
            .map(|n| format!("\nMy wishes: {n}"))
            .unwrap_or_default();
        user(format!(
            "Set up a new compose stack on my Docker host: {app}.{notes}\n\n\
             1. Learn my conventions: compose_list_projects, then read two or three existing \
             compose files (compose_read_file) for the directory layout, networks, reverse \
             proxy labels, volume paths, PUID/PGID, time zone and restart policy.\n\
             2. port_list: pick free host ports (only if a port is needed at all, e.g. not \
             behind the reverse proxy).\n\
             3. Show me the plan (services, images with pinned versions, ports, volumes, \
             variables) and wait for my OK.\n\
             4. compose_write_file for the new project directory, without deploy (it \
             validates the file and checks the ports). Secrets (passwords, keys) never go \
             into the compose file: reference them as ${{VAR}}. Add a healthcheck where the \
             image supports one.\n\
             5. compose_env_set: create each secret with generate=true (you never see the \
             value) and set plain settings with value=…; compose_env_keys must then show \
             nothing missing.\n\
             6. compose_up, then check compose_ps and compose_logs. Fix problems before \
             reporting.\n\n\
             Finish with a short summary: URL/port, where the data lives, and which .env \
             variables exist (names only).",
            app = a.app
        ))
    }
}
