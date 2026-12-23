use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response, Sse, sse::Event},
    routing::{get, post, put},
};
use boxd_domain::{
    project::ProjectSpec,
    scheduler::{BuildSemaphore, SchedulerPolicy},
    vm::{VmRecord, VmState},
};
use boxd_foundation::cred_proxy::{CredentialProxy, ProxyDecision};
use boxd_foundation::guest_client::GuestExecRequest;
use boxd_foundation::runtime::FirecrackerManager;
use boxd_foundation::storage::{CoWBackend, SnapshotHandle, VolumeHandle};
use boxd_store::{BoxdStore, ExecTaskRecord, OperationRecord, SnapshotRecord, StoreError};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    pub store: BoxdStore,
    pub storage: Arc<dyn CoWBackend>,
    pub runtime: Option<FirecrackerManager>,
    pub cred_proxy: CredentialProxy,
    pub policy: SchedulerPolicy,
    pub build_sem: BuildSemaphore,
    pub auth_token: String,
    pub events: broadcast::Sender<Value>,
}

pub fn build_router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/v1/projects", get(list_projects).post(upsert_project))
        .route("/v1/projects/:id/warmup", post(warmup_project))
        .route("/v1/operations/:id", get(get_operation))
        .route("/v1/vms", get(list_vms).post(create_vm))
        .route("/v1/vms/:id", get(get_vm).delete(delete_vm))
        .route("/v1/vms/:id/snapshots", get(list_vm_snapshots).post(create_vm_snapshot))
        .route("/v1/vms/:id/fork", post(fork_vm))
        .route("/v1/vms/:id/restore", post(restore_vm))
        .route("/v1/vms/:id/suspend", post(suspend_vm))
        .route("/v1/vms/:id/resume", post(resume_vm))
        .route("/v1/vms/:id/exec", post(exec_vm))
        .route("/v1/vms/:id/tasks", get(list_vm_tasks).delete(purge_vm_tasks))
        .route("/v1/tasks", get(list_all_tasks).delete(purge_all_tasks))
        .route("/v1/tasks/:task_id", get(get_task))
        .route("/v1/tasks/:task_id/cancel", post(cancel_task))
        .route("/v1/vms/:id/ssh", get(get_vm_ssh))
        .route("/v1/vms/:id/ssh/pin", post(pin_vm_ssh))
        .route("/v1/ssh/pin", get(get_ssh_pin).post(pin_ssh_body).delete(clear_ssh_pin))
        .route("/v1/vms/:id/files", put(put_vm_file).get(get_vm_file))
        .route("/v1/vms/:id/files/chunk", put(put_vm_file_chunk))
        .route("/v1/vms/:id/files/commit", post(commit_vm_file_chunks))
        .route("/v1/vms/:id/pause", post(pause_vm_api))
        .route("/v1/vms/:id/unpause", post(unpause_vm_api))
        .route("/v1/vms/:id/secrets", post(inject_vm_secret))
        .route("/v1/vms/:id/capabilities", post(register_vm_capability))
        .route("/v1/cred-proxy/authorize", post(authorize_capability))
        .route("/v1/vms/:id/logs", get(list_vm_logs))
        .route("/v1/vms/:id/activity-leases/:task_id", put(upsert_lease))
        .route("/v1/events/stream", get(events_stream))
        .route("/mcp", post(mcp_handler).get(mcp_method_not_allowed))
        .route_layer(middleware::from_fn_with_state(state.clone(), bearer_auth));

    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/stats", get(stats))
        .route("/ui", get(ui_page))
        .merge(protected)
        .with_state(state)
}

async fn bearer_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = req.headers();
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));

    match token {
        Some(t) if constant_time_eq(t.as_bytes(), state.auth_token.as_bytes()) => {
            Ok(next.run(req).await)
        }
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn request_hash(payload: &str) -> String {
    hex::encode(Sha256::digest(payload.as_bytes()))
}

fn emit_event(state: &AppState, kind: &str, data: Value) {
    let _ = state.events.send(json!({
        "kind": kind,
        "ts": Utc::now().to_rfc3339(),
        "data": data,
    }));
}

const MAX_MEM_SNAPSHOT_BYTES: u64 = 15 * 1024 * 1024 * 1024; // 15 GiB hard cap (ADR-003)

fn configured_volume_size_gib() -> u32 {
    std::env::var("BOXD_VOLUME_SIZE_GIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 1 && n <= 64)
        .unwrap_or(4)
}

async fn stats(State(state): State<AppState>) -> Json<Value> {
    let vms = state.store.list_vms().await.unwrap_or_default();
    let running = vms.iter().filter(|v| v.state == VmState::Running).count();
    let paused = vms.iter().filter(|v| v.state == VmState::Paused).count();
    let stopped = vms.iter().filter(|v| v.state == VmState::Stopped).count();
    let (active_microvms, tap_avail, tap_cap, mem_snap_bytes, pinned_ssh_vm) = match state.runtime {
        Some(ref rt) => (
            rt.active_count().await,
            rt.tap_pool_available().await,
            rt.tap_pool_capacity(),
            rt.mem_snapshot_total_bytes().await,
            rt.pinned_ssh_vm().await,
        ),
        None => (0, 0, 0, 0, None),
    };
    let projects = state.store.list_projects().await.unwrap_or_default().len();
    Json(json!({
        "vms": { "total": vms.len(), "running": running, "paused": paused, "stopped": stopped },
        "active_microvms": active_microvms,
        "projects": projects,
        "build_slots_available": state.build_sem.available(),
        "build_slots_capacity": state.build_sem.capacity(),
        "tap_pool_available": tap_avail,
        "tap_pool_capacity": tap_cap,
        "mem_snapshot_bytes": mem_snap_bytes,
        "max_mem_snapshot_bytes": MAX_MEM_SNAPSHOT_BYTES,
        "storage_backend": format!("{:?}", state.storage.kind()),
        "runtime_mode": if state.runtime.is_some() { "firecracker" } else { "mock" },
        "max_paused_vms": state.policy.max_paused_vms,
        "min_residency_secs": state.policy.min_residency_secs,
        "idle_pause_secs": state.policy.idle_pause_secs,
        "paused_stop_secs": state.policy.paused_stop_secs,
        "max_concurrent_builds": state.policy.max_concurrent_builds,
        "auto_resume": true,
        "auto_resume_from_stopped": true,
        "api_version": "2.2",
        "pinned_ssh_vm": pinned_ssh_vm,
    }))
}

async fn pause_vm_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    if let Some(ref rt) = state.runtime {
        if let Some(api) = rt.api_client_for(&vm.id).await {
            if let Err(e) = api.pause().await {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
            }
        }
    }
    let _ = state.store.update_vm_state(&vm.id, VmState::Paused, false).await;
    emit_event(&state, "vm_paused", json!({ "vm_id": vm.id }));
    (StatusCode::OK, Json(json!({ "vmId": vm.id, "state": "paused" })))
}

async fn unpause_vm_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    if let Some(ref rt) = state.runtime {
        if let Some(api) = rt.api_client_for(&vm.id).await {
            if let Err(e) = api.resume().await {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
            }
        }
    }
    let _ = state.store.update_vm_state(&vm.id, VmState::Running, true).await;
    emit_event(&state, "vm_unpaused", json!({ "vm_id": vm.id }));
    (StatusCode::OK, Json(json!({ "vmId": vm.id, "state": "running" })))
}

fn is_safe_segment(s: &str) -> bool {
    !s.is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains("..")
}

#[derive(Deserialize)]
struct ChunkQuery {
    upload_id: String,
    index: usize,
}

async fn put_vm_file_chunk(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ChunkQuery>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !is_safe_segment(&id) || !is_safe_segment(&q.upload_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid id or upload_id" })));
    }
    match state.store.get_vm(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
    let dir = PathBuf::from(format!("/var/lib/boxd/uploads/{id}/{}", q.upload_id));
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
    }
    let part = dir.join(format!("{:06}.part", q.index));
    if let Err(e) = tokio::fs::write(&part, &body).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
    }
    (StatusCode::OK, Json(json!({ "uploadId": q.upload_id, "index": q.index, "bytes": body.len() })))
}

#[derive(Deserialize)]
struct CommitUploadRequest {
    upload_id: String,
    total_chunks: usize,
    dest_name: String,
}

async fn commit_vm_file_chunks(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CommitUploadRequest>,
) -> impl IntoResponse {
    if !is_safe_segment(&id) || !is_safe_segment(&req.upload_id) || !is_safe_segment(&req.dest_name) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid id, upload_id, or dest_name" })));
    }
    if req.total_chunks == 0 {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "total_chunks must be > 0" })));
    }
    match state.store.get_vm(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
    let dir = PathBuf::from(format!("/var/lib/boxd/uploads/{id}/{}", req.upload_id));
    let out_path = PathBuf::from(format!("/var/lib/boxd/uploads/{id}/{}", req.dest_name));
    if let Some(parent) = out_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }

    let dir_cl = dir.clone();
    let out_cl = out_path.clone();
    let total_chunks = req.total_chunks;
    let stream_res = tokio::task::spawn_blocking(move || -> std::io::Result<(u64, String)> {
        use std::io::Write;
        let mut out = std::fs::File::create(&out_cl)?;
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        let mut buf = vec![0u8; 64 * 1024];
        for idx in 0..total_chunks {
            let part = dir_cl.join(format!("{idx:06}.part"));
            let mut f = std::fs::File::open(&part).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::NotFound, format!("missing chunk {idx}: {e}"))
            })?;
            loop {
                use std::io::Read;
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
                total_bytes += n as u64;
            }
        }
        out.flush()?;
        Ok((total_bytes, hex::encode(hasher.finalize())))
    })
    .await;

    let (total_bytes, sha) = match stream_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            return (code, Json(json!({ "error": e.to_string() })));
        }
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    emit_event(&state, "file_upload_committed", json!({ "vm_id": id, "dest": req.dest_name, "bytes": total_bytes, "sha256": sha }));
    (StatusCode::OK, Json(json!({
        "vmId": id,
        "stagedPath": out_path.to_string_lossy(),
        "bytes": total_bytes,
        "sha256": sha
    })))
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let active_vms = match state.runtime {
        Some(ref rt) => rt.active_count().await,
        None => 0,
    };
    Json(json!({
        "status": "ok",
        "api_version": "2.2",
        "runtime_mode": if state.runtime.is_some() { "firecracker" } else { "mock" },
        "active_microvms": active_vms,
        "storage_backend": format!("{:?}", state.storage.kind()),
        "build_slots_available": state.build_sem.available(),
        "build_slots_capacity": state.build_sem.capacity(),
    }))
}

#[derive(Deserialize)]
struct UpsertProjectRequest {
    spec_toml: String,
}

async fn list_projects(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    let rows = state
        .store
        .list_projects()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(id, repo_url, fp)| json!({ "id": id, "repo_url": repo_url, "last_fingerprint": fp }))
        .collect();
    Ok(Json(json!({ "projects": items })))
}

