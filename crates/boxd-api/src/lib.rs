#![recursion_limit = "256"]

pub mod cache_routes;
pub mod cost_ttl_routes;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response, Sse, sse::Event},
    routing::{delete, get, post, put},
};
use boxd_domain::{
    project::ProjectSpec,
    scheduler::{BuildSemaphore, SchedulerPolicy},
    vm::{VmRecord, VmState},
};
use boxd_foundation::cred_proxy::{CredentialProxy, ProxyDecision};
use boxd_foundation::guest_client::GuestExecRequest;
use boxd_foundation::runtime::{FirecrackerManager, FirecrackerPaths};
use boxd_foundation::storage::{CoWBackend, SnapshotHandle, VolumeHandle};
use boxd_store::{
    ApiTokenRecord, BoxdStore, ExecTaskRecord, OperationRecord, SnapshotRecord, StoreError,
};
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
    pub cache_config: cache_routes::S3ProxyConfig,
    pub s3_backend: cache_routes::S3Client,
    pub cache_metrics: Arc<cache_routes::CacheProxyMetrics>,
}

pub fn build_router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/v1/images", get(list_images))
        .route("/v1/cache/stats", get(cache_routes::get_cache_stats))
        .route(
            "/v1/cache/namespaces",
            get(cache_routes::list_cache_namespaces).post(cache_routes::create_cache_namespace),
        )
        .route(
            "/v1/cache/namespaces/:id",
            delete(cache_routes::delete_cache_namespace),
        )
        .route("/v1/cache/evict", post(cache_routes::evict_cache))
        .route("/v1/cache/sync", post(cache_routes::sync_cache))
        .route("/v1/costs", get(cost_ttl_routes::get_costs))
        .route(
            "/v1/quotas",
            get(cost_ttl_routes::list_quotas).put(cost_ttl_routes::upsert_quota),
        )
        .route(
            "/v1/quotas/:scope_type/:scope_id",
            delete(cost_ttl_routes::delete_quota),
        )
        .route("/v1/vms/:id/ttl", put(cost_ttl_routes::set_vm_ttl))
        .route("/v1/admin/vms/ttl-sweep", post(cost_ttl_routes::admin_ttl_sweep))
        .route("/v1/tokens", get(list_api_tokens).post(create_api_token))
        .route("/v1/tokens/:id", delete(revoke_api_token))
        .route("/v1/projects", get(list_projects).post(upsert_project))
        .route("/v1/projects/:id/warmup", post(warmup_project))
        .route("/v1/projects/:id/counters", get(list_project_counters))
        .route(
            "/v1/projects/:id/counters/:name",
            get(get_project_counter)
                .put(set_project_counter)
                .delete(delete_project_counter),
        )
        .route(
            "/v1/projects/:id/counters/:name/next",
            post(next_project_counter),
        )
        .route("/v1/operations/:id", get(get_operation))
        .route("/v1/templates", get(list_repo_templates))
        .route("/v1/templates/warmup", post(warmup_repo_template))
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
        .route("/v1/tasks/:task_id/log", get(get_task_log))
        .route("/v1/tasks/:task_id/cancel", post(cancel_task))
        .route("/v1/vms/:id/ssh", get(get_vm_ssh))
        .route("/v1/vms/:id/ssh/pin", post(pin_vm_ssh))
        .route("/v1/ssh/pin", get(get_ssh_pin).post(pin_ssh_body).delete(clear_ssh_pin))
        .route("/v1/vms/:id/files", put(put_vm_file).get(get_vm_file))
        .route(
            "/v1/vms/:id/files/raw",
            put(put_vm_file_raw).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/v1/vms/:id/files/bundle",
            post(post_vm_file_bundle).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/v1/vms/:id/files/fetch", post(post_vm_file_fetch))
        .route(
            "/v1/vms/:id/files/chunk",
            put(put_vm_file_chunk).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/v1/vms/:id/files/uploads/:upload_id", get(get_vm_upload_status))
        .route("/v1/vms/:id/files/commit", post(commit_vm_file_chunks))
        .route("/v1/vms/:id/netcheck", get(vm_netcheck))
        .route("/v1/vms/:id/pause", post(pause_vm_api))
        .route("/v1/vms/:id/unpause", post(unpause_vm_api))
        .route("/v1/vms/:id/secrets", post(inject_vm_secret))
        .route("/v1/vms/:id/capabilities", post(register_vm_capability))
        .route("/v1/cred-proxy/authorize", post(authorize_capability))
        .route("/v1/vms/:id/logs", get(list_vm_logs))
        .route("/v1/vms/:id/events", get(list_vm_events))
        .route("/v1/vms/:id/activity-leases/:task_id", put(upsert_lease))
        .route("/v1/events/stream", get(events_stream))
        .route("/v1/admin/storage/orphans", get(list_storage_orphans))
        .route("/v1/admin/storage/gc", post(gc_storage_orphans))
        .route("/mcp", post(mcp_handler).get(mcp_method_not_allowed))
        .route_layer(middleware::from_fn_with_state(state.clone(), bearer_auth));

    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/stats", get(stats))
        .route("/ui", get(ui_page))
        .merge(protected)
        .layer(middleware::from_fn(request_correlation_log))
        .with_state(state)
}

/// Attaches/echoes `x-request-id` and emits structured correlation logs for slow/failing calls (Issue #5).
async fn request_correlation_log(req: Request, next: Next) -> Response {
    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("req-{}", &Uuid::new_v4().simple().to_string()[..12]));
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let t0 = std::time::Instant::now();
    let mut resp = next.run(req).await;
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let status = resp.status();
    if let Ok(hv) = req_id.parse() {
        resp.headers_mut().insert("x-request-id", hv);
    }
    if status.is_server_error() || elapsed_ms >= 2000 {
        tracing::warn!(%req_id, %method, %path, status = status.as_u16(), elapsed_ms, "slow or failed HTTP request");
    } else if path.ends_with("/exec") {
        tracing::info!(%req_id, %method, %path, status = status.as_u16(), elapsed_ms, "exec request completed");
    }
    resp
}

#[derive(Debug, Clone)]
pub enum AuthPrincipal {
    Admin,
    Scoped(ApiTokenRecord),
}

impl AuthPrincipal {
    pub(crate) fn is_admin(&self) -> bool {
        matches!(self, Self::Admin)
    }

    pub(crate) fn has_scope(&self, scope: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Scoped(tok) => tok
                .scopes
                .iter()
                .any(|s| s == "*" || s.eq_ignore_ascii_case(scope)),
        }
    }

    pub(crate) fn bound_owner(&self) -> Option<&str> {
        match self {
            Self::Admin => None,
            Self::Scoped(tok) => tok.owner.as_deref(),
        }
    }

    pub(crate) fn bound_project(&self) -> Option<&str> {
        match self {
            Self::Admin => None,
            Self::Scoped(tok) => tok.project_id.as_deref(),
        }
    }

    fn vm_allowed(&self, vm: &VmRecord) -> bool {
        match self {
            Self::Admin => true,
            Self::Scoped(tok) => {
                if let Some(ref p) = tok.project_id {
                    if &vm.project_id != p {
                        return false;
                    }
                }
                if let Some(ref o) = tok.owner {
                    if vm.owner.as_deref() != Some(o.as_str()) {
                        return false;
                    }
                }
                if !tok.allowed_vm_ids.is_empty()
                    && !tok.allowed_vm_ids.iter().any(|x| x == &vm.id || x == &vm.name)
                {
                    return false;
                }
                true
            }
        }
    }
}

pub(crate) fn require_admin(principal: &AuthPrincipal) -> Result<(), (StatusCode, Value)> {
    if principal.is_admin() {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            json!({ "error": "admin master token required" }),
        ))
    }
}

pub(crate) fn check_project_access(
    principal: &AuthPrincipal,
    project_id: &str,
    scope: &str,
) -> Result<(), (StatusCode, Value)> {
    if !principal.has_scope(scope) {
        return Err((
            StatusCode::FORBIDDEN,
            json!({ "error": format!("token missing required scope: {scope}") }),
        ));
    }
    if let Some(bound) = principal.bound_project() {
        if bound != project_id {
            return Err((
                StatusCode::FORBIDDEN,
                json!({ "error": "token not allowed for this project", "projectId": project_id }),
            ));
        }
    }
    Ok(())
}

pub(crate) fn extract_owner_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-boxd-owner")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_override_owner(headers: &HeaderMap) -> bool {
    headers
        .get("x-override-owner")
        .and_then(|v| v.to_str().ok())
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

pub(crate) async fn check_vm_access(
    state: &AppState,
    principal: &AuthPrincipal,
    headers: &HeaderMap,
    vm_id_or_name: &str,
    scope: &str,
) -> Result<VmRecord, (StatusCode, Value)> {
    if !principal.has_scope(scope) {
        return Err((
            StatusCode::FORBIDDEN,
            json!({ "error": format!("token missing required scope: {scope}") }),
        ));
    }
    let vm = match state.store.get_vm(vm_id_or_name).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    if !principal.vm_allowed(&vm) {
        return Err((
            StatusCode::FORBIDDEN,
            json!({
                "error": "token not allowed to access this VM",
                "vmId": vm.id,
                "vmOwner": vm.owner,
                "projectId": vm.project_id
            }),
        ));
    }
    // Anti-collision guardrail for callers declaring X-Boxd-Owner (even with master token).
    if principal.is_admin() {
        if let Some(caller) = extract_owner_header(headers) {
            if let Some(ref vm_owner) = vm.owner {
                if !vm_owner.is_empty() && vm_owner != &caller && !extract_override_owner(headers) {
                    return Err((
                        StatusCode::CONFLICT,
                        json!({
                            "error": "vm owned by another session",
                            "vmId": vm.id,
                            "vmOwner": vm_owner,
                            "callerOwner": caller,
                            "hint": "pass X-Override-Owner: 1 to explicitly override"
                        }),
                    ));
                }
            }
        }
    }
    Ok(vm)
}

fn token_sha256_hex(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

async fn bearer_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = req.headers();
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));

    let Some(t) = token else {
        return Err(StatusCode::UNAUTHORIZED);
    };

    if constant_time_eq(t.as_bytes(), state.auth_token.as_bytes()) {
        req.extensions_mut().insert(AuthPrincipal::Admin);
        return Ok(next.run(req).await);
    }

    if t.starts_with("bxd_") {
        let hash = token_sha256_hex(t);
        if let Ok(Some(tok)) = state.store.find_active_api_token_by_hash(&hash).await {
            req.extensions_mut().insert(AuthPrincipal::Scoped(tok));
            return Ok(next.run(req).await);
        }
    }

    Err(StatusCode::UNAUTHORIZED)
}

// --- Scoped API Token management (Admin-only, v2.4) ---

#[derive(Deserialize)]
struct CreateApiTokenRequest {
    label: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    allowed_vm_ids: Vec<String>,
    #[serde(default = "default_scopes")]
    scopes: Vec<String>,
    #[serde(default)]
    ttl_secs: Option<i64>,
}

fn default_scopes() -> Vec<String> {
    vec!["*".into()]
}

async fn create_api_token(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<CreateApiTokenRequest>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    let label = req.label.trim();
    if label.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "label must not be empty" })));
    }
    let now = Utc::now();
    let expires_at = req
        .ttl_secs
        .filter(|&s| s > 0)
        .map(|s| now + chrono::Duration::seconds(s));
    let id = format!("tok-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let raw_token = format!("bxd_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let token_hash = token_sha256_hex(&raw_token);
    let rec = ApiTokenRecord {
        id: id.clone(),
        label: label.to_string(),
        owner: req.owner.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        project_id: req.project_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        allowed_vm_ids: req.allowed_vm_ids,
        scopes: if req.scopes.is_empty() { default_scopes() } else { req.scopes },
        expires_at,
        revoked_at: None,
        created_at: now,
    };
    if let Err(e) = state.store.insert_api_token(&rec, &token_hash).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
    }
    emit_event(&state, "api_token_created", json!({ "id": rec.id, "label": rec.label, "owner": rec.owner }));
    (
        StatusCode::CREATED,
        Json(json!({
            "id": rec.id,
            "token": raw_token,
            "label": rec.label,
            "owner": rec.owner,
            "project_id": rec.project_id,
            "allowed_vm_ids": rec.allowed_vm_ids,
            "scopes": rec.scopes,
            "expires_at": rec.expires_at,
            "created_at": rec.created_at,
            "warning": "Store this token securely; plaintext is returned only once."
        })),
    )
}

