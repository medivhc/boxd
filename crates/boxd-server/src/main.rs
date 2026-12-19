mod proxy;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use boxd_api::{AppState, build_router};
use boxd_domain::scheduler::{BuildSemaphore, SchedulerPolicy};
use boxd_foundation::cred_proxy::CredentialProxy;
use boxd_foundation::runtime::{FirecrackerManager, FirecrackerPaths};
use boxd_foundation::storage::{BtrfsReflinkBackend, CoWBackend, LocalCopyMockBackend, ZfsZvolBackend};
use boxd_store::BoxdStore;
use tokio::sync::broadcast;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Per security boundary in 02-infrastructure-and-security.md:
    // control plane binds strictly to loopback by default.
    let bind_addr: SocketAddr = std::env::var("BOXD_BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:7420".to_string())
        .parse()
        .context("invalid BOXD_BIND_ADDR")?;

    let db_url = std::env::var("BOXD_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:///var/lib/boxd/boxd.db?mode=rwc".to_string());
    let data_root = std::env::var("BOXD_DATA_ROOT").unwrap_or_else(|_| "/var/lib/boxd/storage".to_string());
    let storage_mode = std::env::var("BOXD_STORAGE_BACKEND").unwrap_or_else(|_| "btrfs".to_string());
    let runtime_mode = std::env::var("BOXD_RUNTIME_MODE").unwrap_or_else(|_| "mock".to_string());

    // Single static Bearer token (per user decision #11).
    let auth_token = std::env::var("BOXD_API_TOKEN")
        .context("BOXD_API_TOKEN must be set (single static bearer token)")?;

    let storage: Arc<dyn CoWBackend> = match storage_mode.as_str() {
        "btrfs" => Arc::new(BtrfsReflinkBackend::new(&data_root)),
        "zfs" => {
            let pool = std::env::var("BOXD_ZFS_POOL").unwrap_or_else(|_| "boxdpool".to_string());
            Arc::new(ZfsZvolBackend::new(pool, "boxd"))
        }
        "mock" => Arc::new(LocalCopyMockBackend::new(&data_root)),
        other => anyhow::bail!("unsupported BOXD_STORAGE_BACKEND: {other}"),
    };

    let runtime = match runtime_mode.as_str() {
        "firecracker" => {
            let mut paths = FirecrackerPaths::default();
            if let Ok(v) = std::env::var("BOXD_FC_BIN") {
                paths.firecracker_bin = PathBuf::from(v);
            }
            if let Ok(v) = std::env::var("BOXD_KERNEL_PATH") {
                paths.kernel_path = PathBuf::from(v);
            }
            if let Ok(v) = std::env::var("BOXD_ROOTFS_PATH") {
                paths.rootfs_ext4 = PathBuf::from(v);
            }
            if let Ok(v) = std::env::var("BOXD_RUNTIME_DIR") {
                paths.runtime_dir = PathBuf::from(v);
            }
            if let Ok(v) = std::env::var("BOXD_L2_BRIDGE") {
                if !v.trim().is_empty() {
                    paths.l2_bridge = Some(v);
                }
            }
            if let Ok(v) = std::env::var("BOXD_L2_GW_IP") {
                paths.l2_gateway_ip = v;
            }
            Some(FirecrackerManager::new(paths))
        }
        "mock" => None,
        other => anyhow::bail!("unsupported BOXD_RUNTIME_MODE: {other}"),
    };

    let store = BoxdStore::connect(&db_url).await?;
    let policy = SchedulerPolicy::default();
    let build_sem = BuildSemaphore::new(policy.max_concurrent_builds);
    let (events, _) = broadcast::channel(256);

    let reaper_store = store.clone();
    let reaper_rt = runtime.clone();
    let reaper_policy = policy.clone();
    let reaper_events = events.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            ticker.tick().await;
            let now = chrono::Utc::now();
            let Ok(vms) = reaper_store.list_vms().await else {
                continue;
            };
            for vm in vms {
                if vm.state != boxd_domain::vm::VmState::Running {
                    continue;
                }
                // Respect 5-minute LRU minimum residency cooldown (D5).
                if !reaper_policy.can_evict_lru(vm.last_started_at, now) {
                    continue;
                }
                let idle_secs = now.signed_duration_since(vm.last_active_at).num_seconds();
                if idle_secs < reaper_policy.idle_pause_secs {
                    continue;
                }
                // Respect active activity leases.
                if reaper_store.has_active_lease(&vm.id, now).await.unwrap_or(false) {
                    continue;
                }
                if let Some(ref rt) = reaper_rt {
                    rt.stop_vm(&vm.id).await;
                }
                let _ = reaper_store
                    .update_vm_state(&vm.id, boxd_domain::vm::VmState::Stopped, false)
                    .await;
                tracing::info!(vm_id = %vm.id, idle_secs, "idle reaper stopped VM (disk preserved)");
                let _ = reaper_events.send(serde_json::json!({
                    "kind": "vm_idle_stopped",
                    "ts": now.to_rfc3339(),
                    "data": { "vm_id": vm.id, "idle_secs": idle_secs }
                }));
            }
        }
    });

    let cred_proxy = CredentialProxy::new();

    // Optional Phase 2 host-side credential forwarding proxy listener (e.g. 172.16.0.1:7421).
    if let Ok(bind_s) = std::env::var("BOXD_CRED_PROXY_BIND") {
        if !bind_s.trim().is_empty() {
            let addr: SocketAddr = bind_s.parse().context("invalid BOXD_CRED_PROXY_BIND")?;
            let cp = cred_proxy.clone();
            tokio::spawn(async move {
                let app = proxy::build_cred_proxy_router(cp);
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(listener) => {
                        tracing::info!("boxd-cred-proxy listening on http://{addr}");
                        let _ = axum::serve(listener, app).await;
                    }
                    Err(e) => tracing::error!("failed to bind boxd-cred-proxy on {addr}: {e}"),
                }
            });
        }
    }

    // Optional lightweight dynamic SSH TCP relay listener (e.g. 127.0.0.1:2222 -> latest L2:22).
    if let Ok(listen_s) = std::env::var("BOXD_SSH_BIND_ADDR") {
        if !listen_s.trim().is_empty() {
            let addr: SocketAddr = listen_s.parse().context("invalid BOXD_SSH_BIND_ADDR")?;
            let fallback = std::env::var("BOXD_SSH_TARGET").ok().filter(|s| !s.trim().is_empty());
            let rt_clone = runtime.clone();
            tokio::spawn(async move {
                if let Err(e) = proxy::run_ssh_tcp_relay(addr, rt_clone, fallback).await {
                    tracing::error!("boxd-ssh relay error: {e}");
                }
            });
        }
    }

    let app = build_router(AppState {
        store,
        storage,
        runtime,
        cred_proxy,
        policy,
        build_sem,
        auth_token,
        events,
    });

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!("boxd-server listening on http://{bind_addr} (storage={storage_mode}, runtime={runtime_mode})");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("received ctrl-c, shutting down boxd-server");
}
