mod proxy;
mod sccache_proxy;
mod ssh_gateway;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use boxd_api::{
    AppState, build_router,
    cache_routes::{CacheProxyMetrics, S3Client, S3ProxyConfig, sync_s3_inventory},
    cost_ttl_routes::{TtlSweepParams, run_ttl_sweep},
};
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
            paths.resolve_images_dir_from_env();
            if let Ok(v) = std::env::var("BOXD_RUNTIME_DIR") {
                paths.runtime_dir = PathBuf::from(v);
            }
            // Startup self-check (N8): fail fast with actionable message if BOXD_RUNTIME_DIR is unwritable.
            if let Err(e) = std::fs::create_dir_all(&paths.runtime_dir) {
                anyhow::bail!(
                    "failed to create BOXD_RUNTIME_DIR ({}): {e}. Check systemd RuntimeDirectory=boxd and ownership.",
                    paths.runtime_dir.display()
                );
            }
            if let Ok(v) = std::env::var("BOXD_L2_BRIDGE") {
                if !v.trim().is_empty() {
                    paths.l2_bridge = Some(v);
                }
            }
            if let Ok(v) = std::env::var("BOXD_L2_GW_IP") {
                paths.l2_gateway_ip = v;
            }
            if let Ok(v) = std::env::var("BOXD_TAP_POOL_SIZE") {
                if let Ok(n) = v.parse::<usize>() {
                    paths.tap_pool_size = n;
                }
            }
            if let Ok(v) = std::env::var("BOXD_MEM_SNAP_DIR") {
                paths.mem_snapshot_dir = PathBuf::from(v);
            }
            let mgr = FirecrackerManager::new(paths);
            mgr.warm_tap_pool().await;
            Some(mgr)
        }
        "mock" => None,
        other => anyhow::bail!("unsupported BOXD_RUNTIME_MODE: {other}"),
    };

    let store = BoxdStore::connect(&db_url).await?;

    // Startup state reconciliation (v2.6): if boxd-server restarted (e.g. after OOM/crash),
    // any DB row still marked `running` has no live Firecracker process inside this runtime;
    // mark it `stopped` (disk preserved) so agents don't hit stale "running / vsock unreachable" VMs.
    if let Some(ref rt) = runtime {
        if let Ok(vms) = store.list_vms().await {
            let mut reconciled_running = 0usize;
            let mut reconciled_paused = 0usize;
            for vm in vms {
                match vm.state {
                    boxd_domain::vm::VmState::Running => {
                        if rt.client_for(&vm.id).await.is_none() {
                            let _ = store
                                .update_vm_state(&vm.id, boxd_domain::vm::VmState::Stopped, false)
                                .await;
                            let _ = store
                                .record_vm_event(
                                    &vm.id,
                                    "vm_reconciled_stopped",
                                    "startup reconciliation reset stale running state to stopped (disk preserved)",
                                    &serde_json::json!({ "previous_state": "running" }),
                                )
                                .await;
                            tracing::warn!(vm_id = %vm.id, "reconciled orphaned running VM -> stopped (disk preserved)");
                            reconciled_running += 1;
                        }
                    }
                    boxd_domain::vm::VmState::Paused => {
                        if !rt.mem_snapshot_exists(&vm.id).await {
                            let _ = store
                                .update_vm_state(&vm.id, boxd_domain::vm::VmState::Stopped, false)
                                .await;
                            let _ = store
                                .record_vm_event(
                                    &vm.id,
                                    "vm_reconciled_stopped",
                                    "startup reconciliation reset paused VM missing mem snapshot to stopped",
                                    &serde_json::json!({ "previous_state": "paused" }),
                                )
                                .await;
                            tracing::warn!(vm_id = %vm.id, "reconciled paused VM missing mem snapshot -> stopped (disk preserved)");
                            reconciled_paused += 1;
                        }
                    }
                    _ => {}
                }
            }
            if reconciled_running > 0 || reconciled_paused > 0 {
                tracing::info!(reconciled_running, reconciled_paused, "startup VM state reconciliation complete");
            }
        }
    }

    let mut policy = SchedulerPolicy::default();
    if let Ok(v) = std::env::var("BOXD_STOPPED_TTL_MODE") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            policy.stopped_ttl_mode = trimmed.to_string();
        }
    }
    if let Some(secs) = std::env::var("BOXD_STOPPED_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&n| n >= 0)
    {
        policy.stopped_ttl_secs = secs;
    }
    if let Ok(v) = std::env::var("BOXD_TTL_GRACE_CUTOFF") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            policy.ttl_grace_cutoff = Some(
                chrono::DateTime::parse_from_rfc3339(trimmed)
                    .context("invalid BOXD_TTL_GRACE_CUTOFF (expected RFC3339 timestamp)")?
                    .with_timezone(&chrono::Utc),
            );
        }
    }

    let build_sem = BuildSemaphore::new(policy.max_concurrent_builds);
    let (events, _) = broadcast::channel(256);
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

    let cache_config = S3ProxyConfig::from_env();
    let s3_backend = S3Client::from_config(&cache_config).context("invalid BOXD_RUSTFS_ENDPOINT")?;
    let cache_metrics = Arc::new(CacheProxyMetrics::default());

    let app_state = AppState {
        store: store.clone(),
        storage: storage.clone(),
        runtime: runtime.clone(),
        cred_proxy,
        policy: policy.clone(),
        build_sem,
        auth_token,
        events: events.clone(),
        cache_config: cache_config.clone(),
        s3_backend: s3_backend.clone(),
        cache_metrics: cache_metrics.clone(),
    };

    if let Some(ref bind_str) = cache_config.proxy_bind {
        let addr: SocketAddr = bind_str
            .parse()
            .context("invalid BOXD_SCCACHE_PROXY_BIND")?;
        let proxy_state = sccache_proxy::SccacheProxyState {
            store: store.clone(),
            s3: s3_backend.clone(),
            config: cache_config.clone(),
            metrics: cache_metrics.clone(),
        };
        tokio::spawn(async move {
            let app = sccache_proxy::build_sccache_proxy_router(proxy_state);
            match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    tracing::info!("boxd-sccache-proxy listening on http://{addr}");
                    let _ = axum::serve(listener, app).await;
                }
                Err(e) => tracing::error!("failed to bind boxd-sccache-proxy on {addr}: {e}"),
            }
        });

        let sync_store = store.clone();
        let sync_s3 = s3_backend.clone();
        let sync_cfg = cache_config.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            for attempt in 1..=3 {
                match sync_s3_inventory(&sync_store, &sync_s3, &sync_cfg).await {
                    Ok(res) => {
                        tracing::info!(
                            bucket = %res.bucket,
                            scanned_objects = res.scanned_objects,
                            total_bytes = res.total_bytes,
                            protected_bytes = res.protected_bytes,
                            "initial rustfs inventory sync complete"
                        );
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(attempt, error = %e, "startup rustfs inventory sync deferred");
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                }
            }
        });
    }

    let reaper_state = app_state.clone();
    let reaper_store = store;
    let reaper_rt = runtime.clone();
    let reaper_policy = policy;
    let reaper_events = events;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut warned_leases: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            ticker.tick().await;
            let now = chrono::Utc::now();
            // Emit one-shot lease expiry warning when remaining lease <= 300s (v2.7).
            if let Ok(active_leases) = reaper_store.active_lease_expiries(now).await {
                for (vm_id, exp) in active_leases {
                    let rem = exp.signed_duration_since(now).num_seconds();
                    if rem <= 300 {
                        let key = format!("{vm_id}@{}", exp.timestamp());
                        if warned_leases.insert(key) {
                            let msg = format!("activity lease expires in {rem}s");
                            let meta = serde_json::json!({ "vm_id": vm_id, "expires_at": exp.to_rfc3339(), "remaining_secs": rem });
                            let _ = reaper_store.record_vm_event(&vm_id, "vm_lease_expiring_soon", &msg, &meta).await;
                            let _ = reaper_events.send(serde_json::json!({
                                "kind": "vm_lease_expiring_soon",
                                "ts": now.to_rfc3339(),
                                "data": meta,
                            }));
                            tracing::info!(%vm_id, remaining_secs = rem, "lease expiring soon warning emitted");
                        }
                    }
                }
                if warned_leases.len() > 2000 {
                    warned_leases.clear();
                }
            }
            let Ok(vms) = reaper_store.list_vms().await else {
                continue;
            };
            let mut paused_count = vms
                .iter()
                .filter(|v| v.state == boxd_domain::vm::VmState::Paused)
                .count();
            for vm in vms {
                match vm.state {
                    boxd_domain::vm::VmState::Running => {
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
                        let mut next_state = boxd_domain::vm::VmState::Stopped;
                        if let Some(ref rt) = reaper_rt {
                            let snap_used = rt.mem_snapshot_total_bytes().await;
                            if paused_count < reaper_policy.max_paused_vms
                                && snap_used < 15 * 1024 * 1024 * 1024
                            {
                                match rt.snapshot_and_stop(&vm.id).await {
                                    Ok(_) => {
                                        next_state = boxd_domain::vm::VmState::Paused;
                                        paused_count += 1;
                                    }
                                    Err(e) => {
                                        tracing::warn!(vm_id = %vm.id, error = %e, "reaper snapshot failed; stopping");
                                        rt.stop_vm(&vm.id).await;
                                    }
                                }
                            } else {
                                rt.stop_vm(&vm.id).await;
                            }
                        }
                        let _ = reaper_store.update_vm_state(&vm.id, next_state, false).await;
                        let kind = if next_state == boxd_domain::vm::VmState::Paused {
                            "vm_idle_paused"
                        } else {
                            "vm_idle_stopped"
                        };
                        tracing::info!(vm_id = %vm.id, idle_secs, kind, "idle reaper transitioned VM");
                        let _ = reaper_store.record_vm_event(&vm.id, kind, "idle reaper transitioned VM", &serde_json::json!({ "idle_secs": idle_secs })).await;
                        let _ = reaper_events.send(serde_json::json!({
                            "kind": kind,
                            "ts": now.to_rfc3339(),
                            "data": { "vm_id": vm.id, "idle_secs": idle_secs }
                        }));
                    }
                    boxd_domain::vm::VmState::Paused => {
                        if reaper_policy.should_downgrade_paused(vm.last_active_at, now) {
                            if let Some(ref rt) = reaper_rt {
                                rt.delete_memory_snapshot(&vm.id).await;
                            }
                            let _ = reaper_store
                                .update_vm_state(&vm.id, boxd_domain::vm::VmState::Stopped, false)
                                .await;
                            paused_count = paused_count.saturating_sub(1);
                            tracing::info!(vm_id = %vm.id, "idle reaper downgraded Paused -> Stopped (disk preserved)");
                            let _ = reaper_store.record_vm_event(&vm.id, "vm_paused_downgraded", "idle reaper downgraded paused -> stopped (disk preserved)", &serde_json::json!({})).await;
                            let _ = reaper_events.send(serde_json::json!({
                                "kind": "vm_paused_downgraded",
                                "ts": now.to_rfc3339(),
                                "data": { "vm_id": vm.id }
                            }));
                        }
                    }
                    _ => {}
                }
            }
            // Safe Stopped-VM TTL sweep (#10):
            // When BOXD_STOPPED_TTL_MODE=off (default), ONLY VMs with explicit per-VM opt-in
            // `stopped_ttl_secs > 0` are processed; legacy VMs (stopped_ttl_secs=NULL) are untouched.
            match run_ttl_sweep(
                &reaper_state,
                TtlSweepParams::background(&reaper_policy.stopped_ttl_mode, reaper_policy.stopped_ttl_secs),
            )
            .await
            {
                Ok(report) if !report.affected.is_empty() => {
                    tracing::info!(
                        action = %report.action,
                        affected = ?report.affected,
                        reclaimed_disk_bytes = report.reclaimed_disk_bytes,
                        "background TTL sweep completed"
                    );
                }
                Ok(_) => {}
                Err((_, err_body)) => {
                    tracing::warn!(error = %err_body, "background TTL sweep failed");
                }
            }
        }
    });

    // SSH listener (`BOXD_SSH_BIND_ADDR`, default `127.0.0.1:2222`).
    // Default mode `gateway`: `russh` username-routing bastion (`<vm_id>@host`, `<name>@host`, `root+<vm>@host`, `root@host`).
    // Legacy fallback: set `BOXD_SSH_MODE=tcp` for raw TCP forwarding.
    if let Ok(listen_s) = std::env::var("BOXD_SSH_BIND_ADDR") {
        if !listen_s.trim().is_empty() {
            let addr: SocketAddr = listen_s.parse().context("invalid BOXD_SSH_BIND_ADDR")?;
            let fallback = std::env::var("BOXD_SSH_TARGET").ok().filter(|s| !s.trim().is_empty());
            let mode = std::env::var("BOXD_SSH_MODE").unwrap_or_else(|_| "gateway".to_string());
            if mode == "tcp" {
                let rt_clone = runtime.clone();
                tokio::spawn(async move {
                    if let Err(e) = proxy::run_ssh_tcp_relay(addr, rt_clone, fallback).await {
                        tracing::error!("boxd-ssh tcp relay error: {e}");
                    }
                });
            } else {
                let gw_cfg = ssh_gateway::SshGatewayConfig {
                    listen_addr: addr,
                    host_key_path: PathBuf::from(
                        std::env::var("BOXD_SSH_HOST_KEY")
                            .unwrap_or_else(|_| "/var/lib/boxd/ssh_host_ed25519_key".to_string()),
                    ),
                    guest_key_path: PathBuf::from(
                        std::env::var("BOXD_SSH_GUEST_KEY")
                            .unwrap_or_else(|_| "/var/lib/boxd/ssh_guest_ed25519_key".to_string()),
                    ),
                    authorized_keys_path: PathBuf::from(
                        std::env::var("BOXD_SSH_AUTHORIZED_KEYS")
                            .unwrap_or_else(|_| "/home/boxd/.ssh/authorized_keys".to_string()),
                    ),
                    fallback_target: fallback,
                };
                let gw_state = app_state.clone();
                tokio::spawn(async move {
                    if let Err(e) = ssh_gateway::run_ssh_gateway(gw_cfg, gw_state).await {
                        tracing::error!("boxd-ssh username-routing gateway error: {e}");
                    }
                });
            }
        }
    }

    let cleanup_rt = runtime.clone();
    let app = build_router(app_state);

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!("boxd-server listening on http://{bind_addr} (storage={storage_mode}, runtime={runtime_mode})");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    if let Some(rt) = cleanup_rt {
        rt.cleanup_tap_pool().await;
    }
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("received ctrl-c, shutting down boxd-server");
}
