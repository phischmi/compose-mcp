//! compose-mcp – schlanker MCP-Server für Docker & Docker Compose.
//!
//! Modi:
//!   compose-mcp              Streamable HTTP auf COMPOSE_MCP_LISTEN (Standard 0.0.0.0:8765, Pfad /mcp)
//!   compose-mcp stdio        MCP über stdin/stdout (z. B. `docker exec -i compose-mcp /compose-mcp stdio`)
//!   compose-mcp healthcheck  Für den Docker-HEALTHCHECK (FROM scratch hat kein curl)

mod compose;
mod config;
mod server;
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

    // Logs immer nach stderr – stdout gehört im stdio-Modus dem MCP-Protokoll.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("COMPOSE_MCP_LOG")
                .unwrap_or_else(|_| "info,rmcp=warn".into()),
        )
        .init();

    let cfg = Arc::new(Config::from_env(stdio_mode)?);
    let docker =
        Arc::new(Docker::connect_with_defaults().context("Docker-Verbindung (DOCKER_HOST)")?);
    let version = docker
        .version()
        .await
        .context("Docker-Engine nicht erreichbar – DOCKER_HOST bzw. Socket-Proxy prüfen")?;
    let me = Arc::new(SelfInfo::detect(&docker).await);
    let proto = ComposeMcp::new(cfg.clone(), docker.clone(), me.clone());

    tracing::info!(
        engine = version.version.as_deref().unwrap_or("?"),
        tier = cfg.tier.as_str(),
        tools = proto.tool_count(),
        roots = %compose::fmt_roots(&cfg.compose_roots),
        own_project = me.project.as_deref().unwrap_or("-"),
        "compose-mcp {} bereit",
        env!("CARGO_PKG_VERSION")
    );

    if stdio_mode {
        let service = proto.serve(stdio()).await?;
        service.waiting().await?;
        return Ok(());
    }

    let ct = CancellationToken::new();
    // Zustandslos: jede Anfrage steht für sich. Kein Session-Speicher, und Clients
    // verlieren nach einem Neustart von compose-mcp nicht ihre Verbindung.
    // Origin-Prüfung: Anfragen aus Browsern (mit Origin-Header) werden abgelehnt.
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
        // Äußerste Schicht: fremde Netze sehen nicht einmal den Token-Check.
        .layer(middleware::from_fn_with_state(nets, only_allowed_nets));

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("Kann nicht auf {} lauschen", cfg.listen))?;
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

/// Nur Clients aus erlaubten Netzen (Standard: LAN/privat) zulassen.
/// Loopback ist immer erlaubt: Das ist der Container selbst (Healthcheck).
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
        tracing::warn!(%peer, "Abgelehnt: Adresse nicht in COMPOSE_MCP_ALLOWED_NETS");
        (StatusCode::FORBIDDEN, "forbidden").into_response()
    }
}

/// Bearer-Token prüfen (konstante Laufzeit beim Vergleich).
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
        tracing::warn!("Abgelehnt: fehlendes/falsches Token");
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
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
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
    if String::from_utf8_lossy(&buf).starts_with("HTTP/1.0 200")
        || String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200")
    {
        Ok(())
    } else {
        anyhow::bail!("unhealthy")
    }
}