async fn upsert_project(
    State(state): State<AppState>,
    Json(req): Json<UpsertProjectRequest>,
) -> impl IntoResponse {
    let spec = match ProjectSpec::from_toml_str(&req.spec_toml) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))),
    };
    if let Err(e) = state
        .store
        .upsert_project(&spec.project.id, &spec.project.repo_url, &req.spec_toml)
        .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        );
    }
    emit_event(&state, "project_updated", json!({ "id": spec.project.id }));
    (
        StatusCode::OK,
        Json(json!({ "id": spec.project.id, "repo_url": spec.project.repo_url })),
    )
}

async fn get_operation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_operation(&id).await {
        Ok(Some(op)) => (StatusCode::OK, Json(json!(op))),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "operation not found" }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn warmup_project_impl(state: &AppState, id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let existing = match state.store.get_project_toml(id).await {
        Ok(Some(t)) => t,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "project not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let spec = ProjectSpec::from_toml_str(&existing)
        .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;

    let op_id = format!("op-{}", Uuid::new_v4().simple());
    let op = OperationRecord {
        id: op_id.clone(),
        idempotency_key: None,
        request_hash: request_hash(&existing),
        resource_id: id.to_string(),
        kind: "warmup".into(),
        status: "accepted".into(),
        result_json: None,
        created_at: Utc::now(),
    };
    state
        .store
        .insert_operation(&op)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    emit_event(state, "warmup_accepted", json!({ "project_id": id, "operation_id": op_id }));

    // Spawn async warmup pipeline holding one BuildSemaphore permit.
    let bg_state = state.clone();
    let bg_op = op_id.clone();
    let bg_proj = id.to_string();
    tokio::spawn(async move {
        let _permit = bg_state.build_sem.acquire().await;
        let _ = bg_state.store.update_operation_status(&bg_op, "running", None).await;
        emit_event(&bg_state, "warmup_started", json!({ "project_id": bg_proj, "operation_id": bg_op }));

        let outcome: Result<Value, String> = async {
            let vol = bg_state
                .storage
                .create_base_volume(
                    &format!("warmup-{bg_proj}-{}", &Uuid::new_v4().simple().to_string()[..6]),
                    configured_volume_size_gib(),
                )
                .await
                .map_err(|e| e.to_string())?;
            let mut steps_done = Vec::new();

            if let Some(ref rt) = bg_state.runtime {
                let w_id = format!("warmup-{}", &Uuid::new_v4().simple().to_string()[..8]);
                rt.start_vm(
                    &w_id,
                    &vol.path,
                    spec.runtime.default_vcpus,
                    spec.runtime.default_mem_mib,
                )
                .await
                .map_err(|e| e.to_string())?;

                for step in &spec.warmup.steps {
                    // Per P0 runtime finding: unset SCCACHE_S3_NO_CREDENTIALS if RW creds are supplied via env.
                    let cmd = format!("unset SCCACHE_S3_NO_CREDENTIALS 2>/dev/null || true; {}", step.cmd);
                    let resp = rt.exec(&w_id, &cmd).await.map_err(|e| {
                        format!("step '{}' failed: {e}", step.name)
                    })?;
                    steps_done.push(json!({
                        "name": step.name,
                        "exitCode": resp.exit_code,
                        "durationMs": resp.duration_ms
                    }));
                    emit_event(
                        &bg_state,
                        "warmup_step",
                        json!({ "project_id": bg_proj, "operation_id": bg_op, "step": step.name, "exit_code": resp.exit_code }),
                    );
                    if resp.exit_code != 0 {
                        rt.stop_vm(&w_id).await;
                        let _ = bg_state.storage.destroy(&vol).await;
                        return Err(format!("warmup step '{}' exited {}: {}", step.name, resp.exit_code, resp.stderr));
                    }
                }
                // Flush dirty guest page cache and freeze `/data` before stopping & snapshotting
                // so newly warmed files are guaranteed present on disk inside the CoW snapshot.
                let _ = rt.exec(&w_id, "sync").await;
                if let Some(client) = rt.client_for(&w_id).await {
                    let _ = client.fsfreeze().await;
                }
                rt.stop_vm(&w_id).await;
            } else {
                for step in &spec.warmup.steps {
                    steps_done.push(json!({ "name": step.name, "exitCode": 0, "mode": "mock" }));
                }
            }

            let snap_tag = format!("proj-{bg_proj}-{}", &Uuid::new_v4().simple().to_string()[..8]);
            let snap = bg_state
                .storage
                .snapshot(&vol, &snap_tag)
                .await
                .map_err(|e| e.to_string())?;
            let snap_rec = SnapshotRecord {
                id: format!("snap-{}", &Uuid::new_v4().simple().to_string()[..10]),
                vm_or_project_id: bg_proj.clone(),
                name: snap_tag,
                backend: format!("{:?}", bg_state.storage.kind()),
                handle_path: snap.path.to_string_lossy().to_string(),
                created_at: Utc::now(),
            };
            bg_state
                .store
                .insert_snapshot(&snap_rec)
                .await
                .map_err(|e| e.to_string())?;
            let _ = bg_state.storage.destroy(&vol).await;
            let fp = request_hash(&serde_json::to_string(&steps_done).unwrap_or_default());
            let fp_short = &fp[..16];
            let _ = bg_state.store.update_project_fingerprint(&bg_proj, fp_short).await;
            Ok(json!({ "snapshotId": snap_rec.id, "fingerprint": fp_short, "steps": steps_done }))
        }
        .await;

        match outcome {
            Ok(result) => {
                let _ = bg_state
                    .store
                    .update_operation_status(&bg_op, "succeeded", Some(&result.to_string()))
                    .await;
                emit_event(&bg_state, "warmup_completed", json!({ "project_id": bg_proj, "operation_id": bg_op, "result": result }));
            }
            Err(err) => {
                let payload = json!({ "error": err });
                let _ = bg_state
                    .store
                    .update_operation_status(&bg_op, "failed", Some(&payload.to_string()))
                    .await;
                emit_event(&bg_state, "warmup_failed", json!({ "project_id": bg_proj, "operation_id": bg_op, "error": err }));
            }
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        json!({ "operationId": op_id, "projectId": id, "status": "accepted" }),
    ))
}

async fn warmup_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match warmup_project_impl(&state, &id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize, Serialize)]
struct CreateVmRequest {
    project_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default = "default_branch")]
    branch: String,
    #[serde(default = "default_vcpus")]
    vcpus: u32,
    #[serde(default = "default_mem_mib")]
    mem_mib: u32,
    #[serde(default)]
    setup_cmd: Option<String>,
}

fn default_branch() -> String {
    "main".into()
}
fn default_vcpus() -> u32 {
    4
}
fn default_mem_mib() -> u32 {
    2048
}

async fn list_vms(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    let vms = state
        .store
        .list_vms()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let now = Utc::now();
    let items: Vec<Value> = vms
        .into_iter()
        .map(|vm| {
            let cooldown = state.policy.remaining_cooldown_secs(vm.last_started_at, now);
            json!({
                "vmId": vm.id,
                "id": vm.id,
                "name": vm.name,
                "project_id": vm.project_id,
                "state": vm.state.as_str(),
                "vm": vm,
                "remaining_cooldown_secs": cooldown,
            })
        })
        .collect();
    Ok(Json(json!({ "vms": items })))
}

async fn get_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_vm(&id).await {
        Ok(Some(vm)) => (StatusCode::OK, Json(json!(vm))),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn provision_vm_record(
    state: &AppState,
    req: &CreateVmRequest,
    idem_key: Option<String>,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let raw_payload = serde_json::to_string(req).unwrap_or_default();
    let req_hash = request_hash(&raw_payload);

    if let Some(ref key) = idem_key {
        match state.store.find_idempotent_operation(key, &req_hash).await {
            Ok(Some(existing)) => {
                return Ok((
                    StatusCode::ACCEPTED,
                    json!({
                        "operationId": existing.id,
                        "vmId": existing.resource_id,
                        "idempotentReplay": true
                    }),
                ));
            }
            Err(StoreError::IdempotencyConflict) => {
                return Err((StatusCode::CONFLICT, json!({ "error": "idempotency_conflict" })));
            }
            Err(e) => {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })));
            }
            Ok(None) => {}
        }
    }

    let vm_id = format!("vm-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let name = req.name.clone().unwrap_or_else(|| vm_id.clone());

    // Provision a real CoW volume via configured CoWBackend (cloning latest project snapshot if available).
    let vol_handle = match state.store.get_latest_snapshot(&req.project_id).await {
        Ok(Some(snap)) => {
            let sh = SnapshotHandle {
                name: snap.name,
                path: PathBuf::from(snap.handle_path),
                kind: state.storage.kind(),
            };
            state
                .storage
                .clone_from_snapshot(&sh, &vm_id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?
        }
        _ => state
            .storage
            .create_base_volume(&vm_id, configured_volume_size_gib())
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?,
    };

    if let Some(ref rt) = state.runtime {
        if let Err(e) = rt.start_vm(&vm_id, &vol_handle.path, req.vcpus, req.mem_mib).await {
            let _ = state.storage.destroy(&vol_handle).await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })));
        }
    }

    let now = Utc::now();
    let vm = VmRecord {
        id: vm_id.clone(),
        name: name.clone(),
        project_id: req.project_id.clone(),
        branch: req.branch.clone(),
        state: VmState::Running,
        fork_of: None,
        vcpus: req.vcpus,
        mem_mib: req.mem_mib,
        volume_path: Some(vol_handle.path.to_string_lossy().to_string()),
        last_active_at: now,
        last_started_at: now,
        created_at: now,
    };
    if let Err(e) = state.store.insert_vm(&vm).await {
        if let Some(ref rt) = state.runtime {
            rt.stop_vm(&vm_id).await;
        }
        let _ = state.storage.destroy(&vol_handle).await;
        let code = match e {
            StoreError::NameConflict => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        return Err((code, json!({ "error": e.to_string() })));
    }
    let mut setup_result: Option<Value> = None;
    if let Some(ref setup_cmd) = req.setup_cmd {
        if !setup_cmd.trim().is_empty() {
            if let Some(ref rt) = state.runtime {
                match rt.exec(&vm_id, setup_cmd).await {
                    Ok(resp) => {
                        setup_result = Some(json!({
                            "exitCode": resp.exit_code,
                            "stdout": resp.stdout,
                            "stderr": resp.stderr,
                            "durationMs": resp.duration_ms,
                        }));
                        if resp.exit_code != 0 {
                            let _ = state.store.record_exec_log(&vm_id, setup_cmd, resp.exit_code, &resp.stdout, &resp.stderr, resp.duration_ms as i64).await;
                            return Err((
                                StatusCode::BAD_REQUEST,
                                json!({
                                    "error": "setup_cmd failed",
                                    "vmId": vm_id,
                                    "setup": setup_result,
                                }),
                            ));
                        }
                    }
                    Err(e) => {
                        return Err((
                            StatusCode::BAD_GATEWAY,
                            json!({ "error": format!("setup_cmd exec failed: {e}"), "vmId": vm_id }),
                        ));
                    }
                }
            }
        }
    }
    let op_id = format!("op-{}", Uuid::new_v4().simple());
    let op = OperationRecord {
        id: op_id.clone(),
        idempotency_key: idem_key,
        request_hash: req_hash,
        resource_id: vm_id.clone(),
        kind: "create_vm".into(),
        status: "accepted".into(),
        result_json: None,
        created_at: now,
    };
    let _ = state.store.insert_operation(&op).await;
    emit_event(state, "vm_created", json!({ "vm_id": vm_id, "name": name }));
    Ok((
        StatusCode::ACCEPTED,
        json!({
            "operationId": op_id,
            "vmId": vm_id,
            "state": "running",
            "volumePath": vm.volume_path,
            "setup": setup_result
        }),
    ))
}