async fn list_api_tokens(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match state.store.list_api_tokens().await {
        Ok(tokens) => (StatusCode::OK, Json(json!({ "tokens": tokens }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn revoke_api_token(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match state.store.revoke_api_token(&id).await {
        Ok(true) => {
            emit_event(&state, "api_token_revoked", json!({ "id": id }));
            (StatusCode::OK, Json(json!({ "id": id, "revoked": true })))
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "active token not found" }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

// --- Atomic Project Counters (v2.4) ---

#[derive(Deserialize, Default)]
struct NextCounterRequest {
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    min_value: Option<i64>,
}

#[derive(Deserialize)]
struct SetCounterRequest {
    value: i64,
    #[serde(default)]
    force: bool,
}

async fn list_project_counters(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(err) = check_project_access(&principal, &id, "read") {
        return (err.0, Json(err.1));
    }
    match state.store.list_project_counters(&id).await {
        Ok(counters) => (StatusCode::OK, Json(json!({ "projectId": id, "counters": counters }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn get_project_counter(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((id, name)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Err(err) = check_project_access(&principal, &id, "read") {
        return (err.0, Json(err.1));
    }
    match state.store.get_project_counter(&id, &name).await {
        Ok(Some(c)) => (StatusCode::OK, Json(json!(c))),
        Ok(None) => (StatusCode::OK, Json(json!({ "project_id": id, "name": name, "value": 0 }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn next_project_counter_impl(
    state: &AppState,
    principal: &AuthPrincipal,
    project_id: &str,
    name: &str,
    prefix: Option<&str>,
    min_value: Option<i64>,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    check_project_access(principal, project_id, "write")?;
    if !is_safe_segment(project_id) || !is_safe_segment(name) {
        return Err((StatusCode::BAD_REQUEST, json!({ "error": "invalid project_id or counter name" })));
    }
    match state.store.next_project_counter(project_id, name, min_value).await {
        Ok(rec) => {
            let formatted = match prefix {
                Some(p) if !p.is_empty() => format!("{p}{}", rec.value),
                _ => rec.value.to_string(),
            };
            emit_event(
                state,
                "project_counter_allocated",
                json!({ "project_id": project_id, "name": name, "value": rec.value, "owner": principal.bound_owner() }),
            );
            Ok((
                StatusCode::OK,
                json!({
                    "projectId": rec.project_id,
                    "name": rec.name,
                    "value": rec.value,
                    "formatted": formatted,
                    "updatedAt": rec.updated_at.to_rfc3339(),
                }),
            ))
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    }
}

async fn next_project_counter(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((id, name)): Path<(String, String)>,
    body: Option<Json<NextCounterRequest>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    match next_project_counter_impl(&state, &principal, &id, &name, req.prefix.as_deref(), req.min_value).await {
        Ok((code, b)) | Err((code, b)) => (code, Json(b)),
    }
}

async fn set_project_counter(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((id, name)): Path<(String, String)>,
    Json(req): Json<SetCounterRequest>,
) -> impl IntoResponse {
    if req.force {
        if let Err(err) = require_admin(&principal) {
            return (err.0, Json(err.1));
        }
    } else if let Err(err) = check_project_access(&principal, &id, "write") {
        return (err.0, Json(err.1));
    }
    if req.value < 0 {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "value must be >= 0" })));
    }
    match state.store.set_project_counter(&id, &name, req.value, req.force).await {
        Ok(rec) => (StatusCode::OK, Json(json!(rec))),
        Err(StoreError::OperationConflict) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "refusing to lower counter without admin force=true" })),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn delete_project_counter(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Path((id, name)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match state.store.delete_project_counter(&id, &name).await {
        Ok(true) => (StatusCode::OK, Json(json!({ "projectId": id, "name": name, "deleted": true }))),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "counter not found" }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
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

pub(crate) fn emit_event(state: &AppState, kind: &str, data: Value) {
    // Persist per-VM timeline events whenever `data.vm_id` (or `data.vmId`) is present (v2.7).
    if let Some(vm_id) = data
        .get("vm_id")
        .or_else(|| data.get("vmId"))
        .and_then(|v| v.as_str())
    {
        let store = state.store.clone();
        let vid = vm_id.to_string();
        let k = kind.to_string();
        let meta = data.clone();
        tokio::spawn(async move {
            let _ = store.record_vm_event(&vid, &k, &k, &meta).await;
        });
    }
    let _ = state.events.send(json!({
        "kind": kind,
        "ts": Utc::now().to_rfc3339(),
        "data": data,
    }));
}

fn parse_sccache_stats(raw: &str) -> Option<Value> {
    let mut requests: Option<u64> = None;
    let mut hits: Option<u64> = None;
    let mut misses: Option<u64> = None;
    let mut errors: Option<u64> = None;
    for line in raw.lines() {
        let lower = line.trim().to_ascii_lowercase();
        let num = line
            .split_whitespace()
            .filter_map(|t| t.parse::<u64>().ok())
            .next();
        if lower.starts_with("compile requests") && !lower.contains("executed") {
            requests = num;
        } else if lower.starts_with("cache hits") && !lower.contains("rate") && !lower.contains('(') {
            hits = num;
        } else if lower.starts_with("cache misses") && !lower.contains('(') {
            misses = num;
        } else if lower.starts_with("cache errors") {
            errors = num;
        }
    }
    if requests.is_none() && hits.is_none() && misses.is_none() {
        return None;
    }
    let h = hits.unwrap_or(0);
    let m = misses.unwrap_or(0);
    let rate = if h + m > 0 {
        ((h as f64) * 10000.0 / ((h + m) as f64)).round() / 100.0
    } else {
        0.0
    };
    Some(json!({
        "compileRequests": requests.unwrap_or(h + m),
        "cacheHits": h,
        "cacheMisses": m,
        "cacheErrors": errors.unwrap_or(0),
        "hitRatePct": rate,
    }))
}

async fn probe_vm_sccache_stats(state: &AppState, vm_id: &str) -> Option<Value> {
    let rt = state.runtime.as_ref()?;
    let resp = rt
        .exec_with_options(
            vm_id,
            &GuestExecRequest {
                cmd: "command -v sccache >/dev/null 2>&1 && sccache --show-stats 2>/dev/null || true".into(),
                workdir: None,
                exec_id: None,
                timeout_secs: Some(5),
                detach: false,
            },
        )
        .await
        .ok()?;
    parse_sccache_stats(&resp.stdout)
}

const MAX_MEM_SNAPSHOT_BYTES: u64 = 15 * 1024 * 1024 * 1024; // 15 GiB hard cap (ADR-003)

fn configured_volume_size_gib() -> u32 {
    std::env::var("BOXD_VOLUME_SIZE_GIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 1 && n <= 64)
        .unwrap_or(4)
}

fn read_host_mem_total_mib() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

fn configured_max_running_mem_mib(has_runtime: bool) -> u64 {
    if let Some(v) = std::env::var("BOXD_MAX_RUNNING_MEM_MIB")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n >= 256)
    {
        return v;
    }
    if !has_runtime {
        return 65536;
    }
    // Leave ~1.75 GiB headroom on L1 host to prevent Firecracker OOM cascading kills.
    match read_host_mem_total_mib() {
        Some(total) => total.saturating_sub(1792).max(1024),
        None => 4096,
    }
}

fn configured_max_running_vms(has_runtime: bool) -> usize {
    if let Some(v) = std::env::var("BOXD_MAX_RUNNING_VMS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n >= 1)
    {
        return v;
    }
    if has_runtime { 4 } else { 64 }
}

/// Ensures host memory/VM count stays within safe budget before starting/resuming MicroVMs (v2.6).
/// Automatically suspends least-recently-active idle `Running` VMs (without active leases)
/// to reclaim memory; returns `503 Service Unavailable` if still over budget.
async fn ensure_memory_capacity(
    state: &AppState,
    needed_mib: u64,
    needed_vms: usize,
    exclude_vm_id: Option<&str>,
) -> Result<(), (StatusCode, Value)> {
    let has_rt = state.runtime.is_some();
    let max_mem = configured_max_running_mem_mib(has_rt);
    let max_vms = configured_max_running_vms(has_rt);
    let now = Utc::now();
    let vms = state
        .store
        .list_vms()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;

    let mut running: Vec<VmRecord> = vms
        .into_iter()
        .filter(|v| v.state == VmState::Running)
        .filter(|v| exclude_vm_id.map(|ex| ex != v.id.as_str()).unwrap_or(true))
        .collect();
    // Oldest activity first so eviction hits the stalest idle VM.
    running.sort_by_key(|v| v.last_active_at);

    let mut cur_mem: u64 = running.iter().map(|v| u64::from(v.mem_mib)).sum();
    let mut cur_vms: usize = running.len();

    if cur_mem + needed_mib <= max_mem && cur_vms + needed_vms <= max_vms {
        return Ok(());
    }

    let leases = state.store.active_lease_expiries(now).await.unwrap_or_default();
    let mut evicted: Vec<String> = Vec::new();
    for victim in running {
        if cur_mem + needed_mib <= max_mem && cur_vms + needed_vms <= max_vms {
            break;
        }
        // Never evict a VM protected by an unexpired activity lease.
        if leases.contains_key(&victim.id) {
            continue;
        }
        if suspend_vm_impl(state, &victim.id).await.is_ok() {
            cur_mem = cur_mem.saturating_sub(u64::from(victim.mem_mib));
            cur_vms = cur_vms.saturating_sub(1);
            evicted.push(victim.id.clone());
            emit_event(
                state,
                "vm_admission_evicted",
                json!({ "vm_id": victim.id, "freed_mib": victim.mem_mib }),
            );
        }
    }

    if cur_mem + needed_mib <= max_mem && cur_vms + needed_vms <= max_vms {
        return Ok(());
    }

    Err((
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "error": "insufficient_host_memory",
            "runningMemMib": cur_mem,
            "requestedMemMib": needed_mib,
            "maxRunningMemMib": max_mem,
            "runningVms": cur_vms,
            "requestedVms": needed_vms,
            "maxRunningVms": max_vms,
            "evictedVms": evicted,
            "hint": "Suspend or delete idle VMs, or request a smaller mem_mib (e.g. 2048)"
        }),
    ))
}

#[derive(Deserialize, Default)]
struct StorageGcRequest {
    #[serde(default = "default_true")]
    dry_run: bool,
}

fn default_true() -> bool {
    true
}

async fn scan_storage_orphans(state: &AppState) -> Result<(Vec<Value>, Vec<Value>, u64), String> {
    let data_root = std::env::var("BOXD_DATA_ROOT").unwrap_or_else(|_| "/var/lib/boxd/storage".into());
    let mem_snap_root = std::env::var("BOXD_MEM_SNAP_DIR")
        .unwrap_or_else(|_| format!("{data_root}/mem-snapshots"));
    let vms = state.store.list_vms().await.map_err(|e| e.to_string())?;
    let active_ids: std::collections::HashSet<String> = vms.into_iter().map(|v| v.id).collect();

    let mut orphan_vols = Vec::new();
    let mut orphan_snaps = Vec::new();
    let mut total_bytes: u64 = 0;

    let vol_dir = PathBuf::from(format!("{data_root}/volumes/vms"));
    if let Ok(mut rd) = tokio::fs::read_dir(&vol_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let fname = entry.file_name().to_string_lossy().to_string();
            let id_key = fname.strip_suffix(".img").unwrap_or(&fname);
            if !active_ids.contains(id_key) {
                let bytes = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
                total_bytes = total_bytes.saturating_add(bytes);
                orphan_vols.push(json!({
                    "name": fname,
                    "path": entry.path().to_string_lossy(),
                    "bytes": bytes,
                }));
            }
        }
    }

    let snap_dir = PathBuf::from(&mem_snap_root);
    if let Ok(mut rd) = tokio::fs::read_dir(&snap_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !active_ids.contains(&fname) {
                let mut bytes = 0u64;
                if let Ok(mut sub) = tokio::fs::read_dir(entry.path()).await {
                    while let Ok(Some(f)) = sub.next_entry().await {
                        bytes = bytes.saturating_add(f.metadata().await.map(|m| m.len()).unwrap_or(0));
                    }
                }
                total_bytes = total_bytes.saturating_add(bytes);
                orphan_snaps.push(json!({
                    "name": fname,
                    "path": entry.path().to_string_lossy(),
                    "bytes": bytes,
                }));
            }
        }
    }

    Ok((orphan_vols, orphan_snaps, total_bytes))
}

async fn list_storage_orphans(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match scan_storage_orphans(&state).await {
        Ok((vols, snaps, total_bytes)) => (
            StatusCode::OK,
            Json(json!({
                "orphanVolumes": vols,
                "orphanMemSnapshots": snaps,
                "totalOrphanBytes": total_bytes,
            })),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))),
    }
}

async fn gc_storage_orphans(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Option<Json<StorageGcRequest>>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let (vols, snaps, total_bytes) = match scan_storage_orphans(&state).await {
        Ok(t) => t,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))),
    };
    let mut removed = Vec::new();
    if !req.dry_run {
        for v in &vols {
            if let Some(p) = v["path"].as_str() {
                if tokio::fs::remove_file(p).await.is_ok() || tokio::fs::remove_dir_all(p).await.is_ok() {
                    removed.push(p.to_string());
                }
            }
        }
        for s in &snaps {
            if let Some(p) = s["path"].as_str() {
                if tokio::fs::remove_dir_all(p).await.is_ok() {
                    removed.push(p.to_string());
                }
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({
            "dryRun": req.dry_run,
            "orphanVolumes": vols,
            "orphanMemSnapshots": snaps,
            "totalOrphanBytes": total_bytes,
            "removed": removed,
        })),
    )
}

async fn list_images(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if !principal.has_scope("read") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "token missing read scope" })),
        );
    }
    let (images_dir, default_path, images) = match state.runtime {
        Some(ref rt) => (
            rt.paths().images_dir.clone(),
            rt.paths().rootfs_ext4.clone(),
            rt.list_images(),
        ),
        None => {
            let mut paths = FirecrackerPaths::default();
            if let Ok(v) = std::env::var("BOXD_ROOTFS_PATH") {
                if !v.trim().is_empty() {
                    paths.rootfs_ext4 = PathBuf::from(v.trim());
                }
            }
            paths.resolve_images_dir_from_env();
            let dir = paths.images_dir.clone();
            let def = paths.rootfs_ext4.clone();
            let mgr = FirecrackerManager::new(paths);
            (dir, def, mgr.list_images())
        }
    };
    let default_name = default_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.strip_suffix(".ext4").unwrap_or(s).to_string())
        .unwrap_or_else(|| "default".to_string());
    (
        StatusCode::OK,
        Json(json!({
            "defaultImage": default_name,
            "defaultImagePath": default_path.to_string_lossy(),
            "imagesDir": images_dir.to_string_lossy(),
            "images": images,
        })),
    )
}

async fn stats(State(state): State<AppState>) -> Json<Value> {
    let vms = state.store.list_vms().await.unwrap_or_default();
    let running = vms.iter().filter(|v| v.state == VmState::Running).count();
    let running_mem_mib: u64 = vms
        .iter()
        .filter(|v| v.state == VmState::Running)
        .map(|v| u64::from(v.mem_mib))
        .sum();
    let paused = vms.iter().filter(|v| v.state == VmState::Paused).count();
    let stopped = vms.iter().filter(|v| v.state == VmState::Stopped).count();
    let archived = vms.iter().filter(|v| v.state == VmState::Archived).count();
    let has_rt = state.runtime.is_some();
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
        "vms": { "total": vms.len(), "running": running, "paused": paused, "stopped": stopped, "archived": archived },
        "active_microvms": active_microvms,
        "projects": projects,
        "build_slots_available": state.build_sem.available(),
        "build_slots_capacity": state.build_sem.capacity(),
        "build_queue_depth": state.build_sem.queue_depth(),
        "build_avg_duration_ms": state.build_sem.avg_build_ms(),
        "estimated_wait_secs": state.build_sem.estimated_wait_secs(),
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
        "api_version": "2.7",
        "running_mem_mib": running_mem_mib,
        "max_running_mem_mib": configured_max_running_mem_mib(has_rt),
        "max_running_vms": configured_max_running_vms(has_rt),
        "pinned_ssh_vm": pinned_ssh_vm,
    }))
}

async fn pause_vm_api(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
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

pub(crate) fn is_safe_segment(s: &str) -> bool {
    !s.is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains("..")
}

#[derive(Deserialize)]
struct ChunkQuery {
    upload_id: String,
    index: usize,
}

async fn put_vm_file_chunk(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ChunkQuery>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !is_safe_segment(&id) || !is_safe_segment(&q.upload_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid id or upload_id" })));
    }
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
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
    #[serde(default)]
    dest_path: Option<String>,
    #[serde(default)]
    extract: bool,
}

async fn commit_vm_file_chunks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<CommitUploadRequest>,
) -> impl IntoResponse {
    if !is_safe_segment(&id) || !is_safe_segment(&req.upload_id) || !is_safe_segment(&req.dest_name) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid id, upload_id, or dest_name" })));
    }
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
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
    // Optionally push the committed file directly into the Guest `/data/workspace` (and unpack if `extract=true`).
    let mut guest_path_out: Option<String> = None;
    let mut extracted = false;
    if let Some(ref raw_dest) = req.dest_path {
        let dest = raw_dest.trim().trim_end_matches('/');
        let ok_prefix = if req.extract {
            dest == "/data/workspace" || dest.starts_with("/data/workspace/")
        } else {
            dest.starts_with("/data/workspace/")
        };
        if !ok_prefix || dest.contains("..") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "dest_path must stay strictly inside /data/workspace/ without '..'" })),
            );
        }
        let committed_bytes = match tokio::fs::read(&out_path).await {
            Ok(b) => b,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        };
        if req.extract {
            let tmp_tar = format!("/tmp/.boxd-commit-{}.tar.gz", &Uuid::new_v4().simple().to_string()[..10]);
            if let Err((c, b)) = write_bytes_into_vm(&state, &id, &tmp_tar, &committed_bytes).await {
                return (c, Json(b));
            }
            if state.runtime.is_some() {
                let esc_dest = dest.replace('\'', "'\\''");
                let cmd = format!(
                    "mkdir -p '{esc_dest}' && tar -xzf '{tmp_tar}' -C '{esc_dest}'; rc=$?; rm -f '{tmp_tar}'; exit $rc"
                );
                match exec_vm_impl(&state, &id, &cmd, false).await {
                    Ok((_, r)) if r["exitCode"].as_i64().unwrap_or(-1) == 0 => {}
                    Ok((_, r)) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "tar extraction failed", "detail": r }))),
                    Err((c, b)) => return (c, Json(b)),
                }
            }
            extracted = true;
            guest_path_out = Some(dest.to_string());
        } else {
            if let Err((c, b)) = write_bytes_into_vm(&state, &id, dest, &committed_bytes).await {
                return (c, Json(b));
            }
            guest_path_out = Some(dest.to_string());
        }
    }
    emit_event(&state, "file_upload_committed", json!({ "vm_id": id, "dest": req.dest_name, "bytes": total_bytes, "sha256": sha, "guest_path": guest_path_out, "extracted": extracted }));
    (StatusCode::OK, Json(json!({
        "vmId": id,
        "stagedPath": out_path.to_string_lossy(),
        "guestPath": guest_path_out,
        "extracted": extracted,
        "bytes": total_bytes,
        "sha256": sha
    })))
}

async fn get_vm_upload_status(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path((id, upload_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if !is_safe_segment(&id) || !is_safe_segment(&upload_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid id or upload_id" })));
    }
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    let dir = PathBuf::from(format!("/var/lib/boxd/uploads/{}/{upload_id}", vm.id));
    let mut parts: Vec<Value> = Vec::new();
    let mut total_bytes: u64 = 0;
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let fname = entry.file_name().to_string_lossy().to_string();
            if let Some(num_s) = fname.strip_suffix(".part") {
                if let Ok(index) = num_s.parse::<usize>() {
                    let bytes = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
                    total_bytes += bytes;
                    parts.push(json!({ "index": index, "bytes": bytes }));
                }
            }
        }
    }
    parts.sort_by_key(|v| v["index"].as_u64().unwrap_or(0));
    (
        StatusCode::OK,
        Json(json!({
            "vmId": vm.id,
            "uploadId": upload_id,
            "partsCount": parts.len(),
            "totalBytes": total_bytes,
            "parts": parts,
        })),
    )
}

#[derive(Deserialize)]
struct RawFileQuery {
    path: String,
}

#[derive(Deserialize)]
struct BundleQuery {
    #[serde(default = "default_bundle_dest")]
    dest: String,
}

fn default_bundle_dest() -> String {
    "/data/workspace".to_string()
}

#[derive(Deserialize)]
struct FetchFileRequest {
    url: String,
    path: String,
    #[serde(default)]
    sha256: Option<String>,
}

async fn write_bytes_into_vm(
    state: &AppState,
    vm_id: &str,
    dest_path: &str,
    bytes: &[u8],
) -> Result<(u64, String), (StatusCode, Value)> {
    let sha = hex::encode(Sha256::digest(bytes));
    let total = bytes.len() as u64;
    if state.runtime.is_none() {
        return Ok((total, sha));
    }
    let esc_path = dest_path.replace('\'', "'\\''");
    // Truncate/create parent directory first.
    let init_cmd = format!(
        "mkdir -p \"$(dirname '{esc_path}')\" && : > '{esc_path}'"
    );
    let (_, init_res) = exec_vm_impl(state, vm_id, &init_cmd, false).await?;
    if init_res["exitCode"].as_i64().unwrap_or(-1) != 0 {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, init_res));
    }
    // The 4 KiB-page Linux single-argument limit is 131072 bytes including NUL.
    // 64 KiB raw -> 131072 hex chars before command overhead, yielding E2BIG.
    // 32 KiB raw leaves ample headroom. Existing direct overwrite is non-atomic.
    for chunk in bytes.chunks(32 * 1024) {
        let h = hex::encode(chunk);
        let append_cmd = format!(
            "python3 -c \"import sys; open('{esc_path}','ab').write(bytes.fromhex('{h}'))\""
        );
        let (_, r) = exec_vm_impl(state, vm_id, &append_cmd, false).await?;
        if r["exitCode"].as_i64().unwrap_or(-1) != 0 {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, r));
        }
    }
    Ok((total, sha))
}

async fn put_vm_file_raw(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<RawFileQuery>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !q.path.starts_with("/data/workspace/") || q.path.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must stay strictly inside /data/workspace/ without '..'" })),
        );
    }
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match write_bytes_into_vm(&state, &vm.id, &q.path, &body).await {
        Ok((bytes, sha256)) => (
            StatusCode::OK,
            Json(json!({ "vmId": vm.id, "writtenPath": q.path, "bytes": bytes, "sha256": sha256 })),
        ),
        Err((c, b)) => (c, Json(b)),
    }
}

async fn post_vm_file_bundle(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<BundleQuery>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let dest = q.dest.trim_end_matches('/');
    if !(dest == "/data/workspace" || dest.starts_with("/data/workspace/")) || dest.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "dest must stay strictly inside /data/workspace without '..'" })),
        );
    }
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    let tmp_tar = format!("/tmp/.boxd-bundle-{}.tar.gz", &Uuid::new_v4().simple().to_string()[..10]);
    let (bytes, sha256) = match write_bytes_into_vm(&state, &vm.id, &tmp_tar, &body).await {
        Ok(pair) => pair,
        Err((c, b)) => return (c, Json(b)),
    };
    if state.runtime.is_some() {
        let esc_dest = dest.replace('\'', "'\\''");
        let cmd = format!(
            "mkdir -p '{esc_dest}' && tar -xzf '{tmp_tar}' -C '{esc_dest}'; rc=$?; rm -f '{tmp_tar}'; exit $rc"
        );
        match exec_vm_impl(&state, &vm.id, &cmd, false).await {
            Ok((_, r)) if r["exitCode"].as_i64().unwrap_or(-1) == 0 => {}
            Ok((_, r)) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "tar extraction failed", "detail": r }))),
            Err((c, b)) => return (c, Json(b)),
        }
    }
    (
        StatusCode::OK,
        Json(json!({ "vmId": vm.id, "dest": dest, "bytes": bytes, "sha256": sha256 })),
    )
}

async fn post_vm_file_fetch(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<FetchFileRequest>,
) -> impl IntoResponse {
    if !(req.url.starts_with("https://") || req.url.starts_with("http://")) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "url must start with https:// or http://" })),
        );
    }
    if !req.path.starts_with("/data/workspace/") || req.path.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must stay strictly inside /data/workspace/ without '..'" })),
        );
    }
    if let Some(ref exp) = req.sha256 {
        if exp.len() != 64 || !exp.bytes().all(|b| b.is_ascii_hexdigit()) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "sha256 must be 64 hex chars" })));
        }
    }
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    if state.runtime.is_none() {
        return (
            StatusCode::OK,
            Json(json!({ "vmId": vm.id, "url": req.url, "path": req.path, "mode": "mock" })),
        );
    }
    let esc_url = req.url.replace('\'', "'\\''");
    let esc_path = req.path.replace('\'', "'\\''");
    let verify_snip = match req.sha256 {
        Some(ref s) => format!(
            " && got=$(sha256sum '{esc_path}' | awk '{{print $1}}') && [ \"$got\" = \"{}\" ] || (rm -f '{esc_path}'; echo \"sha256 mismatch: $got\" >&2; exit 46)",
            s.to_ascii_lowercase()
        ),
        None => String::new(),
    };
    let cmd = format!(
        "mkdir -p \"$(dirname '{esc_path}')\" && curl -fsSL --retry 3 --connect-timeout 15 --max-time 300 -o '{esc_path}' '{esc_url}'{verify_snip} && stat -c %s '{esc_path}' && sha256sum '{esc_path}' | awk '{{print $1}}'"
    );
    match exec_vm_impl(&state, &vm.id, &cmd, false).await {
        Ok((_, r)) if r["exitCode"].as_i64().unwrap_or(-1) == 0 => {
            let lines: Vec<&str> = r["stdout"].as_str().unwrap_or("").lines().collect();
            let bytes: u64 = lines.first().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let sha = lines.get(1).map(|s| s.trim().to_string()).unwrap_or_default();
            (
                StatusCode::OK,
                Json(json!({ "vmId": vm.id, "path": req.path, "bytes": bytes, "sha256": sha })),
            )
        }
        Ok((_, r)) if r["exitCode"].as_i64() == Some(46) => {
            (StatusCode::CONFLICT, Json(json!({ "error": "sha256 mismatch", "detail": r })))
        }
        Ok((_, r)) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": "fetch failed", "detail": r }))),
        Err((c, b)) => (c, Json(b)),
    }
}

