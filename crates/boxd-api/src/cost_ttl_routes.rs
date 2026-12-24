use std::path::{Path, PathBuf};

use axum::{
    Extension, Json,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use boxd_domain::{
    scheduler::{QuotaRecord, QuotaScopeType},
    vm::VmState,
};
use boxd_foundation::storage::{VolumeHandle, dir_size_bytes, file_disk_usage};
use chrono::Utc;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::{AppState, AuthPrincipal, check_vm_access, emit_event, require_admin};

pub type ApiError = (StatusCode, Value);

#[derive(Debug, Default, Deserialize)]
pub struct CostsQuery {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub include_deleted: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuotasQuery {
    #[serde(default)]
    pub scope_type: Option<String>,
    #[serde(default)]
    pub scope_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpsertQuotaRequest {
    pub scope_type: String,
    pub scope_id: String,
    #[serde(default)]
    pub max_vms: Option<i64>,
    #[serde(default)]
    pub max_running_vms: Option<i64>,
    #[serde(default)]
    pub max_disk_bytes: Option<i64>,
    #[serde(default)]
    pub max_runtime_secs: Option<i64>,
    #[serde(default)]
    pub max_cache_bytes: Option<i64>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Default, Deserialize)]
pub struct SetVmTtlRequest {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub stopped_ttl_secs: Option<Option<i64>>,
    #[serde(default)]
    pub ttl_protected: Option<bool>,
}

fn default_true() -> bool {
    true
}

fn default_archive_action() -> String {
    "archive".to_string()
}

#[derive(Debug, Deserialize)]
pub struct AdminTtlSweepRequest {
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub ttl_secs: i64,
    #[serde(default = "default_archive_action")]
    pub action: String,
    #[serde(default)]
    pub vm_ids: Option<Vec<String>>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TtlSweepParams {
    pub dry_run: bool,
    pub ttl_secs: i64,
    pub action: String,
    pub vm_ids: Option<Vec<String>>,
    pub owner: Option<String>,
    pub project_id: Option<String>,
    pub label: Option<String>,
    pub is_background: bool,
}

impl TtlSweepParams {
    pub fn background(mode: &str, ttl_secs: i64) -> Self {
        let normalized = match mode.trim() {
            "reclaim" => "reclaim",
            _ => "archive",
        };
        Self {
            dry_run: mode.trim() == "dry_run",
            ttl_secs,
            action: normalized.to_string(),
            vm_ids: None,
            owner: None,
            project_id: None,
            label: None,
            is_background: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtlSweepCandidate {
    pub vm_id: String,
    pub name: String,
    pub project_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub state: String,
    pub idle_secs: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_ttl_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_path: Option<String>,
    pub disk_actual_bytes: u64,
    pub mem_snapshot_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtlSweepReport {
    #[serde(rename = "dryRun")]
    pub dry_run: bool,
    pub action: String,
    pub mode: String,
    pub candidates: Vec<TtlSweepCandidate>,
    pub affected: Vec<String>,
    pub reclaimed_disk_bytes: u64,
    pub reclaimed_mem_snapshot_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn non_empty_trimmed(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn principal_has_read_scope(principal: &AuthPrincipal) -> bool {
    match principal {
        AuthPrincipal::Admin => true,
        AuthPrincipal::Scoped(tok) => tok
            .scopes
            .iter()
            .any(|s| s == "*" || s.eq_ignore_ascii_case("read")),
    }
}

fn resolve_mem_snapshot_dir(state: &AppState) -> Option<PathBuf> {
    if let Some(ref rt) = state.runtime {
        return Some(rt.paths().mem_snapshot_dir.clone());
    }
    if let Ok(v) = std::env::var("BOXD_MEM_SNAP_DIR") {
        if !v.trim().is_empty() {
            return Some(PathBuf::from(v.trim()));
        }
    }
    if let Ok(root) = std::env::var("BOXD_DATA_ROOT") {
        if !root.trim().is_empty() {
            return Some(PathBuf::from(root.trim()).join("mem-snapshots"));
        }
    }
    None
}

/// `GET /v1/costs?project_id=&owner=&token_id=&include_deleted=`
pub async fn get_costs(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<CostsQuery>,
) -> impl IntoResponse {
    if !principal_has_read_scope(&principal) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "token missing required scope: read" })),
        );
    }

    let req_project = non_empty_trimmed(&q.project_id);
    let req_owner = non_empty_trimmed(&q.owner);
    let req_token = non_empty_trimmed(&q.token_id);

    let (project_filter, owner_filter, token_filter) = match &principal {
        AuthPrincipal::Admin => (req_project, req_owner, req_token),
        AuthPrincipal::Scoped(tok) => {
            if let Some(ref bound_proj) = tok.project_id {
                if let Some(ref rp) = req_project {
                    if rp != bound_proj {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({
                                "error": "token not allowed to query another project_id",
                                "projectId": rp
                            })),
                        );
                    }
                }
            }
            if let Some(ref bound_owner) = tok.owner {
                if let Some(ref ro) = req_owner {
                    if ro != bound_owner {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({
                                "error": "token not allowed to query another owner",
                                "owner": ro
                            })),
                        );
                    }
                }
            }
            if let Some(ref rt) = req_token {
                if rt != &tok.id {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "token not allowed to query another token_id",
                            "tokenId": rt
                        })),
                    );
                }
            }

            let pf = tok.project_id.clone().or(req_project);
            let of = tok.owner.clone().or(req_owner);
            let tf = if tok.project_id.is_none() && tok.owner.is_none() {
                Some(tok.id.clone())
            } else {
                req_token
            };
            (pf, of, tf)
        }
    };

    let include_deleted = q.include_deleted.unwrap_or(false);
    let mem_dir = resolve_mem_snapshot_dir(&state);

    match state
        .store
        .build_cost_report(
            mem_dir.as_deref(),
            project_filter.as_deref(),
            owner_filter.as_deref(),
            token_filter.as_deref(),
            include_deleted,
        )
        .await
    {
        Ok(report) => {
            let mut val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "disk_accounting_note".into(),
                    json!(
                        "disk_actual_bytes (st_blocks * 512) reflects allocated blocks per file; on btrfs reflink volumes shared extents are counted per VM volume"
                    ),
                );
                obj.insert("include_deleted".into(), json!(include_deleted));
            }
            (StatusCode::OK, Json(val))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// `GET /v1/quotas`