async fn create_vm(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateVmRequest>,
) -> impl IntoResponse {
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    match provision_vm_record(&state, &req, idem_key).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct SnapshotRequest {
    name: String,
}

async fn list_vm_snapshots(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.list_snapshots(&id).await {
        Ok(items) => (StatusCode::OK, Json(json!({ "snapshots": items }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn snapshot_vm_impl(state: &AppState, id: &str, name: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let Some(vol_path) = vm.volume_path.clone() else {
        return Err((StatusCode::CONFLICT, json!({ "error": "vm has no attached volume" })));
    };
    let vol = VolumeHandle {
        id: vm.id.clone(),
        path: PathBuf::from(vol_path),
        kind: state.storage.kind(),
    };
    let snap_tag = format!("{}-{name}", vm.id);
    // N9: Flush dirty guest ext4 pages (`sync`) and freeze `/data` before btrfs reflink snapshot
    // so rollback never loses recently written files.
    let mut synced = false;
    let snap_handle = if let Some(ref rt) = state.runtime {
        if let Some(client) = rt.client_for(&vm.id).await {
            let _ = rt.exec(&vm.id, "sync").await;
            let st = state.storage.clone();
            let vol_c = vol.clone();
            let tag_c = snap_tag.clone();
            synced = true;
            client
                .with_fsfreeze(move || async move { st.snapshot(&vol_c, &tag_c).await })
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?
        } else {
            state
                .storage
                .snapshot(&vol, &snap_tag)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?
        }
    } else {
        state
            .storage
            .snapshot(&vol, &snap_tag)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?
    };
    let rec = SnapshotRecord {
        id: format!("snap-{}", &Uuid::new_v4().simple().to_string()[..10]),
        vm_or_project_id: vm.id.clone(),
        name: name.to_string(),
        backend: format!("{:?}", state.storage.kind()),
        handle_path: snap_handle.path.to_string_lossy().to_string(),
        created_at: Utc::now(),
    };
    state
        .store
        .insert_snapshot(&rec)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    let _ = state.store.touch_vm_active(&vm.id).await;
    emit_event(state, "vm_snapshot_created", json!({ "vm_id": vm.id, "snapshot": name, "synced": synced }));
    let mut out = json!(rec);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("synced".into(), json!(synced));
    }
    Ok((StatusCode::CREATED, out))
}

async fn create_vm_snapshot(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SnapshotRequest>,
) -> impl IntoResponse {
    match snapshot_vm_impl(&state, &id, &req.name).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct ForkRequest {
    #[serde(default = "default_fork_count")]
    count: usize,
}
fn default_fork_count() -> usize {
    1
}

async fn fork_vm_impl(state: &AppState, id: &str, count: usize) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    if count == 0 || count > 5 {
        return Err((StatusCode::BAD_REQUEST, json!({ "error": "fork count must be between 1 and 5" })));
    }
    let src = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "source vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let src_snap = if let Some(ref vol_path) = src.volume_path {
        let vol = VolumeHandle {
            id: src.id.clone(),
            path: PathBuf::from(vol_path),
            kind: state.storage.kind(),
        };
        let tag = format!("fork-{}-{}", src.id, &Uuid::new_v4().simple().to_string()[..8]);
        let snap_res = if let Some(ref rt) = state.runtime {
            if let Some(client) = rt.client_for(&src.id).await {
                let st = state.storage.clone();
                let vol_c = vol.clone();
                let tag_c = tag.clone();
                client
                    .with_fsfreeze(move || async move { st.snapshot(&vol_c, &tag_c).await })
                    .await
            } else {
                state.storage.snapshot(&vol, &tag).await
            }
        } else {
            state.storage.snapshot(&vol, &tag).await
        };
        Some(snap_res.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?)
    } else {
        None
    };

    let mut created = Vec::new();
    let now = Utc::now();
    for _ in 0..count {
        let vm_id = format!("vm-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let child_vol = if let Some(ref sh) = src_snap {
            Some(
                state
                    .storage
                    .clone_from_snapshot(sh, &vm_id)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?
                    .path
                    .to_string_lossy()
                    .to_string(),
            )
        } else {
            None
        };
        let child = VmRecord {
            id: vm_id.clone(),
            name: vm_id.clone(),
            project_id: src.project_id.clone(),
            branch: src.branch.clone(),
            state: VmState::Running,
            fork_of: Some(src.id.clone()),
            vcpus: src.vcpus,
            mem_mib: src.mem_mib,
            volume_path: child_vol.clone(),
            last_active_at: now,
            last_started_at: now,
            created_at: now,
        };
        if let Some(ref rt) = state.runtime {
            if let Some(ref vp) = child_vol {
                if let Err(e) = rt.start_vm(&vm_id, std::path::Path::new(vp), src.vcpus, src.mem_mib).await {
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })));
                }
            }
        }
        if state.store.insert_vm(&child).await.is_ok() {
            created.push(vm_id);
        }
    }
    emit_event(state, "vm_forked", json!({ "source": src.id, "children": created }));
    Ok((StatusCode::ACCEPTED, json!({ "source": src.id, "forked": created })))
}

async fn fork_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ForkRequest>,
) -> impl IntoResponse {
    match fork_vm_impl(&state, &id, req.count).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize, Default)]
struct RestoreRequest {
    #[serde(default)]
    snapshot_name: Option<String>,
}

async fn restore_vm_impl(state: &AppState, id: &str, snapshot_name: Option<&str>) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let snap = match snapshot_name {
        Some(name) => state.store.get_snapshot_by_name(&vm.id, name).await,
        None => state.store.get_latest_snapshot(&vm.id).await,
    };
    if let Some(ref rt) = state.runtime {
        rt.stop_vm(&vm.id).await;
    }
    if let (Ok(Some(s)), Some(vp)) = (snap, vm.volume_path.clone()) {
        let vol = VolumeHandle {
            id: vm.id.clone(),
            path: PathBuf::from(vp),
            kind: state.storage.kind(),
        };
        let sh = SnapshotHandle {
            name: s.name.clone(),
            path: PathBuf::from(s.handle_path),
            kind: state.storage.kind(),
        };
        state
            .storage
            .rollback(&vol, &sh)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    }
    if let (Some(ref rt), Some(ref vp)) = (&state.runtime, &vm.volume_path) {
        rt.start_vm(&vm.id, std::path::Path::new(vp), vm.vcpus, vm.mem_mib)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    }
    let _ = state.store.update_vm_state(&vm.id, VmState::Running, true).await;
    emit_event(state, "vm_restored", json!({ "vm_id": vm.id }));
    Ok((StatusCode::ACCEPTED, json!({ "vmId": vm.id, "status": "restored" })))
}

async fn restore_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<RestoreRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    match restore_vm_impl(&state, &id, req.snapshot_name.as_deref()).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn suspend_vm_impl(state: &AppState, id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let mut final_state = VmState::Stopped;
    let mut snap_bytes: Option<u64> = None;
    let mut mode = "stopped_disk_preserved";
    if let Some(ref rt) = state.runtime {
        let paused_count = state
            .store
            .list_vms()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|v| v.state == VmState::Paused)
            .count();
        let used_bytes = rt.mem_snapshot_total_bytes().await;
        if paused_count < state.policy.max_paused_vms && used_bytes < MAX_MEM_SNAPSHOT_BYTES {
            match rt.snapshot_and_stop(&vm.id).await {
                Ok(bytes) => {
                    final_state = VmState::Paused;
                    snap_bytes = Some(bytes);
                    mode = "paused_memory_snapshot";
                }
                Err(e) => {
                    tracing::warn!(vm_id = %vm.id, error = %e, "memory snapshot failed; downgrading to stopped");
                    rt.stop_vm(&vm.id).await;
                }
            }
        } else {
            rt.stop_vm(&vm.id).await;
        }
    }
    let state_str = match final_state {
        VmState::Paused => "paused",
        _ => "stopped",
    };
    let _ = state.store.update_vm_state(&vm.id, final_state, false).await;
    emit_event(
        state,
        "vm_suspended",
        json!({ "vm_id": vm.id, "state": state_str, "mode": mode, "snapshot_bytes": snap_bytes }),
    );
    Ok((
        StatusCode::OK,
        json!({ "vmId": vm.id, "state": state_str, "mode": mode, "snapshotBytes": snap_bytes }),
    ))
}

async fn suspend_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match suspend_vm_impl(&state, &id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn resume_vm_impl(state: &AppState, id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let mut mode = "cold_boot";
    let mut clock_synced = false;
    if let Some(ref rt) = state.runtime {
        if rt.mem_snapshot_exists(&vm.id).await {
            match rt.restore_from_memory_snapshot(&vm.id).await {
                Ok(_) => {
                    mode = "memory_snapshot_restore";
                    // N10: Firecracker memory snapshot freezes guest wall clock at suspend time;
                    // resync UTC clock immediately via vsock so cargo/git/TLS timestamps stay accurate.
                    let now_unix = Utc::now().timestamp();
                    if let Ok(r) = rt.exec(&vm.id, &format!("date -u -s @{now_unix} >/dev/null 2>&1")).await {
                        clock_synced = r.exit_code == 0;
                    }
                }
                Err(e) => {
                    tracing::warn!(vm_id = %vm.id, error = %e, "memory snapshot restore failed; falling back to cold boot");
                    rt.delete_memory_snapshot(&vm.id).await;
                    if let Some(ref vp) = vm.volume_path {
                        rt.start_vm(&vm.id, std::path::Path::new(vp), vm.vcpus, vm.mem_mib)
                            .await
                            .map_err(|e2| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e2.to_string() })))?;
                    }
                }
            }
        } else if let Some(ref vp) = vm.volume_path {
            rt.start_vm(&vm.id, std::path::Path::new(vp), vm.vcpus, vm.mem_mib)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
        }
    }
    let _ = state.store.update_vm_state(&vm.id, VmState::Running, true).await;
    emit_event(state, "vm_resumed", json!({ "vm_id": vm.id, "state": "running", "mode": mode, "clock_synced": clock_synced }));
    Ok((StatusCode::OK, json!({ "vmId": vm.id, "state": "running", "mode": mode, "clockSynced": clock_synced })))
}

