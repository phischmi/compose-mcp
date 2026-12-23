//! compose-mcp – a lean MCP server for Docker and Docker Compose.
//!
//! Modes:
//!   compose-mcp              Streamable HTTP on COMPOSE_MCP_LISTEN (default 0.0.0.0:8765, path /mcp)
//!   compose-mcp stdio        MCP over stdin/stdout (e.g. `docker exec -i compose-mcp /compose-mcp stdio`)
//!   compose-mcp healthcheck  For the Docker HEALTHCHECK (a scratch image has no curl)

mod audit;
mod compose;
mod config;
mod files;
mod ports;
mod prompts;
mod registry;
mod server;
mod updates;
mod util;

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use bollard::Docker;
use rmcp::{
    ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Config, IpNet},
    server::{ComposeMcp, SelfInfo},
};

#[tokio::main]
async fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_default();
    if mode == "healthcheck" {
        return healthcheck().await;
    }
    let stdio_mode = mode == "stdio";

    // Logs always go to stderr: in stdio mode, stdout belongs to the MCP protocol.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("COMPOSE_MCP_LOG")
                .unwrap_or_else(|_| "info,rmcp=warn".into()),
        )
        .init();

    let cfg = Arc::new(Config::from_env(stdio_mode)?);
    let docker = Docker::connect_with_defaults().context("Docker connection (DOCKER_HOST)")?;
    let version = docker
        .version()
        .await
        .context("Docker engine not reachable – check DOCKER_HOST and the socket proxy")?;
    let me = Arc::new(SelfInfo::detect(&docker).await);
    let proto = ComposeMcp::new(cfg.clone(), docker.clone(), me.clone());

    tracing::info!(
        engine = version.version.as_deref().unwrap_or("?"),
        tier = cfg.tier.as_str(),
        tools = proto.tool_count(),
        roots = %compose::fmt_roots(&cfg.compose_roots),
        own_project = me.project.as_deref().unwrap_or("-"),
        "compose-mcp {} ready",
        env!("CARGO_PKG_VERSION")
    );

    match registry::logins() {
        Ok(hosts) if hosts.is_empty() => {}
        Ok(hosts) => tracing::info!("Registry logins: {}", hosts.join(", ")),
        Err(e) => tracing::warn!("Registry logins not readable, private images will fail: {e}"),
    }

    if stdio_mode {
        let service = proto.serve(stdio()).await?;
        service.waiting().await?;
        return Ok(());
    }

    let ct = CancellationToken::new();
    // Stateless: every request stands on its own. No session store, and clients keep
    // working after compose-mcp restarts.
    // Origin check: requests from browsers (with an Origin header) are rejected.
    let mut http_cfg = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .enforce_origin_validation()
        .with_cancellation_token(ct.child_token());
    http_cfg = if cfg.allowed_hosts.is_empty() {
        http_cfg.disable_allowed_hosts()
    } else {
        http_cfg.with_allowed_hosts(cfg.allowed_hosts.clone())
    };

    let mcp = StreamableHttpService::new(
        move || Ok(proto.clone()),
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let token: Arc<Option<String>> = Arc::new(cfg.token.clone());
    let nets: Arc<Vec<IpNet>> = Arc::new(cfg.allowed_nets.clone());
    let app = Router::new()
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(token, auth))
        .route("/healthz", get(|| async { "ok" }))
        // Outermost layer: foreign networks do not even reach the token check.
        .layer(middleware::from_fn_with_state(nets, only_allowed_nets));

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("Cannot listen on {}", cfg.listen))?;
    tracing::info!("HTTP: http://{}/mcp", cfg.listen);

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        ct.cancel();
    })
    .await?;
    Ok(())
}

/// Only admit clients from allowed networks (default: private/LAN).
/// Loopback is always allowed: that is the container itself (healthcheck).
async fn only_allowed_nets(
    State(nets): State<Arc<Vec<IpNet>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let ip = peer.ip().to_canonical();
    if ip.is_loopback() || nets.iter().any(|n| n.contains(ip)) {
        next.run(req).await
    } else {
        tracing::warn!(%peer, "Rejected: address not in COMPOSE_MCP_ALLOWED_NETS");
        (StatusCode::FORBIDDEN, "forbidden").into_response()
    }
}

/// Check the bearer token (constant-time comparison).
async fn auth(State(token): State<Arc<Option<String>>>, req: Request, next: Next) -> Response {
    let Some(expected) = token.as_ref() else {
        return next.run(req).await;
    };
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        next.run(req).await
    } else {
        tracing::warn!("Rejected: missing or wrong token");
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

async fn healthcheck() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listen = std::env::var("COMPOSE_MCP_LISTEN").unwrap_or_else(|_| "0.0.0.0:8765".into());
    let port = listen.rsplit(':').next().unwrap_or("8765");
    let mut s = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")),
    )
    .await??;
    s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut buf = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(3), s.read_to_end(&mut buf)).await??;
    if buf.starts_with(b"HTTP/1.0 200") || buf.starts_with(b"HTTP/1.1 200") {
        Ok(())
    } else {
        anyhow::bail!("unhealthy")
    }
}