pub async fn list_quotas(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Query(q): Query<ListQuotasQuery>,
) -> impl IntoResponse {
    if !principal_has_read_scope(&principal) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "token missing required scope: read" })),
        );
    }

    let scope_type = match non_empty_trimmed(&q.scope_type) {
        Some(raw) => match QuotaScopeType::from_db(&raw) {
            Some(st) => Some(st),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("invalid scope_type: {raw} (expected project|owner|token)") })),
                );
            }
        },
        None => None,
    };
    let scope_id = non_empty_trimmed(&q.scope_id);

    if let AuthPrincipal::Scoped(ref tok) = principal {
        if let (Some(st), Some(sid)) = (scope_type, scope_id.as_deref()) {
            let allowed = match st {
                QuotaScopeType::Project => tok.project_id.as_deref().map(|p| p == sid).unwrap_or(false),
                QuotaScopeType::Owner => tok.owner.as_deref().map(|o| o == sid).unwrap_or(false),
                QuotaScopeType::Token => tok.id == sid,
            };
            if !allowed {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "token not allowed to query quota for another scope" })),
                );
            }
        }
    }

    match state.store.list_quotas(scope_type, scope_id.as_deref()).await {
        Ok(quotas) => {
            let filtered: Vec<QuotaRecord> = match &principal {
                AuthPrincipal::Admin => quotas,
                AuthPrincipal::Scoped(tok) => quotas
                    .into_iter()
                    .filter(|rec| match rec.scope_type {
                        QuotaScopeType::Project => tok.project_id.as_deref() == Some(rec.scope_id.as_str()),
                        QuotaScopeType::Owner => tok.owner.as_deref() == Some(rec.scope_id.as_str()),
                        QuotaScopeType::Token => tok.id == rec.scope_id,
                    })
                    .collect(),
            };
            (StatusCode::OK, Json(json!({ "quotas": filtered })))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// `PUT /v1/quotas` (admin-only)
pub async fn upsert_quota(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(req): Json<UpsertQuotaRequest>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }

    let Some(scope_type) = QuotaScopeType::from_db(&req.scope_type) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("invalid scope_type: {} (expected project|owner|token)", req.scope_type) })),
        );
    };
    let scope_id = req.scope_id.trim();
    if scope_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "scope_id must not be empty" })),
        );
    }

    for (name, val) in [
        ("max_vms", req.max_vms),
        ("max_running_vms", req.max_running_vms),
        ("max_disk_bytes", req.max_disk_bytes),
        ("max_runtime_secs", req.max_runtime_secs),
        ("max_cache_bytes", req.max_cache_bytes),
    ] {
        if let Some(v) = val {
            if v < 0 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": format!("{name} must be >= 0") })),
                );
            }
        }
    }

    let rec = QuotaRecord {
        scope_type,
        scope_id: scope_id.to_string(),
        max_vms: req.max_vms,
        max_running_vms: req.max_running_vms,
        max_disk_bytes: req.max_disk_bytes,
        max_runtime_secs: req.max_runtime_secs,
        max_cache_bytes: req.max_cache_bytes,
        updated_at: Utc::now(),
    };

    if let Err(e) = state.store.upsert_quota(&rec).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        );
    }

    emit_event(
        &state,
        "quota_updated",
        json!({ "scope_type": rec.scope_type.as_str(), "scope_id": rec.scope_id }),
    );
    (StatusCode::OK, Json(json!(rec)))
}