async fn resume_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match resume_vm_impl(&state, &id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn delete_vm_impl(state: &AppState, id: &str, confirm: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    if confirm != vm.id && confirm != vm.name {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "delete_confirmation_required",
                "hint": "Set header X-Confirm-Delete (or confirm arg) to the VM id or name"
            }),
        ));
    }
    if let Some(ref rt) = state.runtime {
        rt.stop_vm(&vm.id).await;
        rt.delete_memory_snapshot(&vm.id).await;
    }
    state.cred_proxy.revoke_for_vm(&vm.id).await;
    if let Some(ref vp) = vm.volume_path {
        let vol = VolumeHandle {
            id: vm.id.clone(),
            path: PathBuf::from(vp),
            kind: state.storage.kind(),
        };
        let _ = state.storage.destroy(&vol).await;
    }
    let _ = state.store.soft_delete_vm(&vm.id).await;
    emit_event(state, "vm_deleted", json!({ "vm_id": vm.id }));
    Ok((StatusCode::OK, json!({ "deleted": vm.id })))
}

async fn delete_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let confirm = headers
        .get("x-confirm-delete")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match delete_vm_impl(&state, &id, confirm).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct ExecRequest {
    cmd: String,
    #[serde(default)]
    is_build: bool,
    #[serde(default, rename = "async")]
    is_async: bool,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    detach: bool,
}

pub async fn ensure_vm_running_by_id(state: &AppState, id_or_name: &str) -> Result<(VmRecord, Option<String>), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id_or_name).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    if vm.state == VmState::Deleted {
        return Err((StatusCode::NOT_FOUND, json!({ "error": "vm is deleted" })));
    }
    ensure_vm_running_for_exec(state, &vm).await?;
    let _ = state.store.touch_vm_active(&vm.id).await;
    let guest_ip = match state.runtime {
        Some(ref rt) => rt.guest_ip_for(&vm.id).await,
        None => None,
    };
    Ok((vm, guest_ip))
}

async fn ensure_vm_running_for_exec(state: &AppState, vm: &VmRecord) -> Result<(), (StatusCode, Value)> {
    let Some(ref rt) = state.runtime else {
        return Ok(());
    };
    if rt.client_for(&vm.id).await.is_some() {
        return Ok(());
    }
    // Transparent auto-resume for Paused (memory restore ~212ms) and Stopped VMs (cold boot ~1.0s) — N3!
    if vm.state == VmState::Paused || rt.mem_snapshot_exists(&vm.id).await {
        resume_vm_impl(state, &vm.id).await?;
        emit_event(state, "vm_auto_resumed", json!({ "vm_id": vm.id, "mode": "memory_snapshot_restore" }));
        return Ok(());
    }
    if vm.state == VmState::Stopped && vm.volume_path.is_some() {
        resume_vm_impl(state, &vm.id).await?;
        emit_event(state, "vm_auto_resumed", json!({ "vm_id": vm.id, "mode": "cold_boot" }));
        return Ok(());
    }
    Err((
        StatusCode::CONFLICT,
        json!({
            "error": format!(
                "vm {} is {} (not running); call MCP tool sandbox_resume or POST /v1/vms/{}/resume first",
                vm.id, vm.state.as_str(), vm.id
            ),
            "state": vm.state.as_str(),
            "vmId": vm.id,
        }),
    ))
}

async fn exec_vm_impl(state: &AppState, id: &str, cmd: &str, is_build: bool) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    exec_vm_with_options(state, id, cmd, is_build, false, None, false).await
}

async fn exec_vm_with_options(
    state: &AppState,
    id: &str,
    cmd: &str,
    is_build: bool,
    is_async: bool,
    timeout_secs: Option<u64>,
    detach: bool,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    ensure_vm_running_for_exec(state, &vm).await?;
    let _ = state.store.touch_vm_active(&vm.id).await;

    let exec_id = format!("ex-{}", &Uuid::new_v4().simple().to_string()[..12]);

    if is_async {
        let now = Utc::now();
        let task_id = format!("task-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let task_rec = ExecTaskRecord {
            id: task_id.clone(),
            vm_id: vm.id.clone(),
            exec_id: exec_id.clone(),
            command: cmd.to_string(),
            is_build,
            status: "queued".to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            duration_ms: None,
            created_at: now,
            updated_at: now,
        };
        state
            .store
            .insert_exec_task(&task_rec)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
        emit_event(state, "task_queued", json!({ "task_id": task_id, "vm_id": vm.id, "exec_id": exec_id }));

        let bg_state = state.clone();
        let bg_task_id = task_id.clone();
        let bg_vm_id = vm.id.clone();
        let bg_exec_id = exec_id.clone();
        let bg_cmd = cmd.to_string();
        tokio::spawn(async move {
            let _permit = if is_build {
                Some(bg_state.build_sem.acquire().await)
            } else {
                None
            };
            // Check if cancelled while waiting in build queue.
            if let Ok(Some(cur)) = bg_state.store.get_exec_task(&bg_task_id).await {
                if cur.status == "cancelled" {
                    return;
                }
            }
            let _ = bg_state.store.update_exec_task(&bg_task_id, "running", None, "", "", None).await;
            let _ = bg_state.store.touch_vm_active(&bg_vm_id).await;
            emit_event(&bg_state, "task_running", json!({ "task_id": bg_task_id, "vm_id": bg_vm_id }));

            let (status, exit_code, stdout, stderr, duration_ms) = if let Some(ref rt) = bg_state.runtime {
                let req = GuestExecRequest {
                    cmd: bg_cmd.clone(),
                    workdir: None,
                    exec_id: Some(bg_exec_id.clone()),
                    timeout_secs,
                    detach,
                };
                match rt.exec_with_options(&bg_vm_id, &req).await {
                    Ok(resp) => {
                        let st = if resp.timed_out {
                            "timed_out"
                        } else if resp.exit_code == 0 {
                            "succeeded"
                        } else {
                            "failed"
                        };
                        (st, Some(resp.exit_code), resp.stdout, resp.stderr, Some(resp.duration_ms as i64))
                    }
                    Err(e) => ("failed", Some(-1), String::new(), e.to_string(), None),
                }
            } else {
                (
                    "succeeded",
                    Some(0),
                    format!("[queued-mock] guest exec on {bg_vm_id}: {bg_cmd}"),
                    String::new(),
                    Some(1),
                )
            };

            // Preserve `cancelled` status if user cancelled while executing.
            let final_status = match bg_state.store.get_exec_task(&bg_task_id).await {
                Ok(Some(cur)) if cur.status == "cancelled" => "cancelled",
                _ => status,
            };
            let _ = bg_state
                .store
                .update_exec_task(&bg_task_id, final_status, exit_code, &stdout, &stderr, duration_ms)
                .await;
            let _ = bg_state
                .store
                .record_exec_log(
                    &bg_vm_id,
                    &bg_cmd,
                    exit_code.unwrap_or(-1),
                    &stdout,
                    &stderr,
                    duration_ms.unwrap_or(0),
                )
                .await;
            emit_event(
                &bg_state,
                "task_completed",
                json!({ "task_id": bg_task_id, "vm_id": bg_vm_id, "status": final_status, "exit_code": exit_code }),
            );
        });

        return Ok((
            StatusCode::ACCEPTED,
            json!({
                "taskId": task_id,
                "vmId": vm.id,
                "execId": exec_id,
                "status": "queued"
            }),
        ));
    }

    let _permit = if is_build {
        Some(state.build_sem.acquire().await)
    } else {
        None
    };
    let (exit_code, stdout, stderr, duration_ms, timed_out, detached_pid) = if let Some(ref rt) = state.runtime {
        let req = GuestExecRequest {
            cmd: cmd.to_string(),
            workdir: None,
            exec_id: Some(exec_id.clone()),
            timeout_secs,
            detach,
        };
        match rt.exec_with_options(&vm.id, &req).await {
            Ok(resp) => (
                resp.exit_code,
                resp.stdout,
                resp.stderr,
                resp.duration_ms as i64,
                resp.timed_out,
                resp.detached_pid,
            ),
            Err(e) => {
                let _ = state.store.record_exec_log(&vm.id, cmd, -1, "", &e.to_string(), 0).await;
                return Err((StatusCode::BAD_GATEWAY, json!({ "error": e.to_string() })));
            }
        }
    } else {
        (
            0,
            format!("[queued] guest exec on {} (vol={:?}): {}", vm.id, vm.volume_path, cmd),
            String::new(),
            1,
            false,
            if detach { Some(99999) } else { None },
        )
    };
    let log_id = state
        .store
        .record_exec_log(&vm.id, cmd, exit_code, &stdout, &stderr, duration_ms)
        .await
        .unwrap_or(0);
    emit_event(
        state,
        "vm_exec",
        json!({ "vm_id": vm.id, "log_id": log_id, "exit_code": exit_code, "timed_out": timed_out, "cmd": cmd }),
    );
    let http_code = if timed_out { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::OK };
    Ok((
        http_code,
        json!({
            "vmId": vm.id,
            "execId": exec_id,
            "logId": log_id,
            "exitCode": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "durationMs": duration_ms,
            "timedOut": timed_out,
            "detachedPid": detached_pid
        }),
    ))
}

#[derive(Deserialize)]
struct TasksQuery {
    #[serde(default)]
    vm_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default = "default_logs_limit")]
    limit: i64,
}

