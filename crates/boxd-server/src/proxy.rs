//! Host-side HTTP credential forwarding proxy (`coop-proxy` style) and lightweight TCP SSH relay.
//! Real tokens stay strictly in L1 memory and are fed to `curl --config -` over stdin
//! so they never appear in process argv (`/proc/<pid>/cmdline`) or L2 guest memory.

use std::net::SocketAddr;
use std::process::Stdio;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use boxd_foundation::cred_proxy::{CredentialProxy, ProxyDecision};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;

#[derive(Clone)]
pub struct CredProxyServerState {
    pub cred_proxy: CredentialProxy,
}

pub fn build_cred_proxy_router(cred_proxy: CredentialProxy) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok", "service": "boxd-cred-proxy" })) }))
        .route("/forward", post(forward_handler))
        .with_state(CredProxyServerState { cred_proxy })
}

async fn forward_handler(
    State(state): State<CredProxyServerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let cap_token = headers
        .get("x-boxd-capability")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let target_url = headers
        .get("x-boxd-target-url")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let method = headers
        .get("x-boxd-method")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("GET")
        .to_ascii_uppercase();

    if !target_url.starts_with("https://") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "X-Boxd-Target-Url must use https://" })),
        )
            .into_response();
    }
    let after_scheme = &target_url["https://".len()..];
    let (host_port, url_path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    if host_port.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid target url host" })),
        )
            .into_response();
    }

    let real_token = match state
        .cred_proxy
        .authorize_url(cap_token, host_port, url_path)
        .await
    {
        ProxyDecision::Allow { injected_bearer } => injected_bearer,
        ProxyDecision::ForbiddenHost(h) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": format!("host not allow-listed: {h}") })),
            )
                .into_response();
        }
        ProxyDecision::ForbiddenPath(p) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": format!("path not allow-listed: {p}") })),
            )
                .into_response();
        }
        ProxyDecision::Unauthorized => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid or revoked capability token" })),
            )
                .into_response();
        }
    };

    // Pass header via stdin (`--config -`) so `real_token` never appears in argv/ps!
    let mut cfg = format!(
        "url = \"{}\"\nrequest = \"{}\"\nheader = \"Authorization: Bearer {}\"\nheader = \"User-Agent: boxd-cred-proxy/0.1\"\nsilent\nshow-error\n",
        target_url.replace('"', ""),
        method.replace('"', ""),
        real_token.replace('"', ""),
    );
    if !body.is_empty() {
        cfg.push_str(&format!(
            "data-raw = \"{}\"\n",
            String::from_utf8_lossy(&body)
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        ));
    }

    let mut child = match Command::new("curl")
        .args(["--max-time", "15", "--write-out", "\n%{http_code}", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("failed to spawn curl: {e}") })),
            )
                .into_response();
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes()).await;
    }
    match child.wait_with_output().await {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let (resp_body, code_str) = text.rsplit_once('\n').unwrap_or((&text, "200"));
            let code = StatusCode::from_u16(code_str.trim().parse().unwrap_or(200))
                .unwrap_or(StatusCode::OK);
            (code, resp_body.to_string()).into_response()
        }
        Ok(out) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": String::from_utf8_lossy(&out.stderr).trim() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Minimal TCP relay binding `listen_addr` (e.g. `127.0.0.1:2222`) and forwarding
/// raw SSH bytes dynamically to the latest running L2 VM's `<guest_ip>:22`,
/// or a fixed `fallback_target` when configured.
pub async fn run_ssh_tcp_relay(
    listen_addr: SocketAddr,
    runtime: Option<boxd_foundation::runtime::FirecrackerManager>,
    fallback_target: Option<String>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(listen_addr).await?;
    tracing::info!("boxd-ssh tcp relay listening on {listen_addr} (dynamic={})", runtime.is_some());
    loop {
        let (mut inbound, peer) = listener.accept().await?;
        let target = if let Some(ref rt) = runtime {
            rt.latest_guest_ip()
                .await
                .map(|ip| format!("{ip}:22"))
                .or_else(|| fallback_target.clone())
        } else {
            fallback_target.clone()
        };
        let Some(target) = target else {
            tracing::warn!(%peer, "ssh relay rejected: no running L2 VM with guest IP");
            continue;
        };
        tokio::spawn(async move {
            match TcpStream::connect(&target).await {
                Ok(mut outbound) => {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
                Err(e) => {
                    tracing::warn!(%peer, %target, error = %e, "ssh relay upstream connect failed");
                }
            }
        });
    }
}