/// `DELETE /v1/quotas/:scope_type/:scope_id` (admin-only)
pub async fn delete_quota(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    AxumPath((scope_type_raw, scope_id)): AxumPath<(String, String)>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }

    let Some(scope_type) = QuotaScopeType::from_db(&scope_type_raw) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("invalid scope_type: {scope_type_raw} (expected project|owner|token)") })),
        );
    };
    let scope_id_trimmed = scope_id.trim();
    if scope_id_trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "scope_id must not be empty" })),
        );
    }

    match state.store.delete_quota(scope_type, scope_id_trimmed).await {
        Ok(true) => {
            emit_event(
                &state,
                "quota_deleted",
                json!({ "scope_type": scope_type.as_str(), "scope_id": scope_id_trimmed }),
            );
            (
                StatusCode::OK,
                Json(json!({
                    "deleted": true,
                    "scope_type": scope_type.as_str(),
                    "scope_id": scope_id_trimmed
                })),
            )
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "quota not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// Enforces configured project/owner/token quotas before creating, forking, or resuming VMs.
/// Returns HTTP `429 Too Many Requests` (`"error": "quota_exceeded"`) on violation.
pub async fn enforce_vm_quotas(
    state: &AppState,
    project_id: &str,
    owner: Option<&str>,
    token_id: Option<&str>,
    additional_vms: i64,
    additional_running_vms: i64,
    additional_disk_bytes: i64,
) -> Result<(), ApiError> {
    let violation = state
        .store
        .check_vm_quotas(
            project_id,
            owner,
            token_id,
            additional_vms,
            additional_running_vms,
            additional_disk_bytes,
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;

    if let Some(v) = violation {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "error": "quota_exceeded",
                "scope_type": v.scope_type.as_str(),
                "scope_id": v.scope_id,
                "metric": v.metric,
                "limit": v.limit,
                "current": v.current,
                "requested": v.requested,
            }),
        ));
    }
    Ok(())
}

/// `PUT /v1/vms/:id/ttl`
pub async fn set_vm_ttl(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<SetVmTtlRequest>,
) -> impl IntoResponse {
    let vm = match check_vm_access(&state, &principal, &headers, &id, "write").await {
        Ok(v) => v,
        Err((c, b)) => return (c, Json(b)),
    };
    if vm.state == VmState::Deleted {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "vm is deleted" })),
        );
    }

    let next_ttl = match req.stopped_ttl_secs {
        Some(Some(secs)) if secs < 0 => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "stopped_ttl_secs must be >= 0" })),
            );
        }
        Some(val) => val,
        None => vm.stopped_ttl_secs,
    };
    let next_protected = req.ttl_protected.unwrap_or(vm.ttl_protected);

    match state
        .store
        .set_vm_ttl(&vm.id, next_ttl, next_protected)
        .await
    {
        Ok(Some(updated)) => {
            emit_event(
                &state,
                "vm_ttl_updated",
                json!({
                    "vm_id": updated.id,
                    "stopped_ttl_secs": updated.stopped_ttl_secs,
                    "ttl_protected": updated.ttl_protected,
                }),
            );
            (
                StatusCode::OK,
                Json(json!({
                    "vmId": updated.id,
                    "stopped_ttl_secs": updated.stopped_ttl_secs,
                    "ttl_protected": updated.ttl_protected,
                    "vm": updated,
                })),
            )
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "vm not found" })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        ),
    }
}

/// `POST /v1/admin/vms/ttl-sweep` (admin-only explicit sweep)
pub async fn admin_ttl_sweep(
    State(state): State<AppState>,
    Extension(principal): Extension<AuthPrincipal>,
    body: Option<Json<AdminTtlSweepRequest>>,
) -> impl IntoResponse {
    if let Err(err) = require_admin(&principal) {
        return (err.0, Json(err.1));
    }

    let req = body.unwrap_or_else(|| {
        Json(AdminTtlSweepRequest {
            dry_run: true,
            ttl_secs: 0,
            action: default_archive_action(),
            vm_ids: None,
            owner: None,
            project_id: None,
            label: None,
        })
    });

    let params = TtlSweepParams {
        dry_run: req.0.dry_run,
        ttl_secs: req.0.ttl_secs,
        action: req.0.action,
        vm_ids: req.0.vm_ids,
        owner: req.0.owner,
        project_id: req.0.project_id,
        label: req.0.label,
        is_background: false,
    };

    match run_ttl_sweep(&state, params).await {
        Ok(report) => (StatusCode::OK, Json(json!(report))),
        Err((code, err_body)) => (code, Json(err_body)),
    }
}