async fn vm_netcheck(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    if state.runtime.is_none() {
        return (
            StatusCode::OK,
            Json(json!({ "vmId": vm.id, "mode": "mock", "ok": true })),
        );
    }
    let cmd = r#"
python3 - <<'PY'
import json, os, shutil, socket, subprocess, time
def probe_http(url, timeout=6):
    t0 = time.time()
    p = subprocess.run(["curl", "-sS", "-o", "/dev/null", "-w", "%{http_code}", "--max-time", str(timeout), url], capture_output=True, text=True)
    return {"ok": p.returncode == 0 and p.stdout.strip().startswith(("2","3","4")), "httpCode": p.stdout.strip(), "ms": int((time.time()-t0)*1000), "err": p.stderr.strip()[:120]}
dns_ok = False; dns_ip = ""
try:
    dns_ip = socket.gethostbyname("mirrors.ustc.edu.cn"); dns_ok = True
except Exception as e:
    dns_ip = str(e)[:120]
swap_lines = [l for l in open("/proc/swaps").read().splitlines()[1:] if l.strip()] if os.path.exists("/proc/swaps") else []
du = shutil.disk_usage("/data") if os.path.isdir("/data") else None
print(json.dumps({
    "dns": {"ok": dns_ok, "host": "mirrors.ustc.edu.cn", "result": dns_ip},
    "ustcCrates": probe_http("https://mirrors.ustc.edu.cn/crates.io-index/config.json", 6),
    "rustfs": probe_http("http://172.16.0.1:9000/minio/health/live", 3),
    "github": probe_http("https://github.com/", 6),
    "cargoHome": os.environ.get("CARGO_HOME", ""),
    "swapActive": len(swap_lines) > 0,
    "dataFreeBytes": du.free if du else 0,
}))
PY
"#;
    match exec_vm_impl(&state, &vm.id, cmd, false).await {
        Ok((_, r)) if r["exitCode"].as_i64().unwrap_or(-1) == 0 => {
            let parsed: Value = serde_json::from_str(r["stdout"].as_str().unwrap_or("{}").trim())
                .unwrap_or_else(|_| json!({ "raw": r["stdout"] }));
            (StatusCode::OK, Json(json!({ "vmId": vm.id, "checks": parsed })))
        }
        Ok((_, r)) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": "netcheck failed", "detail": r }))),
        Err((c, b)) => (c, Json(b)),
    }
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let active_vms = match state.runtime {
        Some(ref rt) => rt.active_count().await,
        None => 0,
    };
    Json(json!({
        "status": "ok",
        "api_version": "2.7",
        "runtime_mode": if state.runtime.is_some() { "firecracker" } else { "mock" },
        "active_microvms": active_vms,
        "storage_backend": format!("{:?}", state.storage.kind()),
        "build_slots_available": state.build_sem.available(),
        "build_slots_capacity": state.build_sem.capacity(),
        "build_queue_depth": state.build_sem.queue_depth(),
        "build_avg_duration_ms": state.build_sem.avg_build_ms(),
        "estimated_wait_secs": state.build_sem.estimated_wait_secs(),
    }))
}

#[derive(Deserialize)]
struct UpsertProjectRequest {
    spec_toml: String,
}

async fn list_projects(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Result<Json<Value>, StatusCode> {
    let rows = state
        .store
        .list_projects()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let items: Vec<Value> = rows
        .into_iter()
        .filter(|(id, _, _)| principal.bound_project().map(|b| b == id).unwrap_or(true))
        .map(|(id, repo_url, fp)| json!({ "id": id, "repo_url": repo_url, "last_fingerprint": fp }))
        .collect();
    Ok(Json(json!({ "projects": items })))
}

async fn upsert_project(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<UpsertProjectRequest>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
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

#[derive(Deserialize)]
struct WarmupRepoTemplateRequest {
    repo: String,
    #[serde(default = "default_branch", alias = "ref")]
    git_ref: String,
    #[serde(default = "default_vcpus")]
    vcpus: u32,
    #[serde(default = "default_mem_mib")]
    mem_mib: u32,
}

async fn list_repo_templates(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if !principal.has_scope("read") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "token missing read scope" })));
    }
    match state.store.list_repo_templates().await {
        Ok(items) => (StatusCode::OK, Json(json!({ "templates": items }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn warmup_repo_template(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<WarmupRepoTemplateRequest>,
) -> impl IntoResponse {
    if !principal.has_scope("write") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "token missing write scope" })));
    }
    let repo = req.repo.trim().to_string();
    let git_ref = req.git_ref.trim().to_string();
    if !(repo.starts_with("https://") || repo.starts_with("http://") || repo.starts_with("git@")) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid repo URL" })));
    }
    if git_ref.is_empty() || git_ref.contains("..") {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid git ref" })));
    }
    let tpl_id = format!(
        "tpl-{}",
        &hex::encode(Sha256::digest(format!("{repo}@{git_ref}").as_bytes()))[..12]
    );
    let now = Utc::now();
    let rec = boxd_store::RepoTemplateRecord {
        id: tpl_id.clone(),
        repo_url: repo.clone(),
        git_ref: git_ref.clone(),
        resolved_commit: None,
        snapshot_path: String::new(),
        status: "building".into(),
        error: None,
        created_at: now,
        updated_at: now,
    };
    if let Err(e) = state.store.upsert_repo_template(&rec).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
    }

    let bg = state.clone();
    let bg_id = tpl_id.clone();
    let bg_repo = repo.clone();
    let bg_ref = git_ref.clone();
    tokio::spawn(async move {
        let work_vm = format!("tplwork-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let mut rec = rec;
        let res: Result<(String, PathBuf), String> = async {
            let vol = bg
                .storage
                .create_base_volume(&work_vm, configured_volume_size_gib())
                .await
                .map_err(|e| e.to_string())?;
            let mut resolved_commit = String::from("mock-commit");
            if let Some(ref rt) = bg.runtime {
                if let Err(e) = rt.start_vm(&work_vm, &vol.path, req.vcpus, req.mem_mib).await {
                    let _ = bg.storage.destroy(&vol).await;
                    return Err(e.to_string());
                }
                let esc_repo = bg_repo.replace('\'', "'\\''");
                let esc_ref = bg_ref.replace('\'', "'\\''");
                let cmd = format!(
                    "set -e; mkdir -p /data/workspace; rm -rf /data/workspace/.git; git clone --depth 1 --branch '{esc_ref}' '{esc_repo}' /data/workspace || (git init /data/workspace && cd /data/workspace && git remote add origin '{esc_repo}' && git fetch --depth 1 origin '{esc_ref}' && git checkout FETCH_HEAD); cd /data/workspace && git rev-parse HEAD && rm -f /data/.boxd-sccache.env && sync"
                );
                let out = rt.exec(&work_vm, &cmd).await;
                if let Ok(ref resp) = out {
                    if resp.exit_code == 0 {
                        resolved_commit = resp
                            .stdout
                            .lines()
                            .last()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let _ = rt.exec(&work_vm, "rm -f /data/.boxd-sccache.env && sync").await;
                        if let Some(client) = rt.client_for(&work_vm).await {
                            let _ = client.fsfreeze().await;
                        }
                    }
                }
                rt.stop_vm(&work_vm).await;
                match out {
                    Ok(resp) if resp.exit_code == 0 => {}
                    Ok(resp) => {
                        let _ = bg.storage.destroy(&vol).await;
                        return Err(format!("clone failed ({}): {}", resp.exit_code, resp.stderr));
                    }
                    Err(e) => {
                        let _ = bg.storage.destroy(&vol).await;
                        return Err(e.to_string());
                    }
                }
            }
            let snap = bg
                .storage
                .snapshot(&vol, &format!("{bg_id}-{}", Utc::now().timestamp()))
                .await
                .map_err(|e| e.to_string())?;
            let _ = bg.storage.destroy(&vol).await;
            Ok((resolved_commit, snap.path))
        }
        .await;

        match res {
            Ok((commit, path)) => {
                rec.status = "ready".into();
                rec.resolved_commit = Some(commit);
                rec.snapshot_path = path.to_string_lossy().to_string();
                rec.error = None;
            }
            Err(err) => {
                rec.status = "failed".into();
                rec.error = Some(err);
            }
        }
        rec.updated_at = Utc::now();
        let _ = bg.store.upsert_repo_template(&rec).await;
        emit_event(
            &bg,
            "repo_template_updated",
            json!({ "templateId": rec.id, "repo": rec.repo_url, "ref": rec.git_ref, "status": rec.status }),
        );
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "templateId": tpl_id,
            "repo": repo,
            "ref": git_ref,
            "status": "building"
        })),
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
                let rootfs = rt
                    .resolve_rootfs_path(spec.runtime.image.as_deref())
                    .map_err(|e| e.to_string())?;
                rt.start_vm_with_rootfs(
                    &w_id,
                    &vol.path,
                    spec.runtime.default_vcpus,
                    spec.runtime.default_mem_mib,
                    Some(&rootfs),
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
                // Strip ephemeral cache env, flush dirty guest page cache, and freeze `/data` before stopping & snapshotting
                // so newly warmed files are guaranteed present on disk inside the CoW snapshot without leaking credentials.
                let _ = rt.exec(&w_id, "rm -f /data/.boxd-sccache.env && sync").await;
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
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(err) = check_project_access(&principal, &id, "write") {
        return (err.0, Json(err.1));
    }
    match warmup_project_impl(&state, &id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize, Serialize)]
struct CreateVmRequest {
    project_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default = "default_vcpus")]
    vcpus: u32,
    #[serde(default = "default_mem_mib")]
    mem_mib: u32,
    #[serde(default)]
    setup_cmd: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default, alias = "ref")]
    git_ref: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    stopped_ttl_secs: Option<i64>,
    #[serde(default)]
    ttl_protected: Option<bool>,
    #[serde(default)]
    cache_namespace_rw: Option<bool>,
    #[serde(default)]
    allow_protected_write: Option<bool>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default)]
    token_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct ListVmsQuery {
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    label: Option<String>,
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

async fn list_vms(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListVmsQuery>,
) -> Result<Json<Value>, StatusCode> {
    if !principal.has_scope("read") {
        return Err(StatusCode::FORBIDDEN);
    }
    let vms = state
        .store
        .list_vms()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let filter_owner = q.owner.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let filter_label = q.label.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let now = Utc::now();
    let leases = state.store.active_lease_expiries(now).await.unwrap_or_default();
    let items: Vec<Value> = vms
        .into_iter()
        .filter(|vm| principal.vm_allowed(vm))
        .filter(|vm| {
            filter_owner
                .map(|o| vm.owner.as_deref() == Some(o))
                .unwrap_or(true)
        })
        .filter(|vm| match filter_label {
            None => true,
            Some(spec) => match spec.split_once('=') {
                Some((k, v)) => vm.labels.get(k.trim()).map(|x| x == v.trim()).unwrap_or(false),
                None => vm.labels.contains_key(spec),
            },
        })
        .map(|vm| {
            let cooldown = state.policy.remaining_cooldown_secs(vm.last_started_at, now);
            let lease_exp = leases.get(&vm.id).copied();
            let lease_expires_at = lease_exp.map(|dt| dt.to_rfc3339());
            let lease_expiring_soon = lease_exp
                .map(|dt| dt.signed_duration_since(now).num_seconds() <= 300)
                .unwrap_or(false);
            json!({
                "vmId": vm.id,
                "id": vm.id,
                "name": vm.name,
                "project_id": vm.project_id,
                "state": vm.state.as_str(),
                "owner": vm.owner,
                "labels": vm.labels,
                "created_by": vm.created_by,
                "token_id": vm.token_id,
                "lease_expires_at": lease_expires_at,
                "lease_expiring_soon": lease_expiring_soon,
                "vm": vm,
                "remaining_cooldown_secs": cooldown,
            })
        })
        .collect();
    Ok(Json(json!({ "vms": items })))
}

async fn get_vm(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(vm) => {
            let now = Utc::now();
            let lease_exp = state
                .store
                .active_lease_expiries(now)
                .await
                .ok()
                .and_then(|m| m.get(&vm.id).copied());
            let mut val = json!(vm);
            if let Some(obj) = val.as_object_mut() {
                obj.insert("lease_expires_at".into(), json!(lease_exp.map(|dt| dt.to_rfc3339())));
                obj.insert(
                    "lease_expiring_soon".into(),
                    json!(lease_exp.map(|dt| dt.signed_duration_since(now).num_seconds() <= 300).unwrap_or(false)),
                );
            }
            (StatusCode::OK, Json(val))
        }
        Err((c, b)) => (c, Json(b)),
    }
}

fn resolve_guest_sccache_proxy_endpoint(cfg: &cache_routes::S3ProxyConfig) -> String {
    if let Ok(v) = std::env::var("BOXD_SCCACHE_PROXY_ENDPOINT") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches('/').to_string();
        }
    }
    if !cfg.proxy_endpoint.is_empty() && !cfg.proxy_endpoint.starts_with("http://0.0.0.0:") {
        return cfg.proxy_endpoint.clone();
    }
    if let Some(ref bind) = cfg.proxy_bind {
        let trimmed = bind.trim();
        if let Some(port) = trimmed.strip_prefix("0.0.0.0:") {
            return format!("http://172.16.0.1:{port}");
        }
        if !trimmed.is_empty() {
            return format!("http://{trimmed}");
        }
    }
    "http://172.16.0.1:9002".to_string()
}

pub(crate) async fn write_guest_env_file_vsock(
    rt: &FirecrackerManager,
    vm_id: &str,
    dest_path: &str,
    content: &str,
) -> Result<(), String> {
    let secret_name = "boxd-sccache-env";
    rt.inject_secret(vm_id, secret_name, content)
        .await
        .map_err(|e| e.to_string())?;
    let esc_dest = dest_path.replace('\'', "'\\''");
    let cmd = format!(
        "umask 077 && mkdir -p \"$(dirname '{esc_dest}')\" && cp '/run/secrets/{secret_name}' '{esc_dest}' && chmod 0600 '{esc_dest}' && rm -f '/run/secrets/{secret_name}'"
    );
    let resp = rt.exec(vm_id, &cmd).await.map_err(|e| e.to_string())?;
    if resp.exit_code != 0 {
        return Err(format!(
            "guest env write failed (exit {}): {}",
            resp.exit_code,
            resp.stderr.trim()
        ));
    }
    Ok(())
}