async fn list_all_tasks(
    State(state): State<AppState>,
    Query(q): Query<TasksQuery>,
) -> impl IntoResponse {
    match state
        .store
        .list_exec_tasks(q.vm_id.as_deref(), q.status.as_deref(), q.limit)
        .await
    {
        Ok(tasks) => (StatusCode::OK, Json(json!({ "tasks": tasks }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn purge_vm_tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.purge_exec_tasks(Some(&id)).await {
        Ok(deleted) => (StatusCode::OK, Json(json!({ "vmId": id, "purged": deleted }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn purge_all_tasks(State(state): State<AppState>) -> impl IntoResponse {
    match state.store.purge_exec_tasks(None).await {
        Ok(deleted) => (StatusCode::OK, Json(json!({ "purged": deleted }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn list_vm_tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    match state.store.list_vm_exec_tasks(&id, q.limit).await {
        Ok(tasks) => (StatusCode::OK, Json(json!({ "tasks": tasks }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn get_task_impl(state: &AppState, task_id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    match state.store.get_exec_task(task_id).await {
        Ok(Some(t)) => {
            let _ = state.store.touch_vm_active(&t.vm_id).await;
            Ok((StatusCode::OK, json!(t)))
        }
        Ok(None) => Err((StatusCode::NOT_FOUND, json!({ "error": "task not found" }))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    }
}

async fn get_task(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match get_task_impl(&state, &task_id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn cancel_task_impl(state: &AppState, task_id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let task = match state.store.get_exec_task(task_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "task not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    let mut signalled = false;
    if let Some(ref rt) = state.runtime {
        signalled = rt.cancel_exec(&task.vm_id, &task.exec_id).await.unwrap_or(false);
    }
    let _ = state
        .store
        .update_exec_task(&task.id, "cancelled", task.exit_code, &task.stdout, &task.stderr, task.duration_ms)
        .await;
    emit_event(state, "task_cancelled", json!({ "task_id": task.id, "vm_id": task.vm_id, "signalled": signalled }));
    Ok((
        StatusCode::OK,
        json!({ "taskId": task.id, "vmId": task.vm_id, "status": "cancelled", "signalled": signalled }),
    ))
}

async fn cancel_task(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match cancel_task_impl(&state, &task_id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct PutFileRequest {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct ReadFileQuery {
    path: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_read_limit")]
    limit: usize,
}
fn default_read_limit() -> usize {
    65536
}

fn is_safe_data_path(path: &str) -> bool {
    path.starts_with("/data/") && !path.contains("..") && !path.contains('\0')
}

async fn read_vm_file_impl(
    state: &AppState,
    id: &str,
    path: &str,
    offset: usize,
    limit: usize,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    if !is_safe_data_path(path) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "path must stay strictly inside /data/ without '..'" }),
        ));
    }
    let capped_limit = limit.clamp(1, 512 * 1024);
    let escaped_path = path.replace('\'', "'\\''");
    let py = format!(
        "python3 -c \"import json,os,sys; p='{escaped_path}'; \
sys.exit(44) if not os.path.isfile(p) else None; \
b=open(p,'rb').read(); tot=len(b); off={offset}; lim={capped_limit}; \
chunk=b[off:off+lim]; \
print(json.dumps({{'totalBytes':tot,'offset':off,'limit':lim,'truncated':(off+len(chunk)<tot),'content':chunk.decode('utf-8','replace')}}))\""
    );
    match exec_vm_impl(state, id, &py, false).await {
        Ok((_, body)) => {
            let exit = body.get("exitCode").and_then(|v| v.as_i64()).unwrap_or(-1);
            if exit == 44 {
                return Err((StatusCode::NOT_FOUND, json!({ "error": format!("file not found: {path}") })));
            }
            if exit != 0 {
                return Err((StatusCode::BAD_REQUEST, body));
            }
            let stdout = body.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
            match serde_json::from_str::<Value>(stdout.trim()) {
                Ok(mut parsed) => {
                    if let Some(obj) = parsed.as_object_mut() {
                        obj.insert("vmId".into(), json!(id));
                        obj.insert("path".into(), json!(path));
                    }
                    Ok((StatusCode::OK, parsed))
                }
                Err(_) => Ok((StatusCode::OK, json!({ "vmId": id, "path": path, "content": stdout, "truncated": false }))),
            }
        }
        Err(e) => Err(e),
    }
}

async fn get_vm_file(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ReadFileQuery>,
) -> impl IntoResponse {
    match read_vm_file_impl(&state, &id, &q.path, q.offset, q.limit).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn search_vm_files_impl(
    state: &AppState,
    id: &str,
    pattern: &str,
    path: &str,
    max_results: usize,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    if pattern.is_empty() {
        return Err((StatusCode::BAD_REQUEST, json!({ "error": "pattern must not be empty" })));
    }
    if !is_safe_data_path(path) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "path must stay strictly inside /data/ without '..'" }),
        ));
    }
    let lim = max_results.clamp(1, 500);
    let esc_pat = pattern.replace('\'', "'\\''");
    let esc_path = path.replace('\'', "'\\''");
    let cmd = format!(
        "grep -rnI --exclude-dir=.git --exclude-dir=target --exclude-dir=node_modules -- '{esc_pat}' '{esc_path}' 2>/dev/null | head -n {lim} || true"
    );
    let (_, body) = exec_vm_impl(state, id, &cmd, false).await?;
    let stdout = body.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
    let matches: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    Ok((
        StatusCode::OK,
        json!({
            "vmId": id,
            "path": path,
            "pattern": pattern,
            "count": matches.len(),
            "matches": matches,
        }),
    ))
}

async fn patch_vm_file_impl(
    state: &AppState,
    id: &str,
    path: &str,
    target: &str,
    replacement: &str,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    if !is_safe_data_path(path) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "path must stay strictly inside /data/ without '..'" }),
        ));
    }
    if target.is_empty() {
        return Err((StatusCode::BAD_REQUEST, json!({ "error": "target must not be empty" })));
    }
    // Pass payload via hex-encoded JSON to completely eliminate shell quoting hazards (B13) with zero new deps.
    let payload = serde_json::to_string(&json!({
        "path": path,
        "target": target,
        "replacement": replacement,
    }))
    .unwrap_or_default();
    let hex_payload = hex::encode(payload.as_bytes());
    let cmd = format!(
        "python3 -c \"import json,os,sys; d=json.loads(bytes.fromhex('{hex_payload}').decode()); p=d['path']; \
sys.exit(44) if not os.path.isfile(p) else None; \
s=open(p,'r',encoding='utf-8').read(); c=s.count(d['target']); \
sys.exit(45) if c==0 else None; \
open(p,'w',encoding='utf-8').write(s.replace(d['target'], d['replacement'])); \
print(json.dumps({{'replacements':c,'path':p}}))\""
    );
    let (_, body) = exec_vm_impl(state, id, &cmd, false).await?;
    let exit = body.get("exitCode").and_then(|v| v.as_i64()).unwrap_or(-1);
    if exit == 44 {
        return Err((StatusCode::NOT_FOUND, json!({ "error": format!("file not found: {path}") })));
    }
    if exit == 45 {
        return Err((StatusCode::CONFLICT, json!({ "error": "target text not found in file" })));
    }
    if exit != 0 {
        return Err((StatusCode::BAD_REQUEST, body));
    }
    let stdout = body.get("stdout").and_then(|v| v.as_str()).unwrap_or("{}");
    let mut parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|_| json!({ "path": path }));
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("vmId".into(), json!(id));
    }
    Ok((StatusCode::OK, parsed))
}

async fn put_vm_file(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PutFileRequest>,
) -> impl IntoResponse {
    if !req.path.starts_with("/data/workspace/") || req.path.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must stay strictly inside /data/workspace/ without '..'" })),
        );
    }
    let escaped_content = req.content.replace('\'', "'\\''");
    let escaped_path = req.path.replace('\'', "'\\''");
    let cmd = format!(
        "mkdir -p \"$(dirname '{escaped_path}')\" && printf '%s' '{escaped_content}' > '{escaped_path}'"
    );
    match exec_vm_impl(&state, &id, &cmd, false).await {
        Ok((code, mut body)) => {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("writtenPath".into(), json!(req.path));
                obj.insert("bytes".into(), json!(req.content.len()));
            }
            (code, Json(body))
        }
        Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct InjectSecretRequest {
    name: String,
    value: String,
}

async fn inject_vm_secret(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<InjectSecretRequest>,
) -> impl IntoResponse {
    // Phase 1: secrets go straight to guest tmpfs `/run/secrets` over vsock.
    // Never persisted to SQLite, never logged, never included in snapshots.
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let Some(ref rt) = state.runtime else {
        return (
            StatusCode::OK,
            Json(json!({ "vmId": vm.id, "name": req.name, "mode": "mock" })),
        );
    };
    match rt.inject_secret(&vm.id, &req.name, &req.value).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "vmId": vm.id, "name": req.name, "stored": "tmpfs:/run/secrets" })),
        ),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string() }))),
    }
}

async fn exec_vm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ExecRequest>,
) -> impl IntoResponse {
    match exec_vm_with_options(
        &state,
        &id,
        &req.cmd,
        req.is_build,
        req.is_async,
        req.timeout_secs,
        req.detach,
    )
    .await
    {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn get_vm_ssh(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let (guest_ip, pinned) = match state.runtime {
        Some(ref rt) => (
            rt.guest_ip_for(&vm.id).await,
            rt.pinned_ssh_vm().await.as_deref() == Some(vm.id.as_str()),
        ),
        None => (None, false),
    };
    (
        StatusCode::OK,
        Json(json!({
            "vmId": vm.id,
            "user": vm.id,
            "legacyUser": "root",
            "routing": "username",
            "command": format!("ssh -p 2222 {}@127.0.0.1", vm.id),
            "host": "127.0.0.1",
            "port": 2222,
            "guestIp": guest_ip,
            "pinned": pinned,
            "nexusService": "boxd-l1/boxd-ssh"
        })),
    )
}

async fn pin_vm_ssh(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    if let Some(ref rt) = state.runtime {
        rt.pin_ssh_vm(&vm.id).await;
    }
    emit_event(&state, "ssh_target_pinned", json!({ "vm_id": vm.id }));
    (StatusCode::OK, Json(json!({ "pinnedVmId": vm.id, "port": 2222 })))
}

#[derive(Deserialize)]
struct PinSshRequest {
    vm_id: Option<String>,
}

async fn get_ssh_pin(State(state): State<AppState>) -> impl IntoResponse {
    let pinned = match state.runtime {
        Some(ref rt) => rt.pinned_ssh_vm().await,
        None => None,
    };
    (StatusCode::OK, Json(json!({ "pinnedVmId": pinned, "port": 2222 })))
}

async fn pin_ssh_body(
    State(state): State<AppState>,
    Json(req): Json<PinSshRequest>,
) -> impl IntoResponse {
    match req.vm_id {
        Some(ref vm_id) if !vm_id.trim().is_empty() => {
            let vm = match state.store.get_vm(vm_id).await {
                Ok(Some(v)) => v,
                Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
            };
            if let Some(ref rt) = state.runtime {
                rt.pin_ssh_vm(&vm.id).await;
            }
            emit_event(&state, "ssh_target_pinned", json!({ "vm_id": vm.id }));
            (StatusCode::OK, Json(json!({ "pinnedVmId": vm.id, "port": 2222 })))
        }
        _ => {
            if let Some(ref rt) = state.runtime {
                rt.clear_pinned_ssh_vm().await;
            }
            (StatusCode::OK, Json(json!({ "pinnedVmId": Value::Null, "port": 2222 })))
        }
    }
}

async fn clear_ssh_pin(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(ref rt) = state.runtime {
        rt.clear_pinned_ssh_vm().await;
    }
    (StatusCode::OK, Json(json!({ "pinnedVmId": Value::Null, "port": 2222 })))
}

#[derive(Deserialize)]
struct RegisterCapabilityRequest {
    secret_name: String,
    real_token: String,
    #[serde(default)]
    allowed_hosts: Vec<String>,
    #[serde(default)]
    allowed_path_prefixes: Vec<String>,
}

async fn register_vm_capability(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RegisterCapabilityRequest>,
) -> impl IntoResponse {
    let vm = match state.store.get_vm(&id).await {
        Ok(Some(v)) => v,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "vm not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let cap_token = format!("cap_{}_{}", &vm.id, &Uuid::new_v4().simple().to_string()[..12]);
    let hosts = if req.allowed_hosts.is_empty() {
        CredentialProxy::default_github_hosts()
    } else {
        req.allowed_hosts.into_iter().collect()
    };
    state
        .cred_proxy
        .register_scoped(
            &cap_token,
            &vm.id,
            &req.secret_name,
            &req.real_token,
            hosts,
            req.allowed_path_prefixes,
        )
        .await;
    // Real token stays strictly in L1 memory; response returns only the ephemeral capability token.
    (
        StatusCode::CREATED,
        Json(json!({
            "vmId": vm.id,
            "secretName": req.secret_name,
            "capabilityToken": cap_token,
            "mode": "host_proxy"
        })),
    )
}

#[derive(Deserialize)]
struct AuthorizeCapabilityRequest {
    capability_token: String,
    target_host: String,
}

async fn authorize_capability(
    State(state): State<AppState>,
    Json(req): Json<AuthorizeCapabilityRequest>,
) -> impl IntoResponse {
    match state
        .cred_proxy
        .authorize(&req.capability_token, &req.target_host)
        .await
    {
        ProxyDecision::Allow { .. } => (
            StatusCode::OK,
            Json(json!({ "allowed": true, "targetHost": req.target_host })),
        ),
        ProxyDecision::ForbiddenHost(host) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "allowed": false, "error": format!("host not allow-listed: {host}") })),
        ),
        ProxyDecision::ForbiddenPath(path) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "allowed": false, "error": format!("path not allow-listed: {path}") })),
        ),
        ProxyDecision::Unauthorized => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "allowed": false, "error": "invalid or revoked capability token" })),
        ),
    }
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default = "default_logs_limit")]
    limit: i64,
}
fn default_logs_limit() -> i64 {
    50
}