/// Executes a TTL archive/reclaim sweep. Reusable by both `admin_ttl_sweep` and `boxd-server`'s
/// 60-second background reaper.
///
/// Safety guarantees:
/// - When `is_background == true` and `BOXD_STOPPED_TTL_MODE` is `"off"` (the default), ONLY VMs
///   with explicit per-VM opt-in `stopped_ttl_secs > 0` are eligible; global `stopped_ttl_secs` is
///   never applied, keeping legacy VMs (`stopped_ttl_secs = NULL`) untouched.
/// - Strictly respects `ttl_protected == true`, active `activity_leases`, and `ttl_grace_cutoff`.
pub async fn run_ttl_sweep(
    state: &AppState,
    params: TtlSweepParams,
) -> Result<TtlSweepReport, ApiError> {
    let now = Utc::now();
    let policy_mode = state.policy.normalized_ttl_mode().to_string();

    let (effective_dry_run, effective_action, raw_candidates) = if params.is_background {
        let bg_action = match policy_mode.as_str() {
            "reclaim" => "reclaim".to_string(),
            "archive" => "archive".to_string(),
            _ => match params.action.trim() {
                "reclaim" => "reclaim".to_string(),
                _ => "archive".to_string(),
            },
        };
        let dry_run = params.dry_run || policy_mode == "dry_run";
        let global_ttl_secs = if policy_mode == "off" {
            0
        } else if state.policy.stopped_ttl_secs > 0 {
            state.policy.stopped_ttl_secs
        } else if params.ttl_secs > 0 && policy_mode != "off" {
            params.ttl_secs
        } else {
            0
        };
        let cands = state
            .store
            .list_ttl_candidates(now, global_ttl_secs, state.policy.ttl_grace_cutoff)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
        (dry_run, bg_action, cands)
    } else {
        if params.ttl_secs < 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({ "error": "ttl_secs must be >= 0" }),
            ));
        }
        let action = params.action.trim().to_ascii_lowercase();
        if action != "archive" && action != "reclaim" {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("invalid action: {} (expected archive|reclaim)", params.action) }),
            ));
        }
        let cands = state
            .store
            .list_admin_ttl_candidates(now, params.ttl_secs)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() })))?;
        (params.dry_run, action, cands)
    };

    let filter_owner = non_empty_trimmed(&params.owner);
    let filter_project = non_empty_trimmed(&params.project_id);
    let filter_label = non_empty_trimmed(&params.label);
    let filter_vm_ids = params
        .vm_ids
        .as_ref()
        .filter(|ids| !ids.is_empty())
        .cloned();

    let filtered_vms: Vec<_> = raw_candidates
        .into_iter()
        .filter(|vm| match &filter_vm_ids {
            None => true,
            Some(ids) => ids.iter().any(|x| x == &vm.id || x == &vm.name),
        })
        .filter(|vm| match &filter_owner {
            None => true,
            Some(o) => vm.owner.as_deref() == Some(o.as_str()),
        })
        .filter(|vm| match &filter_project {
            None => true,
            Some(p) => &vm.project_id == p,
        })
        .filter(|vm| match &filter_label {
            None => true,
            Some(spec) => match spec.split_once('=') {
                Some((k, v)) => vm.labels.get(k.trim()).map(|x| x == v.trim()).unwrap_or(false),
                None => vm.labels.contains_key(spec.as_str()),
            },
        })
        .collect();

    let mem_snap_root = resolve_mem_snapshot_dir(state);
    let mut candidates = Vec::with_capacity(filtered_vms.len());
    for vm in &filtered_vms {
        let idle_secs = now
            .signed_duration_since(vm.last_active_at)
            .num_seconds()
            .max(0);
        let disk_actual_bytes = vm
            .volume_path
            .as_deref()
            .map(|p| file_disk_usage(Path::new(p)).1)
            .unwrap_or(0);
        let mem_snapshot_bytes = if let Some(ref rt) = state.runtime {
            rt.mem_snapshot_dir_bytes(&vm.id)
        } else if let Some(ref root) = mem_snap_root {
            dir_size_bytes(&root.join(&vm.id))
        } else {
            0
        };
        candidates.push(TtlSweepCandidate {
            vm_id: vm.id.clone(),
            name: vm.name.clone(),
            project_id: vm.project_id.clone(),
            owner: vm.owner.clone(),
            state: vm.state.as_str().to_string(),
            idle_secs,
            stopped_ttl_secs: vm.stopped_ttl_secs,
            volume_path: vm.volume_path.clone(),
            disk_actual_bytes,
            mem_snapshot_bytes,
        });
    }

    let mut affected = Vec::new();
    let mut reclaimed_disk_bytes = 0u64;
    let mut reclaimed_mem_snapshot_bytes = 0u64;
    let mut errors = Vec::new();

    if effective_dry_run {
        if params.is_background && !candidates.is_empty() {
            tracing::info!(
                mode = %policy_mode,
                action = %effective_action,
                candidate_count = candidates.len(),
                "background TTL dry-run detected eligible stopped VMs (no mutation)"
            );
        }
        return Ok(TtlSweepReport {
            dry_run: true,
            action: effective_action,
            mode: policy_mode,
            candidates,
            affected,
            reclaimed_disk_bytes,
            reclaimed_mem_snapshot_bytes,
            errors,
        });
    }

    for (vm, cand) in filtered_vms.iter().zip(candidates.iter()) {
        if let Some(ref rt) = state.runtime {
            rt.stop_vm(&vm.id).await;
            rt.delete_memory_snapshot(&vm.id).await;
        } else if let Some(ref root) = mem_snap_root {
            let _ = tokio::fs::remove_dir_all(root.join(&vm.id)).await;
        }

        if let Some(ref vp) = vm.volume_path {
            let vol = VolumeHandle {
                id: vm.id.clone(),
                path: PathBuf::from(vp),
                kind: state.storage.kind(),
            };
            if let Err(e) = state.storage.destroy(&vol).await {
                let msg = format!("failed to destroy volume for {}: {e}", vm.id);
                tracing::warn!(vm_id = %vm.id, error = %e, "TTL sweep volume destroy failed");
                errors.push(msg);
                continue;
            }
        }

        state.cred_proxy.revoke_for_vm(&vm.id).await;
        let _ = state.store.revoke_cache_namespaces_for_vm(&vm.id).await;

        if effective_action == "archive" {
            match state.store.archive_vm(&vm.id).await {
                Ok(true) => {
                    affected.push(vm.id.clone());
                    reclaimed_disk_bytes = reclaimed_disk_bytes.saturating_add(cand.disk_actual_bytes);
                    reclaimed_mem_snapshot_bytes =
                        reclaimed_mem_snapshot_bytes.saturating_add(cand.mem_snapshot_bytes);
                    emit_event(
                        state,
                        "vm_ttl_archived",
                        json!({
                            "vm_id": vm.id,
                            "project_id": vm.project_id,
                            "owner": vm.owner,
                            "idle_secs": cand.idle_secs,
                            "reclaimed_disk_bytes": cand.disk_actual_bytes,
                            "reclaimed_mem_snapshot_bytes": cand.mem_snapshot_bytes,
                            "background": params.is_background,
                        }),
                    );
                }
                Ok(false) => {
                    errors.push(format!("vm {} is no longer stopped; skipped archive", vm.id));
                }
                Err(e) => {
                    errors.push(format!("archive_vm failed for {}: {e}", vm.id));
                }
            }
        } else {
            match state.store.soft_delete_vm(&vm.id).await {
                Ok(()) => {
                    affected.push(vm.id.clone());
                    reclaimed_disk_bytes = reclaimed_disk_bytes.saturating_add(cand.disk_actual_bytes);
                    reclaimed_mem_snapshot_bytes =
                        reclaimed_mem_snapshot_bytes.saturating_add(cand.mem_snapshot_bytes);
                    emit_event(
                        state,
                        "vm_ttl_reclaimed",
                        json!({
                            "vm_id": vm.id,
                            "project_id": vm.project_id,
                            "owner": vm.owner,
                            "idle_secs": cand.idle_secs,
                            "reclaimed_disk_bytes": cand.disk_actual_bytes,
                            "reclaimed_mem_snapshot_bytes": cand.mem_snapshot_bytes,
                            "background": params.is_background,
                        }),
                    );
                }
                Err(e) => {
                    errors.push(format!("soft_delete_vm failed for {}: {e}", vm.id));
                }
            }
        }
    }

    Ok(TtlSweepReport {
        dry_run: false,
        action: effective_action,
        mode: policy_mode,
        candidates,
        affected,
        reclaimed_disk_bytes,
        reclaimed_mem_snapshot_bytes,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use axum::response::Response;
    use boxd_domain::{
        project::{CacheNamespaceRecord, CacheObjectRecord},
        scheduler::{BuildSemaphore, CostReport, SchedulerPolicy},
        vm::VmRecord,
    };
    use boxd_foundation::{
        cred_proxy::CredentialProxy,
        runtime::{FirecrackerManager, FirecrackerPaths},
        storage::LocalCopyMockBackend,
    };
    use boxd_store::{ApiTokenRecord, BoxdStore};
    use chrono::Duration as ChronoDuration;
    use tokio::sync::broadcast;
    use uuid::Uuid;

    async fn make_test_state(dir: &Path) -> AppState {
        std::fs::create_dir_all(dir).unwrap();
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let storage = Arc::new(LocalCopyMockBackend::new(dir));
        let (events, _) = broadcast::channel(64);
        AppState {
            store,
            storage,
            runtime: None,
            cred_proxy: CredentialProxy::new(),
            policy: SchedulerPolicy::default(),
            build_sem: BuildSemaphore::new(2),
            auth_token: "test-secret".into(),
            events,
            cache_config: crate::cache_routes::S3ProxyConfig::default(),
            s3_backend: crate::cache_routes::S3Client::memory(),
            cache_metrics: Arc::new(crate::cache_routes::CacheProxyMetrics::default()),
        }
    }

    async fn read_json_resp(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    fn scoped_principal(
        id: &str,
        owner: Option<&str>,
        project_id: Option<&str>,
    ) -> AuthPrincipal {
        AuthPrincipal::Scoped(ApiTokenRecord {
            id: id.to_string(),
            label: id.to_string(),
            owner: owner.map(str::to_string),
            project_id: project_id.map(str::to_string),
            allowed_vm_ids: vec![],
            scopes: vec!["*".to_string()],
            expires_at: None,
            revoked_at: None,
            created_at: Utc::now(),
        })
    }

    #[tokio::test]
    async fn quotas_enforcement_and_cost_rbac() {
        let dir = std::env::temp_dir().join(format!("boxd-cost-ttl-test-{}", Uuid::new_v4().simple()));
        let mut state = make_test_state(&dir).await;
        let snap_dir = dir.join("mem-snapshots");
        std::fs::create_dir_all(snap_dir.join("vm-a")).unwrap();
        std::fs::write(snap_dir.join("vm-a").join("mem.bin.zst"), vec![7u8; 2048]).unwrap();
        let mut fc_paths = FirecrackerPaths::default();
        fc_paths.mem_snapshot_dir = snap_dir;
        state.runtime = Some(FirecrackerManager::new(fc_paths));
        let now = Utc::now();

        let vol1 = state.storage.create_base_volume("vm-a", 1).await.unwrap();
        let vol2 = state.storage.create_base_volume("vm-b", 1).await.unwrap();
        std::fs::write(&vol1.path, vec![1u8; 4096]).unwrap();
        std::fs::write(&vol2.path, vec![2u8; 8192]).unwrap();

        state
            .store
            .insert_vm(&VmRecord {
                id: "vm-a".into(),
                name: "vm-a".into(),
                project_id: "proj-a".into(),
                branch: "main".into(),
                state: VmState::Running,
                fork_of: None,
                vcpus: 2,
                mem_mib: 2048,
                volume_path: Some(vol1.path.to_string_lossy().to_string()),
                image: None,
                owner: Some("alice".into()),
                labels: BTreeMap::new(),
                created_by: Some("tok-a".into()),
                token_id: Some("tok-a".into()),
                accumulated_runtime_secs: 60,
                stopped_ttl_secs: None,
                archived_at: None,
                ttl_protected: false,
                last_active_at: now,
                last_started_at: now - ChronoDuration::seconds(30),
                created_at: now,
            })
            .await
            .unwrap();

        state
            .store
            .insert_vm(&VmRecord {
                id: "vm-b".into(),
                name: "vm-b".into(),
                project_id: "proj-b".into(),
                branch: "main".into(),
                state: VmState::Stopped,
                fork_of: None,
                vcpus: 2,
                mem_mib: 2048,
                volume_path: Some(vol2.path.to_string_lossy().to_string()),
                image: None,
                owner: Some("bob".into()),
                labels: BTreeMap::new(),
                created_by: Some("tok-b".into()),
                token_id: Some("tok-b".into()),
                accumulated_runtime_secs: 120,
                stopped_ttl_secs: None,
                archived_at: None,
                ttl_protected: false,
                last_active_at: now,
                last_started_at: now,
                created_at: now,
            })
            .await
            .unwrap();

        state
            .store
            .upsert_cache_object(&CacheObjectRecord {
                object_key: "projects/proj-a/branches/feat/obj1".into(),
                bucket: "boxd-sccache".into(),
                namespace_id: Some("ns-a".into()),
                project_id: Some("proj-a".into()),
                branch: Some("feat".into()),
                owner: Some("alice".into()),
                token_id: Some("tok-a".into()),
                size_bytes: 4096,
                protected: false,
                last_accessed_at: now,
                created_at: now,
            })
            .await
            .unwrap();

        // Scoped token cannot upsert or delete quotas
        let tok_a = scoped_principal("tok-a", Some("alice"), Some("proj-a"));
        let resp = upsert_quota(
            State(state.clone()),
            Extension(tok_a.clone()),
            Json(UpsertQuotaRequest {
                scope_type: "project".into(),
                scope_id: "proj-a".into(),
                max_vms: Some(1),
                max_running_vms: Some(1),
                max_disk_bytes: None,
                max_runtime_secs: None,
                max_cache_bytes: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Admin upserts quota for proj-a
        let resp = upsert_quota(
            State(state.clone()),
            Extension(AuthPrincipal::Admin),
            Json(UpsertQuotaRequest {
                scope_type: "project".into(),
                scope_id: "proj-a".into(),
                max_vms: Some(1),
                max_running_vms: Some(1),
                max_disk_bytes: None,
                max_runtime_secs: None,
                max_cache_bytes: Some(1024),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);

        // Enforce quota returns 429 quota_exceeded
        let err = enforce_vm_quotas(&state, "proj-a", Some("alice"), Some("tok-a"), 1, 1, 0)
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(err.1["error"], "quota_exceeded");

        // Admin sees both projects/owners/tokens in /v1/costs with runtime, disk, mem snapshot & cache
        let (st, admin_costs) = read_json_resp(
            get_costs(
                State(state.clone()),
                Extension(AuthPrincipal::Admin),
                Query(CostsQuery::default()),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let parsed: CostReport = serde_json::from_value(admin_costs.clone()).unwrap();
        assert_eq!(parsed.totals.vm_count, 2);
        assert_eq!(parsed.by_project.len(), 2);
        assert_eq!(parsed.by_owner.len(), 2);
        assert_eq!(parsed.by_token.len(), 2);
        assert!(parsed.totals.runtime_secs >= 205, "expected >= 205s runtime, got {}", parsed.totals.runtime_secs);
        assert!(parsed.totals.disk_actual_bytes > 0);
        assert_eq!(parsed.totals.disk_apparent_bytes, 4096 + 8192);
        assert_eq!(parsed.totals.mem_snapshot_bytes, 2048);
        assert_eq!(parsed.totals.cache_bytes, 4096);
        assert!(admin_costs["disk_accounting_note"].is_string());

        let alice_summary = parsed.by_owner.iter().find(|o| o.scope_id == "alice").unwrap();
        assert!(alice_summary.runtime_secs >= 85);
        assert_eq!(alice_summary.mem_snapshot_bytes, 2048);
        assert_eq!(alice_summary.cache_bytes, 4096);
        let tok_a_summary = parsed.by_token.iter().find(|t| t.scope_id == "tok-a").unwrap();
        assert_eq!(tok_a_summary.vm_count, 1);
        assert_eq!(tok_a_summary.cache_bytes, 4096);

        // Scoped token sees only proj-a/alice and gets 403 on cross-scope queries
        let (st, scoped_costs) = read_json_resp(
            get_costs(
                State(state.clone()),
                Extension(tok_a.clone()),
                Query(CostsQuery::default()),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let scoped_report: CostReport = serde_json::from_value(scoped_costs).unwrap();
        assert_eq!(scoped_report.totals.vm_count, 1);
        assert_eq!(scoped_report.totals.cache_bytes, 4096);
        assert_eq!(scoped_report.totals.mem_snapshot_bytes, 2048);
        assert_eq!(scoped_report.by_project[0].scope_id, "proj-a");
        assert!(scoped_report.by_project[0]
            .quota_exceeded
            .contains(&"max_cache_bytes".to_string()));

        let (st, _) = read_json_resp(
            get_costs(
                State(state.clone()),
                Extension(tok_a.clone()),
                Query(CostsQuery {
                    token_id: Some("tok-b".into()),
                    ..Default::default()
                }),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _) = read_json_resp(
            get_costs(
                State(state.clone()),
                Extension(tok_a.clone()),
                Query(CostsQuery {
                    project_id: Some("proj-b".into()),
                    ..Default::default()
                }),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _) = read_json_resp(
            get_costs(
                State(state.clone()),
                Extension(tok_a.clone()),
                Query(CostsQuery {
                    owner: Some("bob".into()),
                    ..Default::default()
                }),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Delete quota works for admin
        let (st, _) = read_json_resp(
            delete_quota(
                State(state.clone()),
                Extension(AuthPrincipal::Admin),
                AxumPath(("project".into(), "proj-a".into())),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(enforce_vm_quotas(&state, "proj-a", Some("alice"), Some("tok-a"), 1, 1, 0)
            .await
            .is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn safe_ttl_sweep_preserves_legacy_and_protected_vms_and_archives_or_reclaims() {
        let dir = std::env::temp_dir().join(format!("boxd-ttl-sweep-test-{}", Uuid::new_v4().simple()));
        let state = make_test_state(&dir).await;
        let now = Utc::now();
        let old = now - ChronoDuration::seconds(1200);

        let v_leg = state.storage.create_base_volume("vm-legacy", 1).await.unwrap();
        let v_opt = state.storage.create_base_volume("vm-optin", 1).await.unwrap();
        let v_prot = state.storage.create_base_volume("vm-prot", 1).await.unwrap();
        let v_rec = state.storage.create_base_volume("vm-reclaim", 1).await.unwrap();

        for (id, vol, ttl, prot) in [
            ("vm-legacy", &v_leg, None, false),
            ("vm-optin", &v_opt, Some(300), false),
            ("vm-prot", &v_prot, Some(300), true),
            ("vm-reclaim", &v_rec, None, false),
        ] {
            state
                .store
                .insert_vm(&VmRecord {
                    id: id.into(),
                    name: id.into(),
                    project_id: "proj-ttl".into(),
                    branch: "feat".into(),
                    state: VmState::Stopped,
                    fork_of: None,
                    vcpus: 2,
                    mem_mib: 1024,
                    volume_path: Some(vol.path.to_string_lossy().to_string()),
                    image: None,
                    owner: Some("alice".into()),
                    labels: BTreeMap::new(),
                    created_by: None,
                    token_id: None,
                    accumulated_runtime_secs: 0,
                    stopped_ttl_secs: ttl,
                    archived_at: None,
                    ttl_protected: prot,
                    last_active_at: old,
                    last_started_at: old,
                    created_at: old,
                })
                .await
                .unwrap();
        }

        // Register cache namespace & cred_proxy binding for vm-optin
        state
            .cred_proxy
            .register(
                "cap_optin",
                "vm-optin",
                "gh",
                "secret",
                CredentialProxy::default_github_hosts(),
            )
            .await;
        state
            .store
            .insert_cache_namespace(&CacheNamespaceRecord {
                id: "ns-optin".into(),
                project_id: "proj-ttl".into(),
                branch: "feat".into(),
                prefix: "projects/proj-ttl/branches/feat/".into(),
                vm_id: Some("vm-optin".into()),
                owner: Some("alice".into()),
                token_id: None,
                access_key: "bxc_optin".into(),
                secret_key: "sec_optin".into(),
                writable: true,
                allow_protected_write: false,
                fallback_prefixes: vec![],
                max_bytes: None,
                revoked_at: None,
                created_at: now,
            })
            .await
            .unwrap();

        // Background sweep in default mode ("off"): ONLY vm-optin is archived; vm-legacy, vm-prot, vm-reclaim untouched
        let report = run_ttl_sweep(&state, TtlSweepParams::background("off", 60))
            .await
            .unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.affected, vec!["vm-optin"]);
        assert!(!v_opt.path.exists());
        assert!(v_leg.path.exists());
        assert!(v_prot.path.exists());
        assert!(v_rec.path.exists());

        let opt_after = state.store.get_vm("vm-optin").await.unwrap().unwrap();
        assert_eq!(opt_after.state, VmState::Archived);
        assert!(opt_after.volume_path.is_none());
        assert!(opt_after.archived_at.is_some());
        assert!(state
            .store
            .find_active_cache_namespace_by_access_key("bxc_optin")
            .await
            .unwrap()
            .is_none());

        // Explicit admin reclaim for vm-reclaim
        let (st, sweep_val) = read_json_resp(
            admin_ttl_sweep(
                State(state.clone()),
                Extension(AuthPrincipal::Admin),
                Some(Json(AdminTtlSweepRequest {
                    dry_run: false,
                    ttl_secs: 600,
                    action: "reclaim".into(),
                    vm_ids: Some(vec!["vm-reclaim".into()]),
                    owner: None,
                    project_id: None,
                    label: None,
                })),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(sweep_val["affected"], json!(["vm-reclaim"]));
        assert!(!v_rec.path.exists());
        let rec_after = state.store.get_vm("vm-reclaim").await.unwrap().unwrap();
        assert_eq!(rec_after.state, VmState::Deleted);

        // set_vm_ttl updates protection and stopped_ttl_secs cleanly
        let (st, ttl_val) = read_json_resp(
            set_vm_ttl(
                State(state.clone()),
                Extension(AuthPrincipal::Admin),
                HeaderMap::new(),
                AxumPath("vm-legacy".into()),
                Json(SetVmTtlRequest {
                    stopped_ttl_secs: Some(Some(1800)),
                    ttl_protected: Some(true),
                }),
            )
            .await
            .into_response(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ttl_val["stopped_ttl_secs"], 1800);
        assert_eq!(ttl_val["ttl_protected"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