async fn resolve_vm_image(
    state: &AppState,
    req_image: Option<&str>,
    project_id: &str,
) -> Option<String> {
    if let Some(img) = req_image.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(img.to_string());
    }
    if let Ok(Some(toml_str)) = state.store.get_project_toml(project_id).await {
        if let Ok(spec) = ProjectSpec::from_toml_str(&toml_str) {
            return spec
                .runtime
                .image
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }
    None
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

    if let Some(ttl) = req.stopped_ttl_secs {
        if ttl < 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({ "error": "stopped_ttl_secs must be >= 0" }),
            ));
        }
    }

    let branch = req
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string();
    let clean_owner = req
        .owner
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // #8 Multi-Image: resolve image (req.image -> project RuntimeSpec.image -> None) and validate BEFORE provisioning/inserting VM.
    let resolved_image = resolve_vm_image(state, req.image.as_deref(), &req.project_id).await;
    let resolved_rootfs: Option<PathBuf> = if let Some(ref rt) = state.runtime {
        let p = rt
            .resolve_rootfs_path(resolved_image.as_deref())
            .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;
        Some(p)
    } else {
        if let Some(ref img) = resolved_image {
            if img != "default" {
                boxd_foundation::firecracker::validate_image_filename(img)
                    .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;
            }
        }
        None
    };

    // #10 Quotas: enforce configured project/owner/token limits before provisioning.
    cost_ttl_routes::enforce_vm_quotas(
        state,
        &req.project_id,
        clean_owner.as_deref(),
        req.token_id.as_deref(),
        1,
        1,
        1,
    )
    .await?;

    let vm_id = format!("vm-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let name = req.name.clone().unwrap_or_else(|| vm_id.clone());

    // #9 Cache Namespace Hygiene: provision grant BEFORE booting so protected branches (main/master) reject 403 cleanly.
    let cache_grant = if req.cache_namespace_rw == Some(true) {
        let grant = cache_routes::create_cache_namespace_grant(
            &state.store,
            &state.cache_config,
            &req.project_id,
            &branch,
            true,
            req.allow_protected_write.unwrap_or(false),
            Some(vm_id.clone()),
            clean_owner.clone(),
            req.token_id.clone(),
            None,
            None,
        )
        .await?;
        Some(grant)
    } else {
        None
    };

    // Enforce host memory / VM count admission control (auto-evicts stale idle VMs first).
    if let Err(e) = ensure_memory_capacity(state, u64::from(req.mem_mib), 1, None).await {
        if let Some(ref grant) = cache_grant {
            let _ = state.store.revoke_cache_namespace(&grant.id).await;
        }
        return Err(e);
    }

    // Provision CoW volume: prefer matching ready `repo@ref` template (v2.7),
    // then latest project snapshot, else fresh sparse base volume.
    let mut matched_template_id: Option<String> = None;
    let mut clone_on_miss: Option<(String, String)> = None;
    let vol_res = if let Some(ref repo_url) = req.repo {
        let git_ref = req.git_ref.clone().unwrap_or_else(|| branch.clone());
        match state.store.get_repo_template(repo_url, &git_ref).await {
            Ok(Some(tpl)) if tpl.status == "ready" && std::path::Path::new(&tpl.snapshot_path).exists() => {
                matched_template_id = Some(tpl.id.clone());
                let sh = SnapshotHandle {
                    name: format!("tpl-{}", tpl.id),
                    path: PathBuf::from(tpl.snapshot_path),
                    kind: state.storage.kind(),
                };
                state.storage.clone_from_snapshot(&sh, &vm_id).await
            }
            _ => {
                clone_on_miss = Some((repo_url.clone(), git_ref));
                state
                    .storage
                    .create_base_volume(&vm_id, configured_volume_size_gib())
                    .await
            }
        }
    } else {
        match state.store.get_latest_snapshot(&req.project_id).await {
            Ok(Some(snap)) => {
                let sh = SnapshotHandle {
                    name: snap.name,
                    path: PathBuf::from(snap.handle_path),
                    kind: state.storage.kind(),
                };
                state.storage.clone_from_snapshot(&sh, &vm_id).await
            }
            _ => {
                state
                    .storage
                    .create_base_volume(&vm_id, configured_volume_size_gib())
                    .await
            }
        }
    };
    let vol_handle = match vol_res {
        Ok(vh) => vh,
        Err(e) => {
            if let Some(ref grant) = cache_grant {
                let _ = state.store.revoke_cache_namespace(&grant.id).await;
            }
            return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })));
        }
    };

    if let Some(ref rt) = state.runtime {
        if let Err(e) = rt
            .start_vm_with_rootfs(
                &vm_id,
                &vol_handle.path,
                req.vcpus,
                req.mem_mib,
                resolved_rootfs.as_deref(),
            )
            .await
        {
            let _ = state.storage.destroy(&vol_handle).await;
            if let Some(ref grant) = cache_grant {
                let _ = state.store.revoke_cache_namespace(&grant.id).await;
            }
            return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })));
        }
    }

    // Write /data/.boxd-sccache.env (0600) inside guest via AF_VSOCK without logging secrets in exec_logs.
    if let (Some(grant), Some(rt)) = (&cache_grant, &state.runtime) {
        let proxy_ep = resolve_guest_sccache_proxy_endpoint(&state.cache_config);
        let env_body = cache_routes::render_guest_sccache_env(
            &proxy_ep,
            &state.cache_config.bucket,
            grant,
        );
        if let Err(e) = write_guest_env_file_vsock(rt, &vm_id, "/data/.boxd-sccache.env", &env_body).await {
            rt.stop_vm(&vm_id).await;
            let _ = state.storage.destroy(&vol_handle).await;
            let _ = state.store.revoke_cache_namespace(&grant.id).await;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("failed to inject /data/.boxd-sccache.env: {e}") }),
            ));
        }
    }

    let now = Utc::now();
    let vm = VmRecord {
        id: vm_id.clone(),
        name: name.clone(),
        project_id: req.project_id.clone(),
        branch: branch.clone(),
        state: VmState::Running,
        fork_of: None,
        vcpus: req.vcpus,
        mem_mib: req.mem_mib,
        volume_path: Some(vol_handle.path.to_string_lossy().to_string()),
        image: resolved_image.clone(),
        owner: clean_owner,
        labels: req.labels.clone(),
        created_by: req.created_by.clone(),
        token_id: req.token_id.clone(),
        accumulated_runtime_secs: 0,
        stopped_ttl_secs: req.stopped_ttl_secs,
        archived_at: None,
        ttl_protected: req.ttl_protected.unwrap_or(false),
        last_active_at: now,
        last_started_at: now,
        created_at: now,
    };
    if let Err(e) = state.store.insert_vm(&vm).await {
        if let Some(ref rt) = state.runtime {
            rt.stop_vm(&vm_id).await;
        }
        let _ = state.storage.destroy(&vol_handle).await;
        if let Some(ref grant) = cache_grant {
            let _ = state.store.revoke_cache_namespace(&grant.id).await;
        }
        let code = match e {
            StoreError::NameConflict => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        return Err((code, json!({ "error": e.to_string() })));
    }
    // On `repo@ref` template miss, shallow-clone inside the fresh VM so caller still lands cleanly.
    if let Some((repo_url, git_ref)) = clone_on_miss {
        if let Some(ref rt) = state.runtime {
            let esc_repo = repo_url.replace('\'', "'\\''");
            let esc_ref = git_ref.replace('\'', "'\\''");
            let clone_cmd = format!(
                "mkdir -p /data/workspace && if [ ! -d /data/workspace/.git ]; then git clone --depth 1 --branch '{esc_ref}' '{esc_repo}' /data/workspace || (git init /data/workspace && cd /data/workspace && git remote add origin '{esc_repo}' && git fetch --depth 1 origin '{esc_ref}' && git checkout FETCH_HEAD); fi"
            );
            let _ = rt.exec(&vm_id, &clone_cmd).await;
        }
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
    emit_event(
        state,
        "vm_created",
        json!({
            "vm_id": vm_id,
            "name": name,
            "template_id": matched_template_id,
            "image": resolved_image,
            "cache_namespace_id": cache_grant.as_ref().map(|g| &g.id),
        }),
    );
    let cache_ns_json = cache_grant.as_ref().map(|g| {
        json!({
            "id": g.id,
            "prefix": g.prefix,
            "writable": g.writable,
            "bucket": state.cache_config.bucket,
            "proxy_endpoint": resolve_guest_sccache_proxy_endpoint(&state.cache_config),
        })
    });
    Ok((
        StatusCode::ACCEPTED,
        json!({
            "operationId": op_id,
            "vmId": vm_id,
            "state": "running",
            "volumePath": vm.volume_path,
            "image": resolved_image,
            "templateId": matched_template_id,
            "cacheNamespace": cache_ns_json,
            "setup": setup_result
        }),
    ))
}

async fn create_vm(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Json(mut req): Json<CreateVmRequest>,
) -> impl IntoResponse {
    if let Err(err) = check_project_access(&principal, &req.project_id, "write") {
        return (err.0, Json(err.1));
    }
    if req.allow_protected_write == Some(true) {
        if let Err(err) = require_admin(&principal) {
            return (err.0, Json(err.1));
        }
    }
    if let AuthPrincipal::Scoped(ref tok) = principal {
        if !tok.allowed_vm_ids.is_empty() {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "token pinned to specific VMs cannot create new VMs" })),
            );
        }
        if let Some(ref bound_owner) = tok.owner {
            if let Some(ref req_owner) = req.owner {
                if req_owner.trim() != bound_owner {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "token cannot create VM for another owner" })),
                    );
                }
            }
            req.owner = Some(bound_owner.clone());
        }
    }
    if req.owner.is_none() {
        req.owner = extract_owner_header(&headers);
    }
    match principal {
        AuthPrincipal::Admin => {
            req.created_by = Some("admin".into());
            req.token_id = None;
        }
        AuthPrincipal::Scoped(ref tok) => {
            req.created_by = Some(tok.label.clone());
            req.token_id = Some(tok.id.clone());
        }
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.list_snapshots(&vm.id).await {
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SnapshotRequest>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    if src.state == VmState::Archived || src.volume_path.is_none() {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "vm_archived",
                "vmId": src.id,
                "state": src.state.as_str(),
                "hint": "Archived VMs have had their disk volume reclaimed and cannot be forked."
            }),
        ));
    }
    cost_ttl_routes::enforce_vm_quotas(
        state,
        &src.project_id,
        src.owner.as_deref(),
        src.token_id.as_deref(),
        count as i64,
        count as i64,
        count as i64,
    )
    .await?;
    let src_rootfs: Option<PathBuf> = if let Some(ref rt) = state.runtime {
        Some(
            rt.resolve_rootfs_path(src.image.as_deref())
                .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?,
        )
    } else {
        None
    };
    ensure_memory_capacity(state, u64::from(src.mem_mib) * (count as u64), count, None).await?;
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
            image: src.image.clone(),
            owner: src.owner.clone(),
            labels: src.labels.clone(),
            created_by: src.created_by.clone(),
            token_id: src.token_id.clone(),
            accumulated_runtime_secs: 0,
            stopped_ttl_secs: None,
            archived_at: None,
            ttl_protected: false,
            last_active_at: now,
            last_started_at: now,
            created_at: now,
        };
        if let Some(ref rt) = state.runtime {
            if let Some(ref vp) = child_vol {
                if let Err(e) = rt
                    .start_vm_with_rootfs(
                        &vm_id,
                        std::path::Path::new(vp),
                        src.vcpus,
                        src.mem_mib,
                        src_rootfs.as_deref(),
                    )
                    .await
                {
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ForkRequest>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    if vm.state == VmState::Archived || vm.volume_path.is_none() {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "vm_archived",
                "vmId": vm.id,
                "state": vm.state.as_str(),
                "hint": "Archived VMs have had their disk volume reclaimed and cannot be restored."
            }),
        ));
    }
    let running_delta = if vm.state == VmState::Running { 0 } else { 1 };
    cost_ttl_routes::enforce_vm_quotas(
        state,
        &vm.project_id,
        vm.owner.as_deref(),
        vm.token_id.as_deref(),
        0,
        running_delta,
        0,
    )
    .await?;
    if vm.state != VmState::Running {
        ensure_memory_capacity(state, u64::from(vm.mem_mib), 1, Some(&vm.id)).await?;
    }
    let resolved_rootfs: Option<PathBuf> = if let Some(ref rt) = state.runtime {
        Some(
            rt.resolve_rootfs_path(vm.image.as_deref())
                .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?,
        )
    } else {
        None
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
        rt.start_vm_with_rootfs(
            &vm.id,
            std::path::Path::new(vp),
            vm.vcpus,
            vm.mem_mib,
            resolved_rootfs.as_deref(),
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    }
    let _ = state.store.update_vm_state(&vm.id, VmState::Running, true).await;
    emit_event(state, "vm_restored", json!({ "vm_id": vm.id }));
    Ok((StatusCode::ACCEPTED, json!({ "vmId": vm.id, "status": "restored" })))
}

async fn restore_vm(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<RestoreRequest>>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    if vm.state == VmState::Archived || vm.volume_path.is_none() {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "vm_archived",
                "vmId": vm.id,
                "hint": "archived VM volume was reclaimed and cannot be suspended"
            }),
        ));
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    if vm.state == VmState::Archived || vm.volume_path.is_none() {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "vm_archived",
                "vmId": vm.id,
                "state": vm.state.as_str(),
                "hint": "Archived VMs have had their disk volume reclaimed and cannot be resumed."
            }),
        ));
    }
    let running_delta = if vm.state == VmState::Running { 0 } else { 1 };
    cost_ttl_routes::enforce_vm_quotas(
        state,
        &vm.project_id,
        vm.owner.as_deref(),
        vm.token_id.as_deref(),
        0,
        running_delta,
        0,
    )
    .await?;
    ensure_memory_capacity(state, u64::from(vm.mem_mib), 1, Some(&vm.id)).await?;
    let mut mode = "cold_boot";
    let mut clock_synced = false;
    if let Some(ref rt) = state.runtime {
        let resolved_rootfs = rt
            .resolve_rootfs_path(vm.image.as_deref())
            .map_err(|e| (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })))?;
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
                        rt.start_vm_with_rootfs(
                            &vm.id,
                            std::path::Path::new(vp),
                            vm.vcpus,
                            vm.mem_mib,
                            Some(&resolved_rootfs),
                        )
                        .await
                        .map_err(|e2| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e2.to_string() })))?;
                    }
                }
            }
        } else if let Some(ref vp) = vm.volume_path {
            rt.start_vm_with_rootfs(
                &vm.id,
                std::path::Path::new(vp),
                vm.vcpus,
                vm.mem_mib,
                Some(&resolved_rootfs),
            )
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    let _ = state.store.revoke_cache_namespaces_for_vm(&vm.id).await;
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
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "delete").await {
        return (c, Json(b));
    }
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
    #[serde(default)]
    detach_on_timeout: bool,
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
    {
        let s = state.store.clone();
        let vid = vm.id.clone();
        tokio::spawn(async move {
            let _ = s.touch_vm_active(&vid).await;
        });
    }
    let guest_ip = match state.runtime {
        Some(ref rt) => rt.guest_ip_for(&vm.id).await,
        None => None,
    };
    Ok((vm, guest_ip))
}