async fn list_vm_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    match state.store.list_exec_logs(&id, q.limit).await {
        Ok(logs) => (StatusCode::OK, Json(json!({ "logs": logs }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Deserialize)]
struct LeaseRequest {
    ttl_seconds: i64,
}

async fn upsert_lease(
    State(state): State<AppState>,
    Path((id, task_id)): Path<(String, String)>,
    Json(req): Json<LeaseRequest>,
) -> impl IntoResponse {
    match state.store.upsert_activity_lease(&id, &task_id, req.ttl_seconds).await {
        Ok(expires) => (
            StatusCode::OK,
            Json(json!({ "vmId": id, "taskId": task_id, "expiresAt": expires.to_rfc3339() })),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn events_stream(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(val) => Some(Ok(Event::default().data(val.to_string()))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

async fn mcp_method_not_allowed() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

async fn mcp_handler(State(state): State<AppState>, Json(req): Json<JsonRpcRequest>) -> Json<Value> {
    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "serverInfo": { "name": "boxd", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "tools": {} }
            }
        })),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "project_warmup",
                        "description": "Trigger incremental project dependency warmup",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Registered project ID" }
                            },
                            "required": ["project_id"]
                        }
                    },
                    {
                        "name": "sandbox_acquire",
                        "description": "Acquire an isolated L2 MicroVM sandbox (auto-clones latest project warmup snapshot)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Project ID (default: default)" },
                                "branch": { "type": "string", "description": "Git branch label (default: main)" },
                                "name": { "type": "string", "description": "Optional unique VM name" },
                                "vcpus": { "type": "integer", "description": "Optional vCPU count (default: 4)" },
                                "mem_mib": { "type": "integer", "description": "Optional memory in MiB (default: 2048; use 4096 for full Rust tests)" },
                                "setup_cmd": { "type": "string", "description": "Optional idempotent shell command run immediately after boot (fails request if exit != 0)" }
                            }
                        }
                    },
                    {
                        "name": "sandbox_fork",
                        "description": "Fork 1-5 sandboxes via host CoW cold boot",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Source VM ID or name" },
                                "count": { "type": "integer", "minimum": 1, "maximum": 5, "description": "Number of forked VMs (default: 1)" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_exec",
                        "description": "Synchronous-first command execution (auto-resumes paused or stopped VM). Prefer sandbox_exec_async for builds/tests that may exceed 60-300s.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "cmd": { "type": "string", "description": "Shell command to execute inside /data/workspace" },
                                "is_build": { "type": "boolean", "description": "Acquire a build semaphore slot (default: false)" },
                                "async": { "type": "boolean", "description": "Compat alias for sandbox_exec_async (default: false)" },
                                "timeout_secs": { "type": "integer", "description": "Optional timeout; kills guest process group on expiry (exit 124)" },
                                "detach": { "type": "boolean", "description": "Detach stdio and return detachedPid immediately (default: false)" }
                            },
                            "required": ["vm_id", "cmd"]
                        }
                    },
                    {
                        "name": "sandbox_exec_async",
                        "description": "Preferred async runner for long builds/tests: starts a background task, auto-resumes paused/stopped VM, and returns taskId immediately",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "cmd": { "type": "string", "description": "Shell command to execute inside /data/workspace" },
                                "is_build": { "type": "boolean", "description": "Acquire a build semaphore slot (default: false)" },
                                "timeout_secs": { "type": "integer", "description": "Optional timeout; kills guest process group on expiry" }
                            },
                            "required": ["vm_id", "cmd"]
                        }
                    },
                    {
                        "name": "sandbox_task_status",
                        "description": "Query status, exit code, output, and truncation flags of an async sandbox task",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "task_id": { "type": "string", "description": "Task ID returned by sandbox_exec_async" }
                            },
                            "required": ["task_id"]
                        }
                    },
                    {
                        "name": "sandbox_task_cancel",
                        "description": "Cancel a running async task and kill its guest process group (SIGTERM -> SIGKILL)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "task_id": { "type": "string", "description": "Task ID to cancel" }
                            },
                            "required": ["task_id"]
                        }
                    },
                    {
                        "name": "sandbox_tasks_list",
                        "description": "List async exec tasks with optional vm_id and status filters",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Optional VM ID filter" },
                                "status": { "type": "string", "description": "Optional status filter (queued|running|succeeded|failed|timed_out|cancelled)" },
                                "limit": { "type": "integer", "description": "Max rows to return (default: 50, max: 200)" }
                            }
                        }
                    },
                    {
                        "name": "sandbox_task_purge",
                        "description": "Delete completed/terminal async task records (optionally scoped to one vm_id)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Optional VM ID to purge; omit to purge all completed tasks" }
                            }
                        }
                    },
                    {
                        "name": "sandbox_lease",
                        "description": "Create or renew an activity keepalive lease for a sandbox",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "task_id": { "type": "string", "description": "Lease identifier (default: mcp-default)" },
                                "ttl_seconds": { "type": "integer", "description": "TTL in seconds (default: 3600)" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_pin_ssh",
                        "description": "Pin the dynamic boxd-ssh TCP relay (port 2222) to a specific VM id, or clear pin when vm_id is omitted",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "VM ID or name to pin; omit or null to clear pin" }
                            }
                        }
                    },
                    {
                        "name": "sandbox_snapshot",
                        "description": "Create a named CoW disk snapshot",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "name": { "type": "string", "description": "Snapshot name (default: snap)" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_rollback",
                        "description": "Roll back a sandbox disk in place to a named or latest snapshot",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "snapshot_name": { "type": "string", "description": "Optional snapshot name (default: latest)" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_suspend",
                        "description": "Suspend a sandbox (creates same-VM zstd memory snapshot when under cap)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_resume",
                        "description": "Resume a paused or stopped sandbox",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "sandbox_delete",
                        "description": "Delete a sandbox (requires confirmation matching id or name; frees name for reuse)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "confirm": { "type": "string", "description": "Must match vm_id or VM name" }
                            },
                            "required": ["vm_id", "confirm"]
                        }
                    },
                    {
                        "name": "sandbox_read_file",
                        "description": "Read a file inside /data/ with offset/limit pagination and truncation metadata (no shell quoting needed)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "path": { "type": "string", "description": "Absolute path under /data/" },
                                "offset": { "type": "integer", "description": "Byte offset (default: 0)" },
                                "limit": { "type": "integer", "description": "Max bytes to return (default: 65536, max: 524288)" }
                            },
                            "required": ["vm_id", "path"]
                        }
                    },
                    {
                        "name": "sandbox_search",
                        "description": "Search text files under /data/ excluding .git/target/node_modules",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "pattern": { "type": "string", "description": "Pattern to search (grep -rnI)" },
                                "path": { "type": "string", "description": "Directory under /data/ (default: /data/workspace)" },
                                "max_results": { "type": "integer", "description": "Max matched lines (default: 100, max: 500)" }
                            },
                            "required": ["vm_id", "pattern"]
                        }
                    },
                    {
                        "name": "sandbox_apply_patch",
                        "description": "Replace exact text inside a file under /data/ safely via base64 JSON (zero shell escaping issues)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "path": { "type": "string", "description": "Absolute path under /data/" },
                                "target": { "type": "string", "description": "Exact existing text to replace" },
                                "replacement": { "type": "string", "description": "Replacement text" }
                            },
                            "required": ["vm_id", "path", "target", "replacement"]
                        }
                    },
                    {
                        "name": "project_fast_check",
                        "description": "Run declared lint/check command with build queue semaphore",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Registered project ID" },
                                "vm_id": { "type": "string", "description": "Target VM ID or name" }
                            },
                            "required": ["project_id", "vm_id"]
                        }
                    },
                    {
                        "name": "project_fast_test",
                        "description": "Run declared test command with build queue semaphore",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Registered project ID" },
                                "vm_id": { "type": "string", "description": "Target VM ID or name" }
                            },
                            "required": ["project_id", "vm_id"]
                        }
                    }
                ]
            }
        })),
        "tools/call" => {
            let tool = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = match tool {
                "sandbox_acquire" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("default").to_string();
                    let branch = args.get("branch").and_then(|v| v.as_str()).unwrap_or("main").to_string();
                    let vcpus = args.get("vcpus").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
                    let mem_mib = args.get("mem_mib").and_then(|v| v.as_u64()).unwrap_or(2048) as u32;
                    let setup_cmd = args.get("setup_cmd").and_then(|v| v.as_str()).map(String::from);
                    provision_vm_record(&state, &CreateVmRequest {
                        project_id,
                        name: args.get("name").and_then(|v| v.as_str()).map(String::from),
                        branch,
                        vcpus,
                        mem_mib,
                        setup_cmd,
                    }, None).await
                }
                "sandbox_fork" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                    fork_vm_impl(&state, vm_id, count).await
                }
                "sandbox_exec" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || cmd.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and cmd" })))
                    } else {
                        let is_build = args.get("is_build").and_then(|v| v.as_bool()).unwrap_or(false);
                        let is_async = args.get("async").and_then(|v| v.as_bool()).unwrap_or(false);
                        let timeout_secs = args.get("timeout_secs").and_then(|v| v.as_u64());
                        let detach = args.get("detach").and_then(|v| v.as_bool()).unwrap_or(false);
                        exec_vm_with_options(&state, vm_id, cmd, is_build, is_async, timeout_secs, detach).await
                    }
                }
                "sandbox_exec_async" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || cmd.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and cmd" })))
                    } else {
                        let is_build = args.get("is_build").and_then(|v| v.as_bool()).unwrap_or(false);
                        let timeout_secs = args.get("timeout_secs").and_then(|v| v.as_u64());
                        exec_vm_with_options(&state, vm_id, cmd, is_build, true, timeout_secs, false).await
                    }
                }
                "sandbox_read_file" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || path.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and path" })))
                    } else {
                        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(65536) as usize;
                        read_vm_file_impl(&state, vm_id, path, offset, limit).await
                    }
                }
                "sandbox_search" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || pattern.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and pattern" })))
                    } else {
                        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("/data/workspace");
                        let max_results = args.get("max_results").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
                        search_vm_files_impl(&state, vm_id, pattern, path, max_results).await
                    }
                }
                "sandbox_apply_patch" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let target = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
                    let replacement = args.get("replacement").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || path.is_empty() || target.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id, path, target" })))
                    } else {
                        patch_vm_file_impl(&state, vm_id, path, target, replacement).await
                    }
                }
                "sandbox_task_status" => {
                    let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                    get_task_impl(&state, task_id).await
                }
                "sandbox_task_cancel" => {
                    let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                    cancel_task_impl(&state, task_id).await
                }
                "sandbox_tasks_list" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str());
                    let status = args.get("status").and_then(|v| v.as_str());
                    let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                    match state.store.list_exec_tasks(vm_id, status, limit).await {
                        Ok(tasks) => Ok((StatusCode::OK, json!({ "tasks": tasks }))),
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                "sandbox_task_purge" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str());
                    match state.store.purge_exec_tasks(vm_id).await {
                        Ok(purged) => Ok((StatusCode::OK, json!({ "purged": purged, "vmId": vm_id }))),
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                "sandbox_pin_ssh" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
                    match vm_id {
                        Some(id_or_name) => match state.store.get_vm(id_or_name).await {
                            Ok(Some(vm)) => {
                                if let Some(ref rt) = state.runtime {
                                    rt.pin_ssh_vm(&vm.id).await;
                                }
                                Ok((StatusCode::OK, json!({ "pinnedVmId": vm.id, "port": 2222 })))
                            }
                            Ok(None) => Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
                            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                        },
                        None => {
                            if let Some(ref rt) = state.runtime {
                                rt.clear_pinned_ssh_vm().await;
                            }
                            Ok((StatusCode::OK, json!({ "pinnedVmId": Value::Null, "port": 2222 })))
                        }
                    }
                }
                "sandbox_lease" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("mcp-default");
                    let ttl_secs = args.get("ttl_seconds").and_then(|v| v.as_i64()).unwrap_or(3600);
                    match state.store.upsert_activity_lease(vm_id, task_id, ttl_secs).await {
                        Ok(expires) => {
                            let _ = state.store.touch_vm_active(vm_id).await;
                            Ok((StatusCode::OK, json!({ "vmId": vm_id, "taskId": task_id, "expiresAt": expires.to_rfc3339() })))
                        }
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                "sandbox_snapshot" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("snap");
                    snapshot_vm_impl(&state, vm_id, name).await
                }
                "sandbox_rollback" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let snap_name = args.get("snapshot_name").and_then(|v| v.as_str());
                    restore_vm_impl(&state, vm_id, snap_name).await
                }
                "sandbox_suspend" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    suspend_vm_impl(&state, vm_id).await
                }
                "sandbox_resume" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    resume_vm_impl(&state, vm_id).await
                }
                "sandbox_delete" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let confirm = args.get("confirm").and_then(|v| v.as_str()).unwrap_or("");
                    delete_vm_impl(&state, vm_id, confirm).await
                }
                "project_warmup" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
                    warmup_project_impl(&state, project_id).await
                }
                "project_fast_check" | "project_fast_test" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match state.store.get_project_toml(project_id).await {
                        Ok(Some(t)) => match ProjectSpec::from_toml_str(&t) {
                            Ok(spec) => {
                                let maybe_cmd = if tool == "project_fast_check" {
                                    spec.verify.lint_cmd
                                } else {
                                    spec.verify.test_cmd
                                };
                                match maybe_cmd {
                                    Some(cmd) => {
                                        let wd = if spec.project.workdir.trim().is_empty() {
                                            "/data/workspace"
                                        } else {
                                            spec.project.workdir.as_str()
                                        };
                                        let full_cmd = format!(
                                            "if [ -d '{wd}' ]; then cd '{wd}'; else echo 'workdir missing: {wd}' >&2; exit 2; fi; {cmd}"
                                        );
                                        exec_vm_impl(&state, vm_id, &full_cmd, true).await
                                    }
                                    None => Err((StatusCode::BAD_REQUEST, json!({ "error": format!("no verify command declared for {tool}") }))),
                                }
                            }
                            Err(e) => Err((StatusCode::BAD_REQUEST, json!({ "error": e.to_string() }))),
                        },
                        Ok(None) => Err((StatusCode::NOT_FOUND, json!({ "error": "project not found" }))),
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                other => {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("tool not wired yet: {other}") }
                    }));
                }
            };
            match res {
                Ok((_, payload)) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": [{ "type": "text", "text": payload.to_string() }] }
                })),
                Err((code, payload)) => Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code.as_u16() as i32, "message": payload.to_string() }
                })),
            }
        }
        other => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not implemented: {other}") }
        })),
    }
}