async fn ensure_vm_running_for_exec(state: &AppState, vm: &VmRecord) -> Result<(), (StatusCode, Value)> {
    if vm.state == VmState::Archived || vm.volume_path.is_none() {
        return Err((
            StatusCode::CONFLICT,
            json!({
                "error": "vm_archived",
                "vmId": vm.id,
                "state": vm.state.as_str(),
                "hint": "Archived VMs have had their disk volume reclaimed and cannot be resumed or executed."
            }),
        ));
    }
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
    if (vm.state == VmState::Stopped || vm.state == VmState::Running) && vm.volume_path.is_some() {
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

// Recovery only for an acknowledged killed async command. The existing shell
// wrapper still performs normal-success output copy and cleanup.
async fn terminal_spool(
    rt: &FirecrackerManager, vm_id: &str, task_id: &str, mode: &str, identities: Option<&Value>,
) -> Option<Value> {
    fn quote(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }
    let mut cmd = format!("python3 -c {} {} {}", quote(include_str!("terminal_spool.py")), quote(mode), quote(task_id));
    if let Some(ids) = identities {
        cmd.push(' ');
        cmd.push_str(&quote(&ids.to_string()));
    }
    let response = tokio::time::timeout(Duration::from_secs(8), rt.exec_with_options(vm_id, &GuestExecRequest {
        cmd, workdir: None, exec_id: None, timeout_secs: Some(5), detach: false,
    })).await.ok()?.ok()?;
    if response.exit_code != 0 || response.timed_out { return None; }
    if mode == "clean" { return Some(Value::Null); }
    serde_json::from_str(&response.stdout).ok()
}

async fn exec_vm_impl(state: &AppState, id: &str, cmd: &str, is_build: bool) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    exec_vm_with_options_idem(state, id, cmd, is_build, false, None, false, false, None).await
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
    exec_vm_with_options_idem(state, id, cmd, is_build, is_async, timeout_secs, detach, false, None).await
}

#[allow(clippy::too_many_arguments)]
async fn exec_vm_with_options_idem(
    state: &AppState,
    id: &str,
    cmd: &str,
    is_build: bool,
    is_async: bool,
    timeout_secs: Option<u64>,
    detach: bool,
    detach_on_timeout: bool,
    idem_key: Option<String>,
) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let vm = match state.store.get_vm(id).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "vm not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    ensure_vm_running_for_exec(state, &vm).await?;
    {
        let s = state.store.clone();
        let vid = vm.id.clone();
        tokio::spawn(async move {
            let _ = s.touch_vm_active(&vid).await;
        });
    }

    let exec_id = format!("ex-{}", &Uuid::new_v4().simple().to_string()[..12]);
    let promote_sync_on_timeout = !is_async && detach_on_timeout && timeout_secs.is_some();

    if is_async || promote_sync_on_timeout {
        let req_hash = request_hash(&format!("async|{}|{is_build}|{timeout_secs:?}|{cmd}", vm.id));
        if is_async {
            if let Some(ref key) = idem_key {
                match state.store.find_idempotent_operation(key, &req_hash).await {
                    Ok(Some(existing)) => {
                        let cur_status = state
                            .store
                            .get_exec_task(&existing.resource_id)
                            .await
                            .ok()
                            .flatten()
                            .map(|t| t.status)
                            .unwrap_or_else(|| "queued".to_string());
                        return Ok((
                            StatusCode::ACCEPTED,
                            json!({
                                "taskId": existing.resource_id,
                                "vmId": vm.id,
                                "status": cur_status,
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
        }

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
            timing: None,
            sccache: None,
            created_at: now,
            updated_at: now,
        };
        state
            .store
            .insert_exec_task(&task_rec)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
        if let Some(key) = idem_key {
            let op = OperationRecord {
                id: format!("op-{}", Uuid::new_v4().simple()),
                idempotency_key: Some(key),
                request_hash: req_hash,
                resource_id: task_id.clone(),
                kind: "exec_async".into(),
                status: "queued".into(),
                result_json: None,
                created_at: now,
            };
            let _ = state.store.insert_operation(&op).await;
        }
        let queue_pos = if is_build { Some(state.build_sem.queue_depth() + 1) } else { None };
        let est_wait_secs = if is_build { Some(state.build_sem.estimated_wait_secs()) } else { None };
        emit_event(state, "task_queued", json!({ "task_id": task_id, "vm_id": vm.id, "exec_id": exec_id, "queue_position": queue_pos }));

        let (done_tx, done_rx) = if promote_sync_on_timeout {
            let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let bg_state = state.clone();
        let bg_task_id = task_id.clone();
        let bg_vm_id = vm.id.clone();
        let bg_exec_id = exec_id.clone();
        let bg_cmd = cmd.to_string();
        // When promoted on timeout, do NOT kill the inner guest command at `timeout_secs`!
        let guest_timeout = if promote_sync_on_timeout { None } else { timeout_secs };
        tokio::spawn(async move {
            let q_start = std::time::Instant::now();
            let _permit = if is_build {
                Some(bg_state.build_sem.acquire().await)
            } else {
                None
            };
            let queue_wait_ms = q_start.elapsed().as_millis() as u64;
            // Check if cancelled while waiting in build queue.
            if let Ok(Some(cur)) = bg_state.store.get_exec_task(&bg_task_id).await {
                if cur.status == "cancelled" {
                    return;
                }
            }
            let _ = bg_state.store.update_exec_task(&bg_task_id, "running", None, "", "", None).await;
            let _ = bg_state.store.touch_vm_active(&bg_vm_id).await;
            emit_event(&bg_state, "task_running", json!({ "task_id": bg_task_id, "vm_id": bg_vm_id, "queue_wait_ms": queue_wait_ms }));

            let run_start = std::time::Instant::now();
            let (status, exit_code, mut stdout, mut stderr, duration_ms) = if let Some(ref rt) = bg_state.runtime {
                // POSIX tee to /tmp/boxd-logs/<task_id>.{out,err} so GET /v1/tasks/:id/log?offset= works live while running.
                let wrapped = format!(
                    "_bd=/tmp/boxd-logs; mkdir -p \"$_bd\"; _bo=\"$_bd/{bg_task_id}.out\"; _be=\"$_bd/{bg_task_id}.err\"; : >\"$_bo\"; : >\"$_be\"; ( [ -f /data/.boxd-sccache.env ] && . /data/.boxd-sccache.env; {bg_cmd} ) >\"$_bo\" 2>\"$_be\"; _brc=$?; head -c 524288 \"$_bo\"; head -c 524288 \"$_be\" >&2; rm -f \"$_bo\" \"$_be\"; exit $_brc"
                );
                let req = GuestExecRequest {
                    cmd: wrapped,
                    workdir: None,
                    exec_id: Some(bg_exec_id.clone()),
                    timeout_secs: guest_timeout,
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
            // A transport error has no duration; the command might still be
            // running. Recover only acknowledged timeout or cancelled/signal exit.
            let cancelled_signal = exit_code == Some(-1)
                && matches!(bg_state.store.get_exec_task(&bg_task_id).await, Ok(Some(t)) if t.status == "cancelled");
            let mut captured_identities = None;
            if !detach && duration_ms.is_some()
                && (status == "timed_out" || cancelled_signal) {
                if let Some(ref rt) = bg_state.runtime {
                    if let Some(captured) = terminal_spool(rt, &bg_vm_id, &bg_task_id, "capture", None).await {
                        let out = captured["stdout"].as_str();
                        let err = captured["stderr"].as_str();
                        // Preserve the guest timeout diagnostic and any partial capture.
                        if let Some(o) = out { stdout.insert_str(0, o); }
                        if let Some(e) = err { stderr.insert_str(0, e); }
                        if out.is_some() && err.is_some() {
                            captured_identities = Some(json!({
                                "stdout_identity": captured["stdout_identity"],
                                "stderr_identity": captured["stderr_identity"],
                            }));
                        }
                    }
                    if captured_identities.is_none() {
                        stderr.push_str("\n[boxd] terminal spool capture incomplete; retained for recovery");
                    }
                }
            }
            let exec_ms = duration_ms.unwrap_or(run_start.elapsed().as_millis() as i64).max(0) as u64;
            if is_build {
                bg_state.build_sem.record_build_duration_ms(exec_ms);
            }
            let sccache = if is_build {
                probe_vm_sccache_stats(&bg_state, &bg_vm_id).await
            } else {
                None
            };

            // Preserve `cancelled` status if user cancelled while executing.
            let final_status = match bg_state.store.get_exec_task(&bg_task_id).await {
                Ok(Some(cur)) if cur.status == "cancelled" => "cancelled",
                _ => status,
            };
            let timing_val = json!({ "queueWaitMs": queue_wait_ms, "execMs": exec_ms });
            let persisted = bg_state
                .store
                .update_exec_task(&bg_task_id, final_status, exit_code, &stdout, &stderr, duration_ms)
                .await.is_ok();
            if persisted {
                if let (Some(rt), Some(ids)) = (bg_state.runtime.as_ref(), captured_identities.as_ref()) {
                    let _ = terminal_spool(rt, &bg_vm_id, &bg_task_id, "clean", Some(ids)).await;
                }
            }
            if is_build {
                let _ = bg_state
                    .store
                    .update_exec_task_stats(&bg_task_id, Some(&timing_val), sccache.as_ref())
                    .await;
            }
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
                json!({ "task_id": bg_task_id, "vm_id": bg_vm_id, "status": final_status, "exit_code": exit_code, "queue_wait_ms": queue_wait_ms, "exec_ms": exec_ms, "sccache": sccache }),
            );
            if let Some(tx) = done_tx {
                let _ = tx.send(json!({
                    "vmId": bg_vm_id,
                    "taskId": bg_task_id,
                    "execId": bg_exec_id,
                    "exitCode": exit_code.unwrap_or(-1),
                    "stdout": stdout,
                    "stderr": stderr,
                    "durationMs": exec_ms,
                    "timedOut": false,
                    "promotedToTask": false,
                    "timing": { "queueWaitMs": queue_wait_ms, "execMs": exec_ms },
                    "sccache": sccache,
                }));
            }
        });

        if let Some(rx) = done_rx {
            let wait = Duration::from_secs(timeout_secs.unwrap_or(60).max(1));
            match tokio::time::timeout(wait, rx).await {
                Ok(Ok(payload)) => return Ok((StatusCode::OK, payload)),
                _ => {
                    emit_event(
                        state,
                        "vm_promoted_to_task",
                        json!({ "vm_id": vm.id, "task_id": task_id, "timeout_secs": timeout_secs }),
                    );
                    return Ok((
                        StatusCode::ACCEPTED,
                        json!({
                            "taskId": task_id,
                            "vmId": vm.id,
                            "execId": exec_id,
                            "status": "running",
                            "promotedToTask": true,
                            "queuePosition": queue_pos,
                            "estimatedWaitSecs": est_wait_secs,
                            "hint": format!("Poll GET /v1/tasks/{task_id} or GET /v1/tasks/{task_id}/log?offset=0")
                        }),
                    ));
                }
            }
        }

        return Ok((
            StatusCode::ACCEPTED,
            json!({
                "taskId": task_id,
                "vmId": vm.id,
                "execId": exec_id,
                "status": "queued",
                "queuePosition": queue_pos,
                "estimatedWaitSecs": est_wait_secs
            }),
        ));
    }

    let q_start = std::time::Instant::now();
    let _permit = if is_build {
        Some(state.build_sem.acquire().await)
    } else {
        None
    };
    let queue_wait_ms = q_start.elapsed().as_millis() as u64;
    let (exit_code, stdout, stderr, duration_ms, timed_out, detached_pid) = if let Some(ref rt) = state.runtime {
        let wrapped_cmd = format!("[ -f /data/.boxd-sccache.env ] && . /data/.boxd-sccache.env; {cmd}");
        let req = GuestExecRequest {
            cmd: wrapped_cmd,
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
    if is_build {
        state.build_sem.record_build_duration_ms(duration_ms.max(0) as u64);
    }
    let sccache = if is_build {
        probe_vm_sccache_stats(state, &vm.id).await
    } else {
        None
    };
    let vm_id_owned = vm.id.clone();
    let req_state = state.clone();
    let bg_cmd = cmd.to_string();
    let bg_out = stdout.clone();
    let bg_err = stderr.clone();
    // Write exec_logs asynchronously so SQLite lock contention never stalls the HTTP response (Issue #5).
    tokio::spawn(async move {
        let log_id = req_state
            .store
            .record_exec_log(&vm_id_owned, &bg_cmd, exit_code, &bg_out, &bg_err, duration_ms)
            .await
            .unwrap_or(0);
        emit_event(
            &req_state,
            "vm_exec",
            json!({ "vm_id": vm_id_owned, "log_id": log_id, "exit_code": exit_code, "timed_out": timed_out, "cmd": bg_cmd }),
        );
    });
    let http_code = if timed_out { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::OK };
    Ok((
        http_code,
        json!({
            "vmId": vm.id,
            "execId": exec_id,
            "logId": 0,
            "exitCode": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "durationMs": duration_ms,
            "timedOut": timed_out,
            "detachedPid": detached_pid,
            "timing": { "queueWaitMs": queue_wait_ms, "execMs": duration_ms },
            "sccache": sccache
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Query(q): Query<TasksQuery>,
) -> impl IntoResponse {
    if !principal.has_scope("read") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "token missing read scope" })));
    }
    if let Some(ref vid) = q.vm_id {
        if let Err((c, b)) = check_vm_access(&state, &principal, &headers, vid, "read").await {
            return (c, Json(b));
        }
    }
    let allowed_set: Option<std::collections::HashSet<String>> = if principal.is_admin() {
        None
    } else {
        let vms = state.store.list_vms().await.unwrap_or_default();
        Some(vms.into_iter().filter(|v| principal.vm_allowed(v)).map(|v| v.id).collect())
    };
    match state
        .store
        .list_exec_tasks(q.vm_id.as_deref(), q.status.as_deref(), q.limit)
        .await
    {
        Ok(tasks) => {
            let filtered: Vec<_> = match allowed_set {
                None => tasks,
                Some(ref set) => tasks.into_iter().filter(|t| set.contains(&t.vm_id)).collect(),
            };
            (StatusCode::OK, Json(json!({ "tasks": filtered })))
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn purge_vm_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.purge_exec_tasks(Some(&vm.id)).await {
        Ok(deleted) => (StatusCode::OK, Json(json!({ "vmId": vm.id, "purged": deleted }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn purge_all_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
    match state.store.purge_exec_tasks(None).await {
        Ok(deleted) => (StatusCode::OK, Json(json!({ "purged": deleted }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn list_vm_tasks(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.list_vm_exec_tasks(&vm.id, q.limit).await {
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_exec_task(&task_id).await {
        Ok(Some(t)) => {
            if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &t.vm_id, "read").await {
                return (c, Json(b));
            }
        }
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "task not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
    match get_task_impl(&state, &task_id).await {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

#[derive(Deserialize)]
struct TaskLogQuery {
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_read_limit")]
    limit: usize,
    #[serde(default = "default_log_stream")]
    stream: String,
}

fn default_log_stream() -> String {
    "stdout".to_string()
}

async fn get_task_log(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Query(q): Query<TaskLogQuery>,
) -> impl IntoResponse {
    let task = match state.store.get_exec_task(&task_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "task not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &task.vm_id, "read").await {
        return (c, Json(b));
    }
    let lim = q.limit.clamp(1, 524_288);
    let is_stderr = q.stream.eq_ignore_ascii_case("stderr");
    let stream_name = if is_stderr { "stderr" } else { "stdout" };

    // While running with a real runtime, read live bytes directly from /tmp/boxd-logs/<task_id>.{out,err}.
    if task.status == "running" && state.runtime.is_some() {
        let ext = if is_stderr { "err" } else { "out" };
        let path = format!("/tmp/boxd-logs/{}.{}", task.id, ext);
        let cmd = format!(
            "python3 -c \"import json,os; p='{path}'; sz=os.path.getsize(p) if os.path.isfile(p) else 0; f=open(p,'rb') if sz else None; d=(f.seek({}), f.read({}))[1] if f else b''; print(json.dumps({{'totalBytes':sz,'content':d.decode('utf-8','replace')}}))\"",
            q.offset, lim
        );
        if let Ok((_, r)) = exec_vm_impl(&state, &task.vm_id, &cmd, false).await {
            if r["exitCode"].as_i64() == Some(0) {
                if let Ok(parsed) = serde_json::from_str::<Value>(r["stdout"].as_str().unwrap_or("{}").trim()) {
                    let total = parsed["totalBytes"].as_u64().unwrap_or(0) as usize;
                    let content = parsed["content"].as_str().unwrap_or("");
                    let next_offset = (q.offset + content.len()).min(total);
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "taskId": task.id,
                            "vmId": task.vm_id,
                            "status": task.status,
                            "stream": stream_name,
                            "live": true,
                            "offset": q.offset,
                            "nextOffset": next_offset,
                            "totalBytes": total,
                            "eof": false,
                            "content": content,
                        })),
                    );
                }
            }
        }
    }

    // Fallback / terminal state: serve byte slice from persisted SQLite task output.
    let buf = if is_stderr { task.stderr.as_bytes() } else { task.stdout.as_bytes() };
    let total = buf.len();
    let start = q.offset.min(total);
    let end = (start + lim).min(total);
    let content = String::from_utf8_lossy(&buf[start..end]).into_owned();
    (
        StatusCode::OK,
        Json(json!({
            "taskId": task.id,
            "vmId": task.vm_id,
            "status": task.status,
            "stream": stream_name,
            "live": false,
            "offset": start,
            "nextOffset": end,
            "totalBytes": total,
            "eof": end >= total && task.status != "running" && task.status != "queued",
            "content": content,
        })),
    )
}

async fn cancel_task_impl(state: &AppState, task_id: &str) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let task = match state.store.get_exec_task(task_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return Err((StatusCode::NOT_FOUND, json!({ "error": "task not found" }))),
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
    };
    // Keep the cancellation marker visible before killing the child; updating
    // only status avoids overwriting concurrently collected terminal stdout/stderr.
    let _ = state.store.mark_exec_task_cancelled(&task.id).await;
    let mut signalled = false;
    if let Some(ref rt) = state.runtime {
        signalled = rt.cancel_exec(&task.vm_id, &task.exec_id).await.unwrap_or(false);
    }
    emit_event(state, "task_cancelled", json!({ "task_id": task.id, "vm_id": task.vm_id, "signalled": signalled }));
    Ok((
        StatusCode::OK,
        json!({ "taskId": task.id, "vmId": task.vm_id, "status": "cancelled", "signalled": signalled }),
    ))
}

async fn cancel_task(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_exec_task(&task_id).await {
        Ok(Some(t)) => {
            if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &t.vm_id, "exec").await {
                return (c, Json(b));
            }
        }
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "task not found" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ReadFileQuery>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "read").await {
        return (c, Json(b));
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<PutFileRequest>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "write").await {
        return (c, Json(b));
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<InjectSecretRequest>,
) -> impl IntoResponse {
    // Phase 1: secrets go straight to guest tmpfs `/run/secrets` over vsock.
    // Never persisted to SQLite, never logged, never included in snapshots.
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ExecRequest>,
) -> impl IntoResponse {
    if let Err((c, b)) = check_vm_access(&state, &principal, &headers, &id, "exec").await {
        return (c, Json(b));
    }
    let idem_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    match exec_vm_with_options_idem(
        &state,
        &id,
        &req.cmd,
        req.is_build,
        req.is_async,
        req.timeout_secs,
        req.detach,
        req.detach_on_timeout,
        idem_key,
    )
    .await
    {
        Ok((code, body)) | Err((code, body)) => (code, Json(body)),
    }
}

async fn get_vm_ssh(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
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
    Extension(principal): Extension<AuthPrincipal>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<PinSshRequest>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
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

async fn clear_ssh_pin(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<RegisterCapabilityRequest>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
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
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.list_exec_logs(&vm.id, q.limit).await {
        Ok(logs) => (StatusCode::OK, Json(json!({ "logs": logs }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Deserialize)]
struct LeaseRequest {
    ttl_seconds: i64,
}

async fn list_vm_events(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "read").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.list_vm_events(&vm.id, q.limit).await {
        Ok(events) => (StatusCode::OK, Json(json!({ "vmId": vm.id, "events": events }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn upsert_lease(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Path((id, task_id)): Path<(String, String)>,
    Json(req): Json<LeaseRequest>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    match state.store.upsert_activity_lease(&vm.id, &task_id, req.ttl_seconds).await {
        Ok(expires) => {
            emit_event(
                &state,
                "vm_lease_updated",
                json!({ "vm_id": vm.id, "task_id": task_id, "expires_at": expires.to_rfc3339() }),
            );
            (
                StatusCode::OK,
                Json(json!({ "vmId": vm.id, "taskId": task_id, "expiresAt": expires.to_rfc3339() })),
            )
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

async fn events_stream(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
) -> Response {
    if !principal.is_admin() {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "admin master token required for event stream" }))).into_response();
    }
    let rx = state.events.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(val) => Some(Ok::<Event, Infallible>(Event::default().data(val.to_string()))),
        Err(_) => None,
    });
    Sse::new(stream)
        .keep_alive(
            axum::response::sse::KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        )
        .into_response()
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

async fn response_to_mcp_result(resp: Response) -> Result<(StatusCode, Value), (StatusCode, Value)> {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
    let val: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    if status.is_success() {
        Ok((status, val))
    } else {
        Err((status, val))
    }
}

async fn mcp_handler(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Json<Value> {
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
                                "setup_cmd": { "type": "string", "description": "Optional idempotent shell command run immediately after boot (fails request if exit != 0)" },
                                "owner": { "type": "string", "description": "Optional session/agent owner tag for multi-session isolation (defaults to X-Boxd-Owner or scoped token owner)" },
                                "labels": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional key/value string labels" },
                                "repo": { "type": "string", "description": "Optional git repo URL to clone from cached repo@ref template (or shallow-clone on miss)" },
                                "ref": { "type": "string", "description": "Optional git branch/tag/commit for repo template (default: main)" },
                                "image": { "type": "string", "description": "Optional rootfs image name (e.g. dev-full-v1 or android-build-v1; see GET /v1/images)" },
                                "stopped_ttl_secs": { "type": "integer", "description": "Optional per-VM stopped TTL in seconds (opt-in auto-archive when stopped > TTL)" },
                                "ttl_protected": { "type": "boolean", "description": "Protect VM from any TTL archive/reclaim sweeps (default: false)" },
                                "cache_namespace_rw": { "type": "boolean", "description": "Provision an isolated writable sccache S3 branch namespace and inject /data/.boxd-sccache.env (default: false; rejected on main/master unless allow_protected_write=true)" },
                                "allow_protected_write": { "type": "boolean", "description": "Admin-only override to allow writable cache namespace on protected branches (default: false)" }
                            }
                        }
                    },
                    {
                        "name": "sandbox_events",
                        "description": "Read persistent lifecycle event timeline for a VM (created, resumed, suspended, lease updates/warnings, OOM reconciliation, etc.)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "vm_id": { "type": "string", "description": "Target VM ID or name" },
                                "limit": { "type": "integer", "description": "Max events to return (default: 50)" }
                            },
                            "required": ["vm_id"]
                        }
                    },
                    {
                        "name": "project_counter_next",
                        "description": "Atomically allocate the next unique counter number for a project (e.g. R-numbers to avoid multi-session collisions)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Project ID (e.g. medivhc-nexus-next)" },
                                "name": { "type": "string", "description": "Counter name (e.g. R)" },
                                "prefix": { "type": "string", "description": "Optional display prefix (e.g. R -> R272)" },
                                "min_value": { "type": "integer", "description": "Optional floor to seed from current repo max" }
                            },
                            "required": ["project_id", "name"]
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
                                "timeout_secs": { "type": "integer", "description": "Optional timeout; kills guest process group on expiry (exit 124) unless detach_on_timeout=true" },
                                "detach": { "type": "boolean", "description": "Detach stdio and return detachedPid immediately (default: false)" },
                                "detach_on_timeout": { "type": "boolean", "description": "When true with timeout_secs, promote a running sync exec to a background taskId instead of killing it on timeout (returns promotedToTask=true)" }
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
                    },
                    {
                        "name": "sandbox_costs",
                        "description": "Query aggregated VM runtime, disk, memory snapshot, and sccache usage costs by project/owner/token",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Optional project_id filter" },
                                "owner": { "type": "string", "description": "Optional owner filter" },
                                "token_id": { "type": "string", "description": "Optional token_id filter" },
                                "include_deleted": { "type": "boolean", "description": "Include deleted/archived VMs in aggregation (default: false)" }
                            }
                        }
                    },
                    {
                        "name": "cache_namespace_grant",
                        "description": "Create/mint a scoped sccache S3 namespace grant for a project/branch (protected prefixes are RO unless admin allow_protected_write=true)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "project_id": { "type": "string", "description": "Project ID" },
                                "branch": { "type": "string", "description": "Git branch name" },
                                "writable": { "type": "boolean", "description": "Grant write access to canonical branch prefix (default: true)" },
                                "allow_protected_write": { "type": "boolean", "description": "Admin-only override to allow writing protected prefixes (default: false)" },
                                "vm_id": { "type": "string", "description": "Optional VM ID to bind grant to (revoked when VM is deleted)" },
                                "owner": { "type": "string", "description": "Optional owner tag" },
                                "fallback_prefixes": { "type": "array", "items": { "type": "string" }, "description": "Optional RO fallback prefixes on cache miss" },
                                "max_bytes": { "type": "integer", "description": "Optional per-namespace byte quota for LRU eviction" }
                            },
                            "required": ["project_id", "branch"]
                        }
                    },
                    {
                        "name": "cache_evict",
                        "description": "Trigger or dry-run LRU eviction on sccache S3 storage (admin-only; preserves protected objects unless include_protected=true)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "dry_run": { "type": "boolean", "description": "Preview eviction candidates without deleting (default: false)" },
                                "namespace_id": { "type": "string", "description": "Optional namespace ID to scope eviction" },
                                "max_bytes": { "type": "integer", "description": "Optional target byte cap override" },
                                "include_protected": { "type": "boolean", "description": "Include protected prefixes (default: false)" }
                            }
                        }
                    }
                ]
            }
        })),
        "tools/call" => {
            let tool = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = match tool {
                "project_counter_next" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let prefix = args.get("prefix").and_then(|v| v.as_str());
                    let min_value = args.get("min_value").and_then(|v| v.as_i64());
                    if project_id.is_empty() || name.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: project_id and name" })))
                    } else {
                        next_project_counter_impl(&state, &principal, project_id, name, prefix, min_value).await
                    }
                }
                "sandbox_acquire" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("default").to_string();
                    let branch = args.get("branch").and_then(|v| v.as_str()).unwrap_or("main").to_string();
                    let vcpus = args.get("vcpus").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
                    let mem_mib = args.get("mem_mib").and_then(|v| v.as_u64()).unwrap_or(2048) as u32;
                    let setup_cmd = args.get("setup_cmd").and_then(|v| v.as_str()).map(String::from);
                    let req_owner = args.get("owner").and_then(|v| v.as_str()).map(String::from);
                    let image = args.get("image").and_then(|v| v.as_str()).map(String::from);
                    let stopped_ttl_secs = args.get("stopped_ttl_secs").and_then(|v| v.as_i64());
                    let ttl_protected = args.get("ttl_protected").and_then(|v| v.as_bool());
                    let cache_namespace_rw = args.get("cache_namespace_rw").and_then(|v| v.as_bool());
                    let allow_protected_write = args.get("allow_protected_write").and_then(|v| v.as_bool());
                    let labels: BTreeMap<String, String> = args
                        .get("labels")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let mut owner_ok = check_project_access(&principal, &project_id, "write");
                    if owner_ok.is_ok() && allow_protected_write == Some(true) {
                        owner_ok = require_admin(&principal);
                    }
                    let mut final_owner = req_owner.clone();
                    if owner_ok.is_ok() {
                        if let AuthPrincipal::Scoped(ref tok) = principal {
                            if !tok.allowed_vm_ids.is_empty() {
                                owner_ok = Err((StatusCode::FORBIDDEN, json!({ "error": "token pinned to specific VMs cannot create new VMs" })));
                            } else if let Some(ref bound_owner) = tok.owner {
                                if let Some(ref ro) = req_owner {
                                    if ro.trim() != bound_owner {
                                        owner_ok = Err((StatusCode::FORBIDDEN, json!({ "error": "token cannot create VM for another owner" })));
                                    }
                                }
                                final_owner = Some(bound_owner.clone());
                            }
                        }
                    }
                    if final_owner.is_none() {
                        final_owner = extract_owner_header(&headers);
                    }
                    let (created_by, token_id) = match principal {
                        AuthPrincipal::Admin => (Some("admin".into()), None),
                        AuthPrincipal::Scoped(ref tok) => (Some(tok.label.clone()), Some(tok.id.clone())),
                    };
                    match owner_ok {
                        Err(e) => Err(e),
                        Ok(()) => provision_vm_record(&state, &CreateVmRequest {
                            project_id,
                            name: args.get("name").and_then(|v| v.as_str()).map(String::from),
                            branch: Some(branch),
                            vcpus,
                            mem_mib,
                            setup_cmd,
                            owner: final_owner,
                            labels,
                            repo: args.get("repo").and_then(|v| v.as_str()).map(String::from),
                            git_ref: args.get("ref").and_then(|v| v.as_str()).map(String::from),
                            image,
                            stopped_ttl_secs,
                            ttl_protected,
                            cache_namespace_rw,
                            allow_protected_write,
                            created_by,
                            token_id,
                        }, None).await,
                    }
                }
                "sandbox_events" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                    match check_vm_access(&state, &principal, &headers, vm_id, "read").await {
                        Err(e) => Err(e),
                        Ok(vm) => match state.store.list_vm_events(&vm.id, limit).await {
                            Ok(events) => Ok((StatusCode::OK, json!({ "vmId": vm.id, "events": events }))),
                            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                        },
                    }
                }
                "sandbox_fork" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
                            fork_vm_impl(&state, vm_id, count).await
                        }
                    }
                }
                "sandbox_exec" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || cmd.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and cmd" })))
                    } else {
                        match check_vm_access(&state, &principal, &headers, vm_id, "exec").await {
                            Err(e) => Err(e),
                            Ok(_) => {
                                let is_build = args.get("is_build").and_then(|v| v.as_bool()).unwrap_or(false);
                                let is_async = args.get("async").and_then(|v| v.as_bool()).unwrap_or(false);
                                let timeout_secs = args.get("timeout_secs").and_then(|v| v.as_u64());
                                let detach = args.get("detach").and_then(|v| v.as_bool()).unwrap_or(false);
                                let detach_on_timeout = args.get("detach_on_timeout").and_then(|v| v.as_bool()).unwrap_or(false);
                                exec_vm_with_options_idem(&state, vm_id, cmd, is_build, is_async, timeout_secs, detach, detach_on_timeout, None).await
                            }
                        }
                    }
                }
                "sandbox_exec_async" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || cmd.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and cmd" })))
                    } else {
                        match check_vm_access(&state, &principal, &headers, vm_id, "exec").await {
                            Err(e) => Err(e),
                            Ok(_) => {
                                let is_build = args.get("is_build").and_then(|v| v.as_bool()).unwrap_or(false);
                                let timeout_secs = args.get("timeout_secs").and_then(|v| v.as_u64());
                                exec_vm_with_options(&state, vm_id, cmd, is_build, true, timeout_secs, false).await
                            }
                        }
                    }
                }
                "sandbox_read_file" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || path.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and path" })))
                    } else {
                        match check_vm_access(&state, &principal, &headers, vm_id, "read").await {
                            Err(e) => Err(e),
                            Ok(_) => {
                                let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(65536) as usize;
                                read_vm_file_impl(&state, vm_id, path, offset, limit).await
                            }
                        }
                    }
                }
                "sandbox_search" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                    if vm_id.is_empty() || pattern.is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: vm_id and pattern" })))
                    } else {
                        match check_vm_access(&state, &principal, &headers, vm_id, "read").await {
                            Err(e) => Err(e),
                            Ok(_) => {
                                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("/data/workspace");
                                let max_results = args.get("max_results").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
                                search_vm_files_impl(&state, vm_id, pattern, path, max_results).await
                            }
                        }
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
                        match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                            Err(e) => Err(e),
                            Ok(_) => patch_vm_file_impl(&state, vm_id, path, target, replacement).await,
                        }
                    }
                }
                "sandbox_task_status" => {
                    let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                    match state.store.get_exec_task(task_id).await {
                        Ok(Some(t)) => match check_vm_access(&state, &principal, &headers, &t.vm_id, "read").await {
                            Err(e) => Err(e),
                            Ok(_) => get_task_impl(&state, task_id).await,
                        },
                        Ok(None) => Err((StatusCode::NOT_FOUND, json!({ "error": "task not found" }))),
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                "sandbox_task_cancel" => {
                    let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                    match state.store.get_exec_task(task_id).await {
                        Ok(Some(t)) => match check_vm_access(&state, &principal, &headers, &t.vm_id, "exec").await {
                            Err(e) => Err(e),
                            Ok(_) => cancel_task_impl(&state, task_id).await,
                        },
                        Ok(None) => Err((StatusCode::NOT_FOUND, json!({ "error": "task not found" }))),
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                    }
                }
                "sandbox_tasks_list" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str());
                    let status = args.get("status").and_then(|v| v.as_str());
                    let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                    if let Some(vid) = vm_id {
                        if let Err(e) = check_vm_access(&state, &principal, &headers, vid, "read").await {
                            Err(e)
                        } else {
                            match state.store.list_exec_tasks(Some(vid), status, limit).await {
                                Ok(tasks) => Ok((StatusCode::OK, json!({ "tasks": tasks }))),
                                Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                            }
                        }
                    } else if !principal.has_scope("read") {
                        Err((StatusCode::FORBIDDEN, json!({ "error": "token missing read scope" })))
                    } else {
                        let allowed_set: Option<std::collections::HashSet<String>> = if principal.is_admin() {
                            None
                        } else {
                            let vms = state.store.list_vms().await.unwrap_or_default();
                            Some(vms.into_iter().filter(|v| principal.vm_allowed(v)).map(|v| v.id).collect())
                        };
                        match state.store.list_exec_tasks(None, status, limit).await {
                            Ok(tasks) => {
                                let filtered: Vec<_> = match allowed_set {
                                    None => tasks,
                                    Some(ref set) => tasks.into_iter().filter(|t| set.contains(&t.vm_id)).collect(),
                                };
                                Ok((StatusCode::OK, json!({ "tasks": filtered })))
                            }
                            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                        }
                    }
                }
                "sandbox_task_purge" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str());
                    let auth_res = match vm_id {
                        Some(vid) => check_vm_access(&state, &principal, &headers, vid, "write").await.map(|v| Some(v.id)),
                        None => require_admin(&principal).map(|_| None),
                    };
                    match auth_res {
                        Err(e) => Err(e),
                        Ok(target_id) => match state.store.purge_exec_tasks(target_id.as_deref()).await {
                            Ok(purged) => Ok((StatusCode::OK, json!({ "purged": purged, "vmId": target_id }))),
                            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                        },
                    }
                }
                "sandbox_pin_ssh" => {
                    if let Err(e) = require_admin(&principal) {
                        Err(e)
                    } else {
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
                }
                "sandbox_lease" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(vm) => {
                            let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("mcp-default");
                            let ttl_secs = args.get("ttl_seconds").and_then(|v| v.as_i64()).unwrap_or(3600);
                            match state.store.upsert_activity_lease(&vm.id, task_id, ttl_secs).await {
                                Ok(expires) => {
                                    let _ = state.store.touch_vm_active(&vm.id).await;
                                    Ok((StatusCode::OK, json!({ "vmId": vm.id, "taskId": task_id, "expiresAt": expires.to_rfc3339() })))
                                }
                                Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))),
                            }
                        }
                    }
                }
                "sandbox_snapshot" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("snap");
                            snapshot_vm_impl(&state, vm_id, name).await
                        }
                    }
                }
                "sandbox_rollback" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let snap_name = args.get("snapshot_name").and_then(|v| v.as_str());
                            restore_vm_impl(&state, vm_id, snap_name).await
                        }
                    }
                }
                "sandbox_suspend" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(_) => suspend_vm_impl(&state, vm_id).await,
                    }
                }
                "sandbox_resume" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "write").await {
                        Err(e) => Err(e),
                        Ok(_) => resume_vm_impl(&state, vm_id).await,
                    }
                }
                "sandbox_delete" => {
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_vm_access(&state, &principal, &headers, vm_id, "delete").await {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let confirm = args.get("confirm").and_then(|v| v.as_str()).unwrap_or("");
                            delete_vm_impl(&state, vm_id, confirm).await
                        }
                    }
                }
                "project_warmup" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
                    match check_project_access(&principal, project_id, "write") {
                        Err(e) => Err(e),
                        Ok(()) => warmup_project_impl(&state, project_id).await,
                    }
                }
                "project_fast_check" | "project_fast_test" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("");
                    let vm_id = args.get("vm_id").and_then(|v| v.as_str()).unwrap_or("");
                    if let Err(e) = check_project_access(&principal, project_id, "exec") {
                        Err(e)
                    } else if let Err(e) = check_vm_access(&state, &principal, &headers, vm_id, "exec").await {
                        Err(e)
                    } else {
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
                }
                "sandbox_costs" => {
                    let q = cost_ttl_routes::CostsQuery {
                        project_id: args.get("project_id").and_then(|v| v.as_str()).map(String::from),
                        owner: args.get("owner").and_then(|v| v.as_str()).map(String::from),
                        token_id: args.get("token_id").and_then(|v| v.as_str()).map(String::from),
                        include_deleted: args.get("include_deleted").and_then(|v| v.as_bool()),
                    };
                    let resp = cost_ttl_routes::get_costs(
                        State(state.clone()),
                        Extension(principal.clone()),
                        Query(q),
                    )
                    .await
                    .into_response();
                    response_to_mcp_result(resp).await
                }
                "cache_namespace_grant" => {
                    let project_id = args.get("project_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let branch = args.get("branch").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if project_id.trim().is_empty() || branch.trim().is_empty() {
                        Err((StatusCode::BAD_REQUEST, json!({ "error": "missing required arguments: project_id and branch" })))
                    } else {
                        let fallback_prefixes: Option<Vec<String>> = args
                            .get("fallback_prefixes")
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let req = cache_routes::CreateCacheNamespaceRequest {
                            project_id,
                            branch,
                            writable: args.get("writable").and_then(|v| v.as_bool()).unwrap_or(true),
                            allow_protected_write: args.get("allow_protected_write").and_then(|v| v.as_bool()).unwrap_or(false),
                            vm_id: args.get("vm_id").and_then(|v| v.as_str()).map(String::from),
                            owner: args.get("owner").and_then(|v| v.as_str()).map(String::from),
                            fallback_prefixes,
                            max_bytes: args.get("max_bytes").and_then(|v| v.as_u64()),
                        };
                        let resp = cache_routes::create_cache_namespace(
                            State(state.clone()),
                            Extension(principal.clone()),
                            headers.clone(),
                            Json(req),
                        )
                        .await
                        .into_response();
                        response_to_mcp_result(resp).await
                    }
                }
                "cache_evict" => {
                    let req = cache_routes::EvictCacheRequest {
                        dry_run: args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
                        namespace_id: args.get("namespace_id").and_then(|v| v.as_str()).map(String::from),
                        max_bytes: args.get("max_bytes").and_then(|v| v.as_u64()),
                        include_protected: args.get("include_protected").and_then(|v| v.as_bool()).unwrap_or(false),
                    };
                    let resp = cache_routes::evict_cache(
                        State(state.clone()),
                        Extension(principal.clone()),
                        Some(Json(req)),
                    )
                    .await
                    .into_response();
                    response_to_mcp_result(resp).await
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
    .archived { background: #1f242c; border-color: #6e7681; color: #8b949e; }
    input, select, button { border-radius: 6px; padding: 6px 10px; font-size: 13px; }
    input, select { background: #0d1117; color: #e6edf3; border: 1px solid #30363d; }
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
    <select id="imgselect" title="Rootfs 镜像">
      <option value="">镜像: 默认</option>
    </select>
    <button class="primary" onclick="createVm()">+ 新建沙箱</button>
    <span id="conn" class="muted">未连接 SSE</span>
  </div>
  <div class="card">
    <div class="row" style="justify-content:space-between;margin-bottom:8px">
      <h4 style="margin:0">成本与配额概览</h4>
      <button onclick="loadCostsPanel()">刷新成本/配额</button>
    </div>
    <div id="costs-summary" class="muted" style="margin-bottom:8px">连接后加载成本统计与配额</div>
    <table>
      <thead><tr><th>项目</th><th>VM数 (运/暂/停/归)</th><th>运行时长(s)</th><th>实际磁盘(MiB)</th><th>内存快照(MiB)</th><th>缓存(MiB)</th><th>配额状态</th></tr></thead>
      <tbody id="costs-projects"><tr><td colspan="7" class="muted">-</td></tr></tbody>
    </table>
    <div id="quotas-list" class="muted" style="margin-top:8px">配额规则: -</div>
  </div>
  <div class="card">
    <div class="row" style="justify-content:space-between;margin-bottom:8px">
      <h4 style="margin:0">sccache 命名空间与 LRU 缓存</h4>
      <button onclick="loadCachePanel()">刷新缓存状态</button>
    </div>
    <div id="cache-summary" class="muted" style="margin-bottom:8px">连接后加载 sccache 统计与命名空间</div>
    <table>
      <thead><tr><th>ID</th><th>项目 / 分支</th><th>前缀</th><th>权限</th><th>上限</th><th>状态</th></tr></thead>
      <tbody id="cache-namespaces"><tr><td colspan="6" class="muted">-</td></tr></tbody>
    </table>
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
    async function loadImages() {
      const res = await fetch('/v1/images', { headers: hdr() });
      if (!res.ok) return;
      const data = await res.json();
      const sel = document.getElementById('imgselect');
      const cur = sel.value;
      let opts = `<option value="">镜像: 默认 (${data.defaultImage || 'default'})</option>`;
      for (const img of (data.images || [])) {
        const mb = ((img.actual_bytes || 0) / 1048576).toFixed(0);
        const tag = img.is_default ? ' [默认]' : '';
        opts += `<option value="${img.name}">${img.name} (${mb} MiB)${tag}</option>`;
      }
      sel.innerHTML = opts;
      if (cur) sel.value = cur;
    }
    async function loadCostsPanel() {
      const [cRes, qRes] = await Promise.all([
        fetch('/v1/costs', { headers: hdr() }),
        fetch('/v1/quotas', { headers: hdr() }),
      ]);
      if (cRes.ok) {
        const c = await cRes.json();
        const t = c.totals || {};
        const bs = t.by_state || {};
        const diskMb = ((t.disk_actual_bytes || 0) / 1048576).toFixed(1);
        const snapMb = ((t.mem_snapshot_bytes || 0) / 1048576).toFixed(1);
        const cacheMb = ((t.cache_bytes || 0) / 1048576).toFixed(2);
        document.getElementById('costs-summary').textContent =
          `总VM: ${t.vm_count ?? 0} (运${bs.running ?? 0}/暂${bs.paused ?? 0}/停${bs.stopped ?? 0}/归${bs.archived ?? 0}) | 运行时长: ${t.runtime_secs ?? 0}s (${(t.vcpu_hours ?? 0).toFixed(2)} vCPU·h) | 实际盘: ${diskMb} MiB | 内存快照: ${snapMb} MiB | 缓存: ${cacheMb} MiB (${t.cache_objects ?? 0} 对象)`;
        const tbody = document.getElementById('costs-projects');
        const rows = c.by_project || [];
        if (!rows.length) {
          tbody.innerHTML = '<tr><td colspan="7" class="muted">暂无项目成本数据</td></tr>';
        } else {
          tbody.innerHTML = rows.map(r => {
            const rbs = r.by_state || {};
            const qflag = (r.quota_exceeded && r.quota_exceeded.length) ? `超限: ${r.quota_exceeded.join(',')}` : (r.quota ? '正常' : '未设配额');
            return `<tr>
              <td><strong>${r.scope_id}</strong></td>
              <td>${r.vm_count} (${rbs.running ?? 0}/${rbs.paused ?? 0}/${rbs.stopped ?? 0}/${rbs.archived ?? 0})</td>
              <td>${r.runtime_secs}</td>
              <td>${((r.disk_actual_bytes || 0) / 1048576).toFixed(1)}</td>
              <td>${((r.mem_snapshot_bytes || 0) / 1048576).toFixed(1)}</td>
              <td>${((r.cache_bytes || 0) / 1048576).toFixed(2)}</td>
              <td>${qflag}</td>
            </tr>`;
          }).join('');
        }
      }
      if (qRes.ok) {
        const q = await qRes.json();
        const qs = q.quotas || [];
        document.getElementById('quotas-list').textContent = qs.length
          ? '配额规则: ' + qs.map(x => `${x.scope_type}:${x.scope_id}(vms=${x.max_vms ?? '-'},run=${x.max_running_vms ?? '-'},disk=${x.max_disk_bytes ?? '-'})`).join(' | ')
          : '配额规则: 暂无';
      }
    }
    async function loadCachePanel() {
      const [sRes, nRes] = await Promise.all([
        fetch('/v1/cache/stats', { headers: hdr() }),
        fetch('/v1/cache/namespaces', { headers: hdr() }),
      ]);
      if (sRes.ok) {
        const s = await sRes.json();
        const totMb = ((s.total_bytes || 0) / 1048576).toFixed(2);
        const maxGb = ((s.max_bytes || 0) / 1073741824).toFixed(1);
        const tgtGb = ((s.target_bytes || 0) / 1073741824).toFixed(1);
        const protMb = ((s.protected_bytes || 0) / 1048576).toFixed(2);
        const evictMb = ((s.evictable_bytes || 0) / 1048576).toFixed(2);
        const p = s.proxy || {};
        document.getElementById('cache-summary').textContent =
          `桶: ${s.bucket} | 代理: ${s.proxy_endpoint} | 已用: ${totMb} MiB / ${maxGb} GiB (目标 ${tgtGb} GiB, ${s.object_count ?? 0} 对象) | 只读保护: ${protMb} MiB | 可淘汰: ${evictMb} MiB | Hit/Miss/Put/Deny/Evict: ${p.hits ?? 0}/${p.misses ?? 0}/${p.puts ?? 0}/${p.denied ?? 0}/${p.evictions ?? 0}`;
      }
      if (nRes.ok) {
        const n = await nRes.json();
        const tbody = document.getElementById('cache-namespaces');
        const list = n.namespaces || [];
        if (!list.length) {
          tbody.innerHTML = '<tr><td colspan="6" class="muted">暂无可写缓存命名空间授权</td></tr>';
        } else {
          tbody.innerHTML = list.map(ns => `<tr>
            <td class="muted">${ns.id}</td>
            <td><strong>${ns.project_id}</strong> / ${ns.branch}</td>
            <td class="muted">${ns.prefix}</td>
            <td>${ns.writable ? 'RW' : 'RO'}${ns.allow_protected_write ? '+PROT' : ''}</td>
            <td>${ns.max_bytes ? (ns.max_bytes / 1048576).toFixed(1) + ' MiB' : '全局'}</td>
            <td>${ns.revoked_at ? '已吊销' : '活跃'}</td>
          </tr>`).join('');
        }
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
          const imgLabel = v.image ? `<div class="muted">${v.image}</div>` : '';
          return `<tr>
            <td><strong>${v.name}</strong><div class="muted">${v.id}</div>${imgLabel}</td>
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
      await Promise.all([loadProjects(), loadImages(), loadCostsPanel(), loadCachePanel()]);
      connectSse();
    }
    async function createVm() {
      const body = { project_id: document.getElementById('proj').value.trim() || 'demo' };
      const nm = document.getElementById('vmname').value.trim();
      if (nm) body.name = nm;
      const img = document.getElementById('imgselect').value.trim();
      if (img) body.image = img;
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
            cache_config: cache_routes::S3ProxyConfig::default(),
            s3_backend: cache_routes::S3Client::memory(),
            cache_metrics: Arc::new(cache_routes::CacheProxyMetrics::default()),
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

    #[tokio::test]
    async fn multi_session_ownership_scoped_tokens_and_counters() {
        let (base, dir) = spawn_test_server().await;
        let admin = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        // 1. Create two VMs with distinct owners via header & body
        let hdr_a = [
            ("Authorization", "Bearer test-secret"),
            ("Content-Type", "application/json"),
            ("X-Boxd-Owner", "sess-a"),
        ];
        let (code, out_a) = raw_http(&base, "POST", "/v1/vms", &hdr_a, r#"{"project_id":"demo","name":"vm-a","labels":{"task":"r271"}}"#).await;
        assert_eq!(code, 202);
        let vm_a = serde_json::from_str::<Value>(&out_a).unwrap()["vmId"].as_str().unwrap().to_string();

        let (code, out_b) = raw_http(&base, "POST", "/v1/vms", &admin, r#"{"project_id":"demo","name":"vm-b","owner":"sess-b"}"#).await;
        assert_eq!(code, 202);
        let vm_b = serde_json::from_str::<Value>(&out_b).unwrap()["vmId"].as_str().unwrap().to_string();

        // 2. Owner filter works
        let (code, list_a) = raw_http(&base, "GET", "/v1/vms?owner=sess-a", &admin, "").await;
        assert_eq!(code, 200);
        let arr_a = serde_json::from_str::<Value>(&list_a).unwrap()["vms"].as_array().unwrap().clone();
        assert_eq!(arr_a.len(), 1);
        assert_eq!(arr_a[0]["vmId"], vm_a);
        assert_eq!(arr_a[0]["owner"], "sess-a");
        assert_eq!(arr_a[0]["labels"]["task"], "r271");

        // 3. Guardrail blocks cross-owner delete with 409; explicit override allows it (only missing confirm -> 409/200)
        let cross = [
            ("Authorization", "Bearer test-secret"),
            ("X-Boxd-Owner", "sess-b"),
            ("X-Confirm-Delete", vm_a.as_str()),
        ];
        let (code, err_body) = raw_http(&base, "DELETE", &format!("/v1/vms/{vm_a}"), &cross, "").await;
        assert_eq!(code, 409);
        assert!(err_body.contains("owned by another session"));

        let cross_override = [
            ("Authorization", "Bearer test-secret"),
            ("X-Boxd-Owner", "sess-b"),
            ("X-Override-Owner", "1"),
        ];
        let (code, _) = raw_http(&base, "GET", &format!("/v1/vms/{vm_a}"), &cross_override, "").await;
        assert_eq!(code, 200);

        // 4. Scoped token bxd_... creation & isolation
        let (code, tok_out) = raw_http(
            &base,
            "POST",
            "/v1/tokens",
            &admin,
            r#"{"label":"sess-a-tok","owner":"sess-a","project_id":"demo","ttl_secs":3600}"#,
        ).await;
        assert_eq!(code, 201);
        let tok_v: Value = serde_json::from_str(&tok_out).unwrap();
        let tok_id = tok_v["id"].as_str().unwrap().to_string();
        let raw_tok = tok_v["token"].as_str().unwrap().to_string();
        assert!(raw_tok.starts_with("bxd_"));

        // Listing tokens never leaks plaintext or hash
        let (code, list_toks) = raw_http(&base, "GET", "/v1/tokens", &admin, "").await;
        assert_eq!(code, 200);
        assert!(!list_toks.contains(&raw_tok));
        assert!(!list_toks.contains("token_hash"));

        let bearer_a = format!("Bearer {raw_tok}");
        let scoped_a = [
            ("Authorization", bearer_a.as_str()),
            ("Content-Type", "application/json"),
        ];
        // Sees only sess-a VM
        let (code, slist) = raw_http(&base, "GET", "/v1/vms", &scoped_a, "").await;
        assert_eq!(code, 200);
        let sarr = serde_json::from_str::<Value>(&slist).unwrap()["vms"].as_array().unwrap().clone();
        assert_eq!(sarr.len(), 1);
        assert_eq!(sarr[0]["vmId"], vm_a);

        // Cannot access sess-b VM even with X-Override-Owner: 1
        let scoped_override = [
            ("Authorization", bearer_a.as_str()),
            ("X-Override-Owner", "1"),
            ("X-Confirm-Delete", vm_b.as_str()),
        ];
        let (code, _) = raw_http(&base, "GET", &format!("/v1/vms/{vm_b}"), &scoped_override, "").await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/vms/{vm_b}"), &scoped_override, "").await;
        assert_eq!(code, 403);
        // Cannot mint tokens or pin global SSH
        let (code, _) = raw_http(&base, "POST", "/v1/tokens", &scoped_a, r#"{"label":"evil"}"#).await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(&base, "POST", "/v1/ssh/pin", &scoped_a, r#"{"vm_id":null}"#).await;
        assert_eq!(code, 403);
        // Cannot allocate counter for another project
        let (code, _) = raw_http(&base, "POST", "/v1/projects/other/counters/R/next", &scoped_a, "{}").await;
        assert_eq!(code, 403);

        // 5. Atomic counters: concurrent 12-way allocation yields 12 unique consecutive values
        let mut handles = Vec::new();
        for _ in 0..12 {
            let b = base.clone();
            let auth_h = bearer_a.clone();
            handles.push(tokio::spawn(async move {
                let hdrs = [("Authorization", auth_h.as_str()), ("Content-Type", "application/json")];
                let (c, out) = raw_http(&b, "POST", "/v1/projects/demo/counters/R/next", &hdrs, r#"{"prefix":"R","min_value":272}"#).await;
                assert_eq!(c, 200);
                let v: Value = serde_json::from_str(&out).unwrap();
                assert!(v["formatted"].as_str().unwrap().starts_with('R'));
                v["value"].as_i64().unwrap()
            }));
        }
        let mut vals = Vec::new();
        for h in handles {
            vals.push(h.await.unwrap());
        }
        vals.sort();
        assert_eq!(vals, (272..284).collect::<Vec<i64>>());

        // 6. MCP project_counter_next works with scoped token
        let mcp_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"project_counter_next","arguments":{"project_id":"demo","name":"R","prefix":"R"}}}"#;
        let (code, mcp_out) = raw_http(&base, "POST", "/mcp", &scoped_a, mcp_req).await;
        assert_eq!(code, 200);
        assert!(mcp_out.contains("R284"));

        // 7. Revoke token -> immediate 401
        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/tokens/{tok_id}"), &admin, "").await;
        assert_eq!(code, 200);
        let (code, _) = raw_http(&base, "GET", "/v1/vms", &scoped_a, "").await;
        assert_eq!(code, 401);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v25_label_filter_upload_resume_async_idempotency_log_offset_and_netcheck() {
        let (base, dir) = spawn_test_server().await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        let (code, out1) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"demo","name":"u-a","labels":{"task":"r271","env":"dev"}}"#).await;
        assert_eq!(code, 202);
        let vm_a = serde_json::from_str::<Value>(&out1).unwrap()["vmId"].as_str().unwrap().to_string();
        let (code, _) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"demo","name":"u-b","labels":{"task":"r272"}}"#).await;
        assert_eq!(code, 202);

        // 1. Label filter (key=value and key-only)
        let (code, lf) = raw_http(&base, "GET", "/v1/vms?label=task=r271", &auth, "").await;
        assert_eq!(code, 200);
        let arr = serde_json::from_str::<Value>(&lf).unwrap()["vms"].as_array().unwrap().clone();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["vmId"], vm_a);
        let (code, lk) = raw_http(&base, "GET", "/v1/vms?label=env", &auth, "").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&lk).unwrap()["vms"].as_array().unwrap().len(), 1);

        // 2. Async exec Idempotency-Key replay + conflict + incremental log offset
        let idem_exec = [
            ("Authorization", "Bearer test-secret"),
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "exec-idem-1"),
        ];
        let (code, ex1) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/exec"), &idem_exec, r#"{"cmd":"echo hello-v25","async":true}"#).await;
        assert_eq!(code, 202);
        let task_id = serde_json::from_str::<Value>(&ex1).unwrap()["taskId"].as_str().unwrap().to_string();

        let (code, ex2) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/exec"), &idem_exec, r#"{"cmd":"echo hello-v25","async":true}"#).await;
        assert_eq!(code, 202);
        let ex2_v: Value = serde_json::from_str(&ex2).unwrap();
        assert_eq!(ex2_v["idempotentReplay"], true);
        assert_eq!(ex2_v["taskId"], task_id);

        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/exec"), &idem_exec, r#"{"cmd":"echo different","async":true}"#).await;
        assert_eq!(code, 409);

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (code, log1) = raw_http(&base, "GET", &format!("/v1/tasks/{task_id}/log?offset=0&limit=7"), &auth, "").await;
        assert_eq!(code, 200);
        let log1_v: Value = serde_json::from_str(&log1).unwrap();
        assert_eq!(log1_v["content"], "[queued");
        assert_eq!(log1_v["nextOffset"], 7);
        let (code, log2) = raw_http(&base, "GET", &format!("/v1/tasks/{task_id}/log?offset=7&limit=200"), &auth, "").await;
        assert_eq!(code, 200);
        let log2_v: Value = serde_json::from_str(&log2).unwrap();
        assert!(log2_v["content"].as_str().unwrap().contains("hello-v25"));
        assert_eq!(log2_v["eof"], true);

        // 3. Raw upload, bundle validation, fetch validation, upload status (empty in test)
        let (code, raw_r) = raw_http(&base, "PUT", &format!("/v1/vms/{vm_a}/files/raw?path=/data/workspace/bin.dat"), &auth, "rawbytes123").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&raw_r).unwrap()["bytes"], 11);

        let (code, _) = raw_http(&base, "PUT", &format!("/v1/vms/{vm_a}/files/raw?path=/etc/passwd"), &auth, "nope").await;
        assert_eq!(code, 400);

        let (code, b_r) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/files/bundle?dest=/data/workspace/sub"), &auth, "fakegz").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&b_r).unwrap()["dest"], "/data/workspace/sub");

        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/files/fetch"), &auth, r#"{"url":"file:///etc/passwd","path":"/data/workspace/a"}"#).await;
        assert_eq!(code, 400);
        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/files/fetch"), &auth, r#"{"url":"https://example.com/a.tgz","path":"/data/workspace/a.tgz","sha256":"bad"}"#).await;
        assert_eq!(code, 400);
        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm_a}/files/fetch"), &auth, r#"{"url":"https://example.com/a.tgz","path":"/data/workspace/a.tgz"}"#).await;
        assert_eq!(code, 200);

        let (code, us) = raw_http(&base, "GET", &format!("/v1/vms/{vm_a}/files/uploads/missing-up"), &auth, "").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&us).unwrap()["partsCount"], 0);

        // 4. Netcheck endpoint (mock)
        let (code, nc) = raw_http(&base, "GET", &format!("/v1/vms/{vm_a}/netcheck"), &auth, "").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&nc).unwrap()["ok"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v26_stats_leases_and_storage_orphans_gc() {
        let (base, dir) = spawn_test_server().await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        let (code, st) = raw_http(&base, "GET", "/v1/stats", &[], "").await;
        assert_eq!(code, 200);
        let st_v: Value = serde_json::from_str(&st).unwrap();
        assert!(st_v["api_version"].is_string());
        assert!(st_v["max_running_mem_mib"].as_u64().unwrap() >= 256);
        assert!(st_v["max_running_vms"].as_u64().unwrap() >= 1);

        let (code, out1) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"demo","name":"lease-vm","mem_mib":512}"#).await;
        assert_eq!(code, 202);
        let vm1 = serde_json::from_str::<Value>(&out1).unwrap()["vmId"].as_str().unwrap().to_string();

        // Lease expires_at shows up on /v1/vms
        let (code, _) = raw_http(&base, "PUT", &format!("/v1/vms/{vm1}/activity-leases/t1"), &auth, r#"{"ttl_seconds":600}"#).await;
        assert_eq!(code, 200);
        let (code, lv) = raw_http(&base, "GET", "/v1/vms", &auth, "").await;
        assert_eq!(code, 200);
        let arr = serde_json::from_str::<Value>(&lv).unwrap()["vms"].as_array().unwrap().clone();
        assert!(arr[0]["lease_expires_at"].as_str().is_some());

        // Admin orphan endpoints require master token
        let (code, tk_out) = raw_http(&base, "POST", "/v1/tokens", &auth, r#"{"label":"non-admin"}"#).await;
        assert_eq!(code, 201);
        let raw_tok = serde_json::from_str::<Value>(&tk_out).unwrap()["token"].as_str().unwrap().to_string();
        let scoped_hdr = format!("Bearer {raw_tok}");
        let (code, _) = raw_http(&base, "GET", "/v1/admin/storage/orphans", &[("Authorization", scoped_hdr.as_str())], "").await;
        assert_eq!(code, 403);

        // Master token can inspect and dry-run GC
        let (code, orph) = raw_http(&base, "GET", "/v1/admin/storage/orphans", &auth, "").await;
        assert_eq!(code, 200);
        assert!(serde_json::from_str::<Value>(&orph).unwrap()["orphanVolumes"].is_array());
        let (code, gc) = raw_http(&base, "POST", "/v1/admin/storage/gc", &auth, r#"{"dry_run":true}"#).await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&gc).unwrap()["dryRun"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v27_events_templates_created_by_build_queue_and_sccache_parser() {
        let parsed = parse_sccache_stats(
            "Compile requests                 100\nCompile requests executed         13\nCache hits                        87\nCache misses                      13\nCache errors                       0\n",
        )
        .unwrap();
        assert_eq!(parsed["cacheHits"], 87);
        assert_eq!(parsed["cacheMisses"], 13);
        assert_eq!(parsed["hitRatePct"], 87.0);

        let (base, dir) = spawn_test_server().await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        let (code, st) = raw_http(&base, "GET", "/v1/stats", &[], "").await;
        assert_eq!(code, 200);
        let st_v: Value = serde_json::from_str(&st).unwrap();
        assert_eq!(st_v["api_version"], "2.7");
        assert!(st_v.get("build_queue_depth").is_some());
        assert!(st_v.get("estimated_wait_secs").is_some());

        // Scoped token sets created_by and token_id
        let (code, tk_out) = raw_http(&base, "POST", "/v1/tokens", &auth, r#"{"label":"builder-1","owner":"b1"}"#).await;
        assert_eq!(code, 201);
        let tk_v: Value = serde_json::from_str(&tk_out).unwrap();
        let tk_id = tk_v["id"].as_str().unwrap().to_string();
        let b1 = format!("Bearer {}", tk_v["token"].as_str().unwrap());
        let b1_hdr = [("Authorization", b1.as_str()), ("Content-Type", "application/json")];

        let (code, v_out) = raw_http(&base, "POST", "/v1/vms", &b1_hdr, r#"{"project_id":"demo","name":"v27-vm"}"#).await;
        assert_eq!(code, 202);
        let vm_id = serde_json::from_str::<Value>(&v_out).unwrap()["vmId"].as_str().unwrap().to_string();

        let (code, gv) = raw_http(&base, "GET", &format!("/v1/vms/{vm_id}"), &b1_hdr, "").await;
        assert_eq!(code, 200);
        let gv_v: Value = serde_json::from_str(&gv).unwrap();
        assert_eq!(gv_v["created_by"], "builder-1");
        assert_eq!(gv_v["token_id"], tk_id);

        // Build exec returns timing & queue metadata
        let (code, ex) = raw_http(&base, "POST", &format!("/v1/vms/{vm_id}/exec"), &b1_hdr, r#"{"cmd":"echo hi","is_build":true,"detach_on_timeout":true,"timeout_secs":5}"#).await;
        assert_eq!(code, 200);
        let ex_v: Value = serde_json::from_str(&ex).unwrap();
        assert!(ex_v["timing"]["queueWaitMs"].is_u64());

        // Persistent per-VM event timeline
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let (code, ev) = raw_http(&base, "GET", &format!("/v1/vms/{vm_id}/events?limit=20"), &b1_hdr, "").await;
        assert_eq!(code, 200);
        let ev_arr = serde_json::from_str::<Value>(&ev).unwrap()["events"].as_array().unwrap().clone();
        assert!(ev_arr.iter().any(|e| e["kind"] == "vm_created"));

        // Dynamic repo@ref template warmup (mock) + list
        let (code, tw) = raw_http(&base, "POST", "/v1/templates/warmup", &b1_hdr, r#"{"repo":"https://github.com/medivhc/nexus-next","ref":"main"}"#).await;
        assert_eq!(code, 202);
        let submitted: Value = serde_json::from_str(&tw).unwrap();
        let template_id = submitted["templateId"].as_str().expect("warmup returned a template id");
        // Warmup is asynchronous; do not assume it finishes within a fixed sleep.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let (code, tl) = raw_http(&base, "GET", "/v1/templates", &b1_hdr, "").await;
                assert_eq!(code, 200);
                let templates: Value = serde_json::from_str(&tl).unwrap();
                let t_arr = templates["templates"].as_array().unwrap();
                assert_eq!(t_arr.len(), 1);
                assert_eq!(t_arr[0]["id"], template_id);
                match t_arr[0]["status"].as_str() {
                    Some("ready") => break,
                    Some("building") => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                    status => panic!("unexpected template warmup state {status:?}: {}", t_arr[0]),
                }
            }
        }).await.expect("template warmup did not reach ready within 5 seconds");

        // MCP exposes 26 tools including sandbox_events and P2 cost/cache tools
        let (code, mc) = raw_http(&base, "POST", "/mcp", &b1_hdr, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#).await;
        assert_eq!(code, 200);
        let tools = serde_json::from_str::<Value>(&mc).unwrap()["result"]["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 26);
        assert!(tools.iter().any(|t| t["name"] == "sandbox_events"));
        assert!(tools.iter().any(|t| t["name"] == "sandbox_costs"));
        assert!(tools.iter().any(|t| t["name"] == "cache_namespace_grant"));
        assert!(tools.iter().any(|t| t["name"] == "cache_evict"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn spawn_custom_test_server(
        runtime: Option<FirecrackerManager>,
    ) -> (String, std::path::PathBuf, AppState) {
        let dir = std::env::temp_dir().join(format!("boxd-api-p2-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let storage = Arc::new(LocalCopyMockBackend::new(&dir));
        let (events, _) = broadcast::channel(64);
        let state = AppState {
            store,
            storage,
            runtime,
            cred_proxy: CredentialProxy::new(),
            policy: SchedulerPolicy::default(),
            build_sem: BuildSemaphore::new(2),
            auth_token: "test-secret".into(),
            events,
            cache_config: cache_routes::S3ProxyConfig::default(),
            s3_backend: cache_routes::S3Client::memory(),
            cache_metrics: Arc::new(cache_routes::CacheProxyMetrics::default()),
        };
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), dir, state)
    }

    #[tokio::test]
    async fn p2_multi_image_listing_and_vm_provisioning() {
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        // 1. With FirecrackerManager pointing at temp images dir (including symlinked android-build-v1.ext4)
        let img_base = std::env::temp_dir().join(format!("boxd-api-imgs-{}", Uuid::new_v4().simple()));
        let img_dir = img_base.join("images");
        let backing_dir = img_base.join("backing");
        std::fs::create_dir_all(&img_dir).unwrap();
        std::fs::create_dir_all(&backing_dir).unwrap();
        let def_img = img_dir.join("dev-full-v1.ext4");
        std::fs::write(&def_img, vec![0u8; 4096]).unwrap();
        let android_backing = backing_dir.join("android-build-v1.ext4");
        std::fs::write(&android_backing, vec![1u8; 8192]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&android_backing, img_dir.join("android-build-v1.ext4")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(img_dir.join("android-build-v1.ext4"), vec![1u8; 8192]).unwrap();

        let mut fc_paths = FirecrackerPaths::default();
        fc_paths.rootfs_ext4 = def_img;
        fc_paths.images_dir = img_dir;
        let (rt_base, rt_dir, _) = spawn_custom_test_server(Some(FirecrackerManager::new(fc_paths))).await;

        let (code, _) = raw_http(&rt_base, "GET", "/v1/images", &[], "").await;
        assert_eq!(code, 401);
        let (code, imgs_raw) = raw_http(&rt_base, "GET", "/v1/images", &auth, "").await;
        assert_eq!(code, 200);
        let imgs_v: Value = serde_json::from_str(&imgs_raw).unwrap();
        assert_eq!(imgs_v["defaultImage"], "dev-full-v1");
        let imgs = imgs_v["images"].as_array().unwrap();
        assert_eq!(imgs.len(), 2);
        assert!(imgs.iter().any(|i| i["name"] == "android-build-v1" && i["is_default"] == false));
        assert!(imgs.iter().any(|i| i["name"] == "dev-full-v1" && i["is_default"] == true));

        // Invalid / missing images are rejected before spawning Firecracker
        for bad_img in ["../etc/passwd", "a/b", ".hidden", "missing-image"] {
            let (code, _) = raw_http(
                &rt_base,
                "POST",
                "/v1/vms",
                &auth,
                &format!(r#"{{"project_id":"demo","image":"{bad_img}"}}"#),
            )
            .await;
            assert_eq!(code, 400, "expected 400 for CreateVm image={bad_img}");

            let mcp_req = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"sandbox_acquire","arguments":{{"project_id":"demo","image":"{bad_img}"}}}}}}"#
            );
            let (code, mcp_out) = raw_http(&rt_base, "POST", "/mcp", &auth, &mcp_req).await;
            assert_eq!(code, 200);
            let mcp_v: Value = serde_json::from_str(&mcp_out).unwrap();
            assert_eq!(mcp_v["error"]["code"], 400, "expected MCP 400 for image={bad_img}");
        }

        // 2. With mock runtime: default vs project RuntimeSpec.image vs explicit image, plus fork inheritance
        let (base, dir, _) = spawn_custom_test_server(None).await;
        let proj_toml = r#"
[project]
id = "android-proj"
repo_url = "https://github.com/medivhc/nexus-next"
workdir = "/data/workspace"

[runtime]
image = "android-build-v1"
"#;
        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/projects",
            &auth,
            &serde_json::to_string(&json!({ "spec_toml": proj_toml })).unwrap(),
        )
        .await;
        assert_eq!(code, 200);

        // Default omitted -> None
        let (code, def_out) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"demo"}"#).await;
        assert_eq!(code, 202);
        let def_v: Value = serde_json::from_str(&def_out).unwrap();
        assert!(def_v["image"].is_null());

        // Project RuntimeSpec.image fallback
        let (code, proj_out) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"android-proj"}"#).await;
        assert_eq!(code, 202);
        let proj_v: Value = serde_json::from_str(&proj_out).unwrap();
        assert_eq!(proj_v["image"], "android-build-v1");

        // Explicit image via MCP sandbox_acquire + fork inheritance
        let mcp_acq = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sandbox_acquire","arguments":{"project_id":"demo","image":"android-build-v1.ext4"}}}"#;
        let (code, acq_out) = raw_http(&base, "POST", "/mcp", &auth, mcp_acq).await;
        assert_eq!(code, 200);
        let acq_v: Value = serde_json::from_str(&acq_out).unwrap();
        let inner: Value = serde_json::from_str(acq_v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["image"], "android-build-v1.ext4");
        let src_id = inner["vmId"].as_str().unwrap();

        let (code, fork_out) = raw_http(&base, "POST", &format!("/v1/vms/{src_id}/fork"), &auth, r#"{"count":1}"#).await;
        assert_eq!(code, 202);
        let child_id = serde_json::from_str::<Value>(&fork_out).unwrap()["forked"][0].as_str().unwrap().to_string();
        let (code, child_get) = raw_http(&base, "GET", &format!("/v1/vms/{child_id}"), &auth, "").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&child_get).unwrap()["image"], "android-build-v1.ext4");

        let _ = std::fs::remove_dir_all(&img_base);
        let _ = std::fs::remove_dir_all(&rt_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p2_cache_namespace_routes_and_vm_rw_injection() {
        use cache_routes::S3Backend;

        let (base, dir, state) = spawn_custom_test_server(None).await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        // Seed protected + evictable objects in memory S3 backend
        state
            .s3_backend
            .put_object("boxd-sccache", "medivhc-nexus-next/keep", vec![1u8; 300], None)
            .await
            .unwrap();
        state
            .s3_backend
            .put_object("boxd-sccache", "projects/demo/branches/feat-1/old", vec![2u8; 250], None)
            .await
            .unwrap();

        // Scoped token for project "demo"
        let (code, tk_out) = raw_http(&base, "POST", "/v1/tokens", &auth, r#"{"label":"c-tok","owner":"alice","project_id":"demo"}"#).await;
        assert_eq!(code, 201);
        let scoped_bearer = format!("Bearer {}", serde_json::from_str::<Value>(&tk_out).unwrap()["token"].as_str().unwrap());
        let scoped = [("Authorization", scoped_bearer.as_str()), ("Content-Type", "application/json")];

        // Protected branches rejected with 403 protected_cache_prefix
        for br in ["main", "master"] {
            let (code, body) = raw_http(
                &base,
                "POST",
                "/v1/cache/namespaces",
                &auth,
                &format!(r#"{{"project_id":"demo","branch":"{br}","writable":true}}"#),
            )
            .await;
            assert_eq!(code, 403);
            assert!(body.contains("protected_cache_prefix"));
        }
        // Non-admin cannot set allow_protected_write
        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/cache/namespaces",
            &scoped,
            r#"{"project_id":"demo","branch":"main","writable":true,"allow_protected_write":true}"#,
        )
        .await;
        assert_eq!(code, 403);

        // Create writable feature namespace -> returns secret once, redacted on GET
        let (code, ns_out) = raw_http(
            &base,
            "POST",
            "/v1/cache/namespaces",
            &scoped,
            r#"{"project_id":"demo","branch":"feat/cache"}"#,
        )
        .await;
        assert_eq!(code, 201);
        let ns_v: Value = serde_json::from_str(&ns_out).unwrap();
        let ns_id = ns_v["id"].as_str().unwrap().to_string();
        let secret = ns_v["secret_key"].as_str().unwrap().to_string();
        assert_eq!(ns_v["prefix"], "projects/demo/branches/feat-cache/");
        assert!(ns_v["env"].as_str().unwrap().contains("unset SCCACHE_S3_NO_CREDENTIALS"));

        let (code, list_out) = raw_http(&base, "GET", "/v1/cache/namespaces", &scoped, "").await;
        assert_eq!(code, 200);
        assert!(!list_out.contains(&secret));

        // CreateVmRequest with cache_namespace_rw=true rejects main (403), succeeds on feature branch, revokes on delete
        let (code, _) = raw_http(
            &base,
            "POST",
            "/v1/vms",
            &auth,
            r#"{"project_id":"demo","branch":"main","cache_namespace_rw":true}"#,
        )
        .await;
        assert_eq!(code, 403);

        let (code, vm_out) = raw_http(
            &base,
            "POST",
            "/v1/vms",
            &auth,
            r#"{"project_id":"demo","name":"cache-vm","branch":"feat/rw","cache_namespace_rw":true}"#,
        )
        .await;
        assert_eq!(code, 202);
        let vm_v: Value = serde_json::from_str(&vm_out).unwrap();
        let vm_id = vm_v["vmId"].as_str().unwrap().to_string();
        assert_eq!(vm_v["cacheNamespace"]["prefix"], "projects/demo/branches/feat-rw/");

        let (code, _) = raw_http(
            &base,
            "DELETE",
            &format!("/v1/vms/{vm_id}"),
            &[("Authorization", "Bearer test-secret"), ("X-Confirm-Delete", "cache-vm")],
            "",
        )
        .await;
        assert_eq!(code, 200);
        let (code, after_del) = raw_http(&base, "GET", "/v1/cache/namespaces", &auth, "").await;
        assert_eq!(code, 200);
        assert!(!after_del.contains("projects/demo/branches/feat-rw/"));

        // Sync + Stats + Evict (scoped 403, admin dry_run & real preserving protected=1)
        let (code, sync_out) = raw_http(&base, "POST", "/v1/cache/sync", &auth, "{}").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&sync_out).unwrap()["scanned_objects"], 2);

        let (code, stats_out) = raw_http(&base, "GET", "/v1/cache/stats", &auth, "").await;
        assert_eq!(code, 200);
        let stats_v: Value = serde_json::from_str(&stats_out).unwrap();
        assert_eq!(stats_v["protected_bytes"], 300);
        assert_eq!(stats_v["evictable_bytes"], 250);

        let (code, _) = raw_http(&base, "POST", "/v1/cache/evict", &scoped, r#"{"max_bytes":300}"#).await;
        assert_eq!(code, 403);

        let (code, dry_out) = raw_http(&base, "POST", "/v1/cache/evict", &auth, r#"{"dry_run":true,"max_bytes":300}"#).await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&dry_out).unwrap()["evicted_count"], 1);

        let (code, ev_out) = raw_http(&base, "POST", "/v1/cache/evict", &auth, r#"{"dry_run":false,"max_bytes":300}"#).await;
        assert_eq!(code, 200);
        let ev_v: Value = serde_json::from_str(&ev_out).unwrap();
        assert_eq!(ev_v["evicted_count"], 1);
        assert_eq!(ev_v["after_bytes"], 300);
        assert!(state.s3_backend.head_object("boxd-sccache", "medivhc-nexus-next/keep").await.unwrap().is_some());

        let (code, _) = raw_http(&base, "DELETE", &format!("/v1/cache/namespaces/{ns_id}"), &scoped, "").await;
        assert_eq!(code, 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn p2_quotas_429_and_archived_409_lifecycle() {
        let (base, dir, _) = spawn_custom_test_server(None).await;
        let auth = [("Authorization", "Bearer test-secret"), ("Content-Type", "application/json")];

        // 1. Configure project quota: max_vms=2, max_running_vms=1
        let (code, _) = raw_http(
            &base,
            "PUT",
            "/v1/quotas",
            &auth,
            r#"{"scope_type":"project","scope_id":"qproj","max_vms":2,"max_running_vms":1}"#,
        )
        .await;
        assert_eq!(code, 200);

        // Create VM #1 -> 202
        let (code, v1_out) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"qproj","name":"q-1"}"#).await;
        assert_eq!(code, 202);
        let vm1 = serde_json::from_str::<Value>(&v1_out).unwrap()["vmId"].as_str().unwrap().to_string();

        // Create VM #2 while VM #1 is running -> 429 quota_exceeded (max_running_vms)
        let (code, q_err) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"qproj","name":"q-2"}"#).await;
        assert_eq!(code, 429);
        assert_eq!(serde_json::from_str::<Value>(&q_err).unwrap()["error"], "quota_exceeded");

        // Suspend VM #1 -> Stopped (0 running)
        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm1}/suspend"), &auth, "{}").await;
        assert_eq!(code, 200);

        // Create VM #2 now succeeds -> 202 (total 2, running 1)
        let (code, v2_out) = raw_http(&base, "POST", "/v1/vms", &auth, r#"{"project_id":"qproj","name":"q-2"}"#).await;
        assert_eq!(code, 202);
        let vm2 = serde_json::from_str::<Value>(&v2_out).unwrap()["vmId"].as_str().unwrap().to_string();

        // Fork VM #2 -> 429 quota_exceeded (max_vms=2)
        let (code, fork_err) = raw_http(&base, "POST", &format!("/v1/vms/{vm2}/fork"), &auth, r#"{"count":1}"#).await;
        assert_eq!(code, 429);
        assert_eq!(serde_json::from_str::<Value>(&fork_err).unwrap()["error"], "quota_exceeded");

        // Resume VM #1 while VM #2 is running -> 429 quota_exceeded (max_running_vms=1)
        let (code, res_err) = raw_http(&base, "POST", &format!("/v1/vms/{vm1}/resume"), &auth, "{}").await;
        assert_eq!(code, 429);
        assert_eq!(serde_json::from_str::<Value>(&res_err).unwrap()["error"], "quota_exceeded");

        // Restore VM #1 while VM #2 is running -> 429 quota_exceeded (max_running_vms=1)
        let (code, rst_err) = raw_http(&base, "POST", &format!("/v1/vms/{vm1}/restore"), &auth, "{}").await;
        assert_eq!(code, 429);
        assert_eq!(serde_json::from_str::<Value>(&rst_err).unwrap()["error"], "quota_exceeded");

        // Remove quota so later fork/resume checks test archived behavior cleanly
        let (code, _) = raw_http(&base, "DELETE", "/v1/quotas/project/qproj", &auth, "").await;
        assert_eq!(code, 200);

        // 2. Suspend VM #2 and protect it with an active activity lease; archive VM #1 via TTL sweep
        let (code, _) = raw_http(&base, "POST", &format!("/v1/vms/{vm2}/suspend"), &auth, "{}").await;
        assert_eq!(code, 200);
        let (code, _) = raw_http(
            &base,
            "PUT",
            &format!("/v1/vms/{vm2}/activity-leases/hold"),
            &auth,
            r#"{"ttl_seconds":3600}"#,
        )
        .await;
        assert_eq!(code, 200);

        // TTL sweep with ttl_secs=0 archives VM #1 while VM #2 is shielded by its active lease
        let (code, dry_sw) = raw_http(
            &base,
            "POST",
            "/v1/admin/vms/ttl-sweep",
            &auth,
            r#"{"dry_run":true,"ttl_secs":0,"action":"archive"}"#,
        )
        .await;
        assert_eq!(code, 200);
        let dry_v: Value = serde_json::from_str(&dry_sw).unwrap();
        assert_eq!(dry_v["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(dry_v["candidates"][0]["vm_id"], vm1);

        let (code, real_sw) = raw_http(
            &base,
            "POST",
            "/v1/admin/vms/ttl-sweep",
            &auth,
            r#"{"dry_run":false,"ttl_secs":0,"action":"archive"}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&real_sw).unwrap()["affected"], json!([vm1]));

        // 3. Archived VM rejects resume, restore, suspend, fork, and exec with 409 vm_archived
        for (path, payload) in [
            (format!("/v1/vms/{vm1}/resume"), "{}"),
            (format!("/v1/vms/{vm1}/restore"), "{}"),
            (format!("/v1/vms/{vm1}/suspend"), "{}"),
            (format!("/v1/vms/{vm1}/fork"), r#"{"count":1}"#),
            (format!("/v1/vms/{vm1}/exec"), r#"{"cmd":"echo hi"}"#),
        ] {
            let (code, body) = raw_http(&base, "POST", &path, &auth, payload).await;
            assert_eq!(code, 409, "expected 409 vm_archived on POST {path}");
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["error"], "vm_archived");
        }
        let (code, vm1_after) = raw_http(&base, "GET", &format!("/v1/vms/{vm1}"), &auth, "").await;
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&vm1_after).unwrap()["state"], "archived");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