async fn ui_page() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width,initial-scale=1" />
  <title>boxd 控制台</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; max-width: 1120px; margin: 20px auto; padding: 0 16px; background: #0d1117; color: #e6edf3; }
    .row { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; }
    .bar { display: flex; flex-wrap: wrap; gap: 16px; padding: 12px 16px; background: #161b22; border-radius: 10px; border: 1px solid #30363d; margin-bottom: 14px; font-size: 13px; }
    .card { padding: 14px 16px; background: #161b22; border: 1px solid #30363d; border-radius: 10px; margin-bottom: 12px; }
    .badge { display: inline-block; padding: 2px 8px; border-radius: 99px; font-size: 12px; background: #21262d; border: 1px solid #30363d; }
    .running { background: #12261e; border-color: #238636; color: #3fb950; }
    .paused { background: #2b2111; border-color: #9e6a03; color: #d29922; }
    .stopped { background: #2d1b1b; border-color: #f85149; color: #ff7b72; }
    input, button { border-radius: 6px; padding: 6px 10px; font-size: 13px; }
    input { background: #0d1117; color: #e6edf3; border: 1px solid #30363d; }
    button { background: #21262d; color: #e6edf3; border: 1px solid #30363d; cursor: pointer; }
    button.primary { background: #238636; border-color: #2ea043; color: #fff; }
    button.danger { background: #da3633; border-color: #f85149; color: #fff; }
    table { width: 100%; border-collapse: collapse; font-size: 13px; }
    th, td { text-align: left; padding: 8px; border-bottom: 1px solid #21262d; }
    pre { background: #0d1117; border: 1px solid #21262d; padding: 10px; border-radius: 8px; overflow: auto; max-height: 260px; font-size: 12px; margin: 6px 0 0 0; }
    .muted { color: #8b949e; font-size: 12px; }
    .drawer { position: fixed; right: 0; top: 0; bottom: 0; width: 460px; max-width: 96vw; background: #161b22; border-left: 1px solid #30363d; padding: 16px; overflow-y: auto; display: none; z-index: 10; }
    .drawer.open { display: block; }
  </style>
</head>
<body>
  <h2>boxd 私有沙箱控制台</h2>
  <div class="bar">
    <span>运行时: <strong id="runtime">-</strong></span>
    <span>VM: <strong id="vmcounts">0/0/0</strong> <span class="muted">(运/暂/停)</span></span>
    <span>活跃进程: <strong id="active">0</strong></span>
    <span>TAP 池: <strong id="tappool">-</strong></span>
    <span>内存快照: <strong id="memsnap">0 MiB</strong></span>
    <span>编译槽位: <strong id="slots">-</strong></span>
    <span>存储: <strong id="storage">-</strong></span>
  </div>
  <div class="card row">
    <input id="token" type="password" placeholder="BOXD_API_TOKEN" style="width:240px" />
    <button class="primary" onclick="refreshAll()">连接并刷新</button>
    <input id="proj" placeholder="project_id" value="medivhc-nexus-next" style="width:155px" />
    <input id="vmname" placeholder="可选名称" style="width:120px" />
    <button class="primary" onclick="createVm()">+ 新建沙箱</button>
    <span id="conn" class="muted">未连接 SSE</span>
  </div>
  <div class="card">
    <div class="row" style="justify-content:space-between;margin-bottom:8px">
      <h4 style="margin:0">项目配方与预热</h4>
      <button onclick="loadProjects()">刷新项目</button>
    </div>
    <table>
      <thead><tr><th>项目 ID</th><th>仓库</th><th>最近指纹</th><th>操作</th></tr></thead>
      <tbody id="projects"><tr><td colspan="4" class="muted">连接后加载项目列表</td></tr></tbody>
    </table>
  </div>
  <div class="card">
    <h4 style="margin:0 0 8px 0">沙箱列表</h4>
    <table>
      <thead><tr><th>ID / 名称</th><th>项目</th><th>状态</th><th>冷却(s)</th><th>规格</th><th>操作</th></tr></thead>
      <tbody id="vms"><tr><td colspan="6" class="muted">输入 Token 后点击“连接并刷新”</td></tr></tbody>
    </table>
  </div>
  <div class="card">
    <h4 style="margin:0 0 8px 0">实时事件流 / 输出</h4>
    <pre id="out">等待连接...</pre>
  </div>
  <div id="drawer" class="drawer">
    <div class="row" style="justify-content:space-between;margin-bottom:10px">
      <strong id="drawer-title">沙箱 Exec 与日志</strong>
      <button onclick="closeDrawer()">关闭</button>
    </div>
    <div class="row" style="margin-bottom:8px">
      <input id="exec-cmd" placeholder="输入命令，例如 uname -a" style="flex:1" />
      <button class="primary" onclick="runExec()">执行</button>
    </div>
    <div class="muted">命令输出</div>
    <pre id="exec-out">-</pre>
    <div class="row" style="justify-content:space-between;margin-top:12px">
      <span class="muted">最近 Exec 日志</span>
      <button onclick="refreshDrawerLogs()">刷新日志</button>
    </div>
    <pre id="drawer-logs">-</pre>
  </div>
  <script>
    const out = document.getElementById('out');
    let es = null;
    let currentVmId = null;
    function hdr() {
      const tok = document.getElementById('token').value.trim();
      return { 'Authorization': `Bearer ${tok}`, 'Content-Type': 'application/json' };
    }
    async function loadStats() {
      const d = await (await fetch('/v1/stats')).json();
      document.getElementById('runtime').textContent = d.runtime_mode || '-';
      document.getElementById('vmcounts').textContent = `${d.vms.running}/${d.vms.paused}/${d.vms.stopped}`;
      document.getElementById('active').textContent = d.active_microvms ?? 0;
      document.getElementById('tappool').textContent = `${d.tap_pool_available ?? 0}/${d.tap_pool_capacity ?? 0}`;
      const mb = ((d.mem_snapshot_bytes ?? 0) / 1048576).toFixed(1);
      const maxGb = ((d.max_mem_snapshot_bytes ?? 0) / 1073741824).toFixed(0);
      document.getElementById('memsnap').textContent = `${mb} MiB / ${maxGb} GiB`;
      document.getElementById('slots').textContent = `${d.build_slots_available}/${d.build_slots_capacity}`;
      document.getElementById('storage').textContent = d.storage_backend;
    }
    async function loadProjects() {
      const res = await fetch('/v1/projects', { headers: hdr() });
      if (!res.ok) return;
      const data = await res.json();
      const tbody = document.getElementById('projects');
      if (!data.projects || !data.projects.length) {
        tbody.innerHTML = '<tr><td colspan="4" class="muted">暂无项目配方</td></tr>';
        return;
      }
      tbody.innerHTML = data.projects.map(p => `<tr>
        <td><strong>${p.id}</strong></td>
        <td class="muted">${p.repo_url}</td>
        <td class="muted">${p.last_fingerprint || '-'}</td>
        <td class="row">
          <button onclick="warmupProj('${p.id}')">触发预热</button>
          <button onclick="document.getElementById('proj').value='${p.id}'">填入新建</button>
        </td>
      </tr>`).join('');
    }
    async function warmupProj(id) {
      const r = await fetch(`/v1/projects/${id}/warmup`, { method: 'POST', headers: hdr(), body: '{}' });
      const d = await r.json();
      out.textContent = JSON.stringify(d, null, 2);
      if (d.operationId) {
        const poll = setInterval(async () => {
          const op = await (await fetch(`/v1/operations/${d.operationId}`, { headers: hdr() })).json();
          out.textContent = JSON.stringify(op, null, 2);
          if (op.status === 'succeeded' || op.status === 'failed') clearInterval(poll);
        }, 2000);
      }
    }
    async function refreshAll() {
      await loadStats();
      const res = await fetch('/v1/vms', { headers: hdr() });
      if (!res.ok) { out.textContent = `鉴权失败: HTTP ${res.status}`; return; }
      const data = await res.json();
      const tbody = document.getElementById('vms');
      if (!data.vms.length) {
        tbody.innerHTML = '<tr><td colspan="6" class="muted">暂无沙箱</td></tr>';
      } else {
        tbody.innerHTML = data.vms.map(item => {
          const v = item.vm;
          return `<tr>
            <td><strong>${v.name}</strong><div class="muted">${v.id}</div></td>
            <td>${v.project_id}</td>
            <td><span class="badge ${v.state}">${v.state}</span></td>
            <td>${item.remaining_cooldown_secs}</td>
            <td>${v.vcpus}C / ${v.mem_mib}M</td>
            <td class="row">
              <button onclick="vmAction('${v.id}','suspend')">休眠</button>
              <button onclick="vmAction('${v.id}','resume')">唤醒</button>
              <button onclick="vmAction('${v.id}','restore')">回滚</button>
              <button onclick="openDrawer('${v.id}','${v.name}')">Exec/日志</button>
              <button class="danger" onclick="delVm('${v.id}','${v.name}')">销毁</button>
            </td>
          </tr>`;
        }).join('');
      }
      await loadProjects();
      connectSse();
    }
    async function createVm() {
      const body = { project_id: document.getElementById('proj').value.trim() || 'demo' };
      const nm = document.getElementById('vmname').value.trim();
      if (nm) body.name = nm;
      const r = await fetch('/v1/vms', { method: 'POST', headers: hdr(), body: JSON.stringify(body) });
      out.textContent = JSON.stringify(await r.json(), null, 2);
      await refreshAll();
    }
    async function vmAction(id, act) {
      const r = await fetch(`/v1/vms/${id}/${act}`, { method: 'POST', headers: hdr(), body: '{}' });
      out.textContent = JSON.stringify(await r.json(), null, 2);
      await refreshAll();
    }
    function openDrawer(id, name) {
      currentVmId = id;
      document.getElementById('drawer-title').textContent = `${name} (${id})`;
      document.getElementById('drawer').classList.add('open');
      refreshDrawerLogs();
    }
    function closeDrawer() {
      document.getElementById('drawer').classList.remove('open');
      currentVmId = null;
    }
    async function runExec() {
      if (!currentVmId) return;
      const cmd = document.getElementById('exec-cmd').value.trim();
      if (!cmd) return;
      document.getElementById('exec-out').textContent = '执行中...';
      const r = await fetch(`/v1/vms/${currentVmId}/exec`, { method: 'POST', headers: hdr(), body: JSON.stringify({ cmd }) });
      const d = await r.json();
      document.getElementById('exec-out').textContent = JSON.stringify(d, null, 2);
      await refreshDrawerLogs();
    }
    async function refreshDrawerLogs() {
      if (!currentVmId) return;
      const r = await fetch(`/v1/vms/${currentVmId}/logs?limit=20`, { headers: hdr() });
      document.getElementById('drawer-logs').textContent = JSON.stringify(await r.json(), null, 2);
    }
    async function delVm(id, name) {
      if (!confirm(`确认销毁沙箱 ${name} (${id})？`)) return;
      const h = hdr(); h['X-Confirm-Delete'] = name;
      const r = await fetch(`/v1/vms/${id}`, { method: 'DELETE', headers: h });
      out.textContent = JSON.stringify(await r.json(), null, 2);
      await refreshAll();
    }
    function connectSse() {
      if (es) return;
      const tok = document.getElementById('token').value.trim();
      if (!tok) return;
      fetch('/v1/events/stream', { headers: { 'Authorization': `Bearer ${tok}` } }).then(async res => {
        if (!res.ok) return;
        document.getElementById('conn').textContent = 'SSE 已连接';
        const reader = res.body.getReader();
        const dec = new TextDecoder();
        while (true) {
          const { value, done } = await reader.read();
          if (done) break;
          const chunk = dec.decode(value);
          if (chunk.includes('data:')) {
            out.textContent = chunk + '\n' + out.textContent.slice(0, 4000);
            loadStats();
          }
        }
      });
      es = true;
    }
    loadStats();
  </script>
</body>
</html>"#,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxd_foundation::storage::LocalCopyMockBackend;

    async fn spawn_test_server() -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("boxd-api-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let storage = Arc::new(LocalCopyMockBackend::new(&dir));
        let policy = SchedulerPolicy::default();
        let build_sem = BuildSemaphore::new(2);
        let (events, _) = broadcast::channel(64);
        let app = build_router(AppState {
            store,
            storage,
            runtime: None,
            cred_proxy: CredentialProxy::new(),
            policy,
            build_sem,
            auth_token: "test-secret".into(),
            events,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), dir)
    }

    async fn raw_http(base: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let host_port = base.strip_prefix("http://").unwrap();
        let mut stream = tokio::net::TcpStream::connect(host_port).await.unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap();
        let code: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, resp_body.to_string())
    }

    #[tokio::test]
    async fn full_vm_lifecycle_auth_idempotency_and_mcp() {
        let (base, dir) = spawn_test_server().await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        // 1. Unauthorized rejected
        let (code, _) = raw_http(&base, "GET", "/v1/vms", &[], "").await;
        assert_eq!(code, 401);

        // 2. Stateless GET /mcp returns 405
        let (code, _) = raw_http(&base, "GET", "/mcp", &auth, "").await;
        assert_eq!(code, 405);

        // 3. Create VM with idempotency key + replay + conflict
        let idem = [
            ("Authorization", "Bearer test-secret"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "idem-1"),
        ];
        let body = r#"{"project_id":"demo","name":"box-a"}"#;
        let (code, out1) = raw_http(&base, "POST", "/v1/vms", &idem, body).await;
        assert_eq!(code, 202);
        let vm1: Value = serde_json::from_str(&out1).unwrap();
        let vm_id = vm1["vmId"].as_str().unwrap().to_string();

        let (code, out2) = raw_http(&base, "POST", "/v1/vms", &idem, body).await;
        assert_eq!(code, 202);
        let replay: Value = serde_json::from_str(&out2).unwrap();
        assert_eq!(replay["idempotentReplay"], true);
        assert_eq!(replay["vmId"], vm_id);

        let (code, _) = raw_http(&base, "POST", "/v1/vms", &idem, r#"{"project_id":"other"}"#).await;
        assert_eq!(code, 409);

        // 4. Snapshot + Fork + Restore + Delete confirmation
        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm_id}/snapshots"), &auth, r#"{"name":"s1"}"#).await;
        assert_eq!(code, 201);

        let (code, fork_out) = raw_http(&base, "POST", &format!("/v1/vms/{vm_id}/fork"), &auth, r#"{"count":2}"#).await;
        assert_eq!(code, 202);
        let fork_v: Value = serde_json::from_str(&fork_out).unwrap();
        assert_eq!(fork_v["forked"].as_array().unwrap().len(), 2);

        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/vms/{vm_id}"), &auth, "").await;
        assert_eq!(code, 409);

        let confirm_auth = [
            ("Authorization", "Bearer test-secret"),
            ("X-Confirm-Delete", "box-a"),
        ];
        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/vms/{vm_id}"), &confirm_auth, "").await;
        assert_eq!(code, 200);

        // 5. MCP tools/call works end-to-end
        let mcp_body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sandbox_acquire","arguments":{"project_id":"demo"}}}"#;
        let (code, mcp_out) = raw_http(&base, "POST", "/mcp", &auth, mcp_body).await;
        assert_eq!(code, 200);
        assert!(mcp_out.contains("vmId"));

        // 6. Phase 2 host credential proxy capability registration + allowlist + revocation on delete
        let mcp_val: Value = serde_json::from_str(&mcp_out).unwrap();
        let inner: Value = serde_json::from_str(mcp_val["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let vm2_id = inner["vmId"].as_str().unwrap();

        let (code, cap_out) = raw_http(
            &base,
            "POST",
            &format!("/v1/vms/{vm2_id}/capabilities"),
            &auth,
            r#"{"secret_name":"github_pat","real_token":"ghp_never_exposed"}"#,
        ).await;
        assert_eq!(code, 201);
        assert!(!cap_out.contains("ghp_never_exposed"));
        let cap_v: Value = serde_json::from_str(&cap_out).unwrap();
        let cap_tok = cap_v["capabilityToken"].as_str().unwrap();

        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/cred-proxy/authorize",
            &auth,
            &format!(r#"{{"capability_token":"{cap_tok}","target_host":"api.github.com:443"}}"#),
        ).await;
        assert_eq!(code, 200);

        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/cred-proxy/authorize",
            &auth,
            &format!(r#"{{"capability_token":"{cap_tok}","target_host":"evil.example.com"}}"#),
        ).await;
        assert_eq!(code, 403);

        let confirm_vm2 = [
            ("Authorization", "Bearer test-secret"),
            ("X-Confirm-Delete", vm2_id),
        ];
        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/vms/{vm2_id}"), &confirm_vm2, "").await;
        assert_eq!(code, 200);

        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/cred-proxy/authorize",
            &auth,
            &format!(r#"{{"capability_token":"{cap_tok}","target_host":"api.github.com"}}"#),
        ).await;
        assert_eq!(code, 401);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
