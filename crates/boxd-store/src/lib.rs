use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::{Context, Result};
use boxd_domain::{
    project::{CacheNamespaceRecord, CacheObjectRecord, CacheScopeStats, CacheStats},
    scheduler::{
        CostReport, QuotaRecord, QuotaScopeType, QuotaViolation, ScopeCostSummary, VmStateCounts,
    },
    vm::{VmRecord, VmState},
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool, sqlite::SqlitePoolOptions};
use thiserror::Error;

const MAX_EXEC_LOG_BYTES: usize = 64 * 1024;
const MAX_EXEC_LOGS_PER_VM: i64 = 200;
const MAX_EXEC_TASKS_PER_VM: i64 = 200;
const MAX_VM_EVENTS_PER_VM: i64 = 500;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("idempotency key conflict")]
    IdempotencyConflict,
    #[error("vm name already exists")]
    NameConflict,
    #[error("operation conflict on resource")]
    OperationConflict,
    #[error("not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecTaskRecord {
    pub id: String,
    pub vm_id: String,
    pub exec_id: String,
    pub command: String,
    pub is_build: bool,
    pub status: String, // queued | running | succeeded | failed | timed_out | cancelled
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_total_bytes: i64,
    pub stderr_total_bytes: i64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub timing: Option<serde_json::Value>,
    #[serde(default)]
    pub sccache: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecLogRecord {
    pub id: i64,
    pub vm_id: String,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub id: String,
    pub vm_or_project_id: String,
    pub name: String,
    pub backend: String,
    pub handle_path: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiTokenRecord {
    pub id: String,
    pub label: String,
    pub owner: Option<String>,
    pub project_id: Option<String>,
    pub allowed_vm_ids: Vec<String>,
    pub scopes: Vec<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmEventRecord {
    pub id: i64,
    pub vm_id: String,
    pub kind: String,
    pub message: String,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoTemplateRecord {
    pub id: String,
    pub repo_url: String,
    pub git_ref: String,
    pub resolved_commit: Option<String>,
    pub snapshot_path: String,
    pub status: String, // building | ready | failed
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectCounterRecord {
    pub project_id: String,
    pub name: String,
    pub value: i64,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: String,
    pub idempotency_key: Option<String>,
    pub request_hash: String,
    pub resource_id: String,
    pub kind: String,
    pub status: String,
    pub result_json: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct BoxdStore {
    pool: SqlitePool,
}

impl BoxdStore {
    pub async fn connect(database_url: &str) -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect(database_url)
            .await
            .with_context(|| format!("failed to open sqlite db: {database_url}"))?;
        // Enable WAL + larger busy_timeout/page-cache/mmap so concurrent control-plane/stats reads
        // and high-frequency exec_logs writes do not stall requests (Issue #5, C1).
        for pragma in [
            "PRAGMA journal_mode = WAL;",
            "PRAGMA synchronous = NORMAL;",
            "PRAGMA busy_timeout = 15000;",
            "PRAGMA cache_size = -65536;",
            "PRAGMA temp_store = MEMORY;",
            "PRAGMA mmap_size = 268435456;",
        ] {
            let _ = sqlx::query(pragma).execute(&pool).await;
        }
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    pub async fn migrate(&self) -> Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                repo_url TEXT NOT NULL,
                spec_toml TEXT NOT NULL,
                last_fingerprint TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS vms (
                id TEXT PRIMARY KEY,
                name TEXT UNIQUE NOT NULL,
                project_id TEXT NOT NULL,
                branch TEXT NOT NULL,
                state TEXT NOT NULL,
                fork_of TEXT,
                vcpus INTEGER NOT NULL,
                mem_mib INTEGER NOT NULL,
                volume_path TEXT,
                image TEXT,
                owner TEXT,
                labels_json TEXT NOT NULL DEFAULT '{}',
                created_by TEXT,
                token_id TEXT,
                accumulated_runtime_secs INTEGER NOT NULL DEFAULT 0,
                stopped_ttl_secs INTEGER,
                archived_at TEXT,
                ttl_protected INTEGER NOT NULL DEFAULT 0,
                last_active_at TEXT NOT NULL,
                last_started_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS snapshots (
                id TEXT PRIMARY KEY,
                vm_or_project_id TEXT NOT NULL,
                name TEXT NOT NULL,
                backend TEXT NOT NULL,
                handle_path TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS operations (
                id TEXT PRIMARY KEY,
                idempotency_key TEXT UNIQUE,
                request_hash TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                result_json TEXT,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS exec_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                vm_id TEXT NOT NULL,
                command TEXT NOT NULL,
                exit_code INTEGER NOT NULL,
                stdout TEXT NOT NULL,
                stderr TEXT NOT NULL,
                duration_ms INTEGER NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_exec_logs_vm ON exec_logs(vm_id, id DESC);
            CREATE TABLE IF NOT EXISTS activity_leases (
                vm_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                PRIMARY KEY (vm_id, task_id)
            );
            CREATE TABLE IF NOT EXISTS exec_tasks (
                id TEXT PRIMARY KEY,
                vm_id TEXT NOT NULL,
                exec_id TEXT NOT NULL,
                command TEXT NOT NULL,
                is_build INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                exit_code INTEGER,
                stdout TEXT NOT NULL DEFAULT '',
                stderr TEXT NOT NULL DEFAULT '',
                stdout_total_bytes INTEGER NOT NULL DEFAULT 0,
                stderr_total_bytes INTEGER NOT NULL DEFAULT 0,
                stdout_truncated INTEGER NOT NULL DEFAULT 0,
                stderr_truncated INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_exec_tasks_vm ON exec_tasks(vm_id, created_at DESC);
            CREATE TABLE IF NOT EXISTS api_tokens (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                token_hash TEXT UNIQUE NOT NULL,
                owner TEXT,
                project_id TEXT,
                allowed_vm_ids_json TEXT NOT NULL DEFAULT '[]',
                scopes_json TEXT NOT NULL DEFAULT '["*"]',
                expires_at TEXT,
                revoked_at TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_api_tokens_hash ON api_tokens(token_hash);
            CREATE TABLE IF NOT EXISTS project_counters (
                project_id TEXT NOT NULL,
                name TEXT NOT NULL,
                value INTEGER NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (project_id, name)
            );
            CREATE TABLE IF NOT EXISTS vm_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                vm_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                message TEXT NOT NULL,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_vm_events_vm ON vm_events(vm_id, id DESC);
            CREATE TABLE IF NOT EXISTS repo_templates (
                id TEXT PRIMARY KEY,
                repo_url TEXT NOT NULL,
                git_ref TEXT NOT NULL,
                resolved_commit TEXT,
                snapshot_path TEXT NOT NULL,
                status TEXT NOT NULL,
                error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(repo_url, git_ref)
            );
            CREATE TABLE IF NOT EXISTS cache_namespaces (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                branch TEXT NOT NULL,
                prefix TEXT NOT NULL,
                vm_id TEXT,
                owner TEXT,
                token_id TEXT,
                access_key TEXT UNIQUE NOT NULL,
                secret_key TEXT NOT NULL,
                writable INTEGER NOT NULL DEFAULT 1,
                allow_protected_write INTEGER NOT NULL DEFAULT 0,
                fallback_prefixes_json TEXT NOT NULL DEFAULT '[]',
                max_bytes INTEGER,
                revoked_at TEXT,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cache_ns_proj_branch ON cache_namespaces(project_id, branch);
            CREATE INDEX IF NOT EXISTS idx_cache_ns_vm ON cache_namespaces(vm_id);
            CREATE INDEX IF NOT EXISTS idx_cache_ns_ak ON cache_namespaces(access_key);
            CREATE TABLE IF NOT EXISTS cache_objects (
                object_key TEXT PRIMARY KEY,
                bucket TEXT NOT NULL,
                namespace_id TEXT,
                project_id TEXT,
                branch TEXT,
                owner TEXT,
                token_id TEXT,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                protected INTEGER NOT NULL DEFAULT 0,
                last_accessed_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cache_objects_lru ON cache_objects(protected, last_accessed_at ASC, created_at ASC);
            CREATE INDEX IF NOT EXISTS idx_cache_objects_ns ON cache_objects(namespace_id, last_accessed_at ASC);
            CREATE INDEX IF NOT EXISTS idx_cache_objects_proj ON cache_objects(project_id, owner, token_id);
            CREATE TABLE IF NOT EXISTS quotas (
                scope_type TEXT NOT NULL,
                scope_id TEXT NOT NULL,
                max_vms INTEGER,
                max_running_vms INTEGER,
                max_disk_bytes INTEGER,
                max_runtime_secs INTEGER,
                max_cache_bytes INTEGER,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (scope_type, scope_id)
            );
            "#,
        )
        .execute(&self.pool)
        .await?;
        // Safe idempotent column additions for existing databases upgraded from v2.0-v2.7.
        for col_sql in [
            "ALTER TABLE exec_tasks ADD COLUMN stdout_total_bytes INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stderr_total_bytes INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stdout_truncated INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stderr_truncated INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stats_json TEXT",
            "ALTER TABLE vms ADD COLUMN owner TEXT",
            "ALTER TABLE vms ADD COLUMN labels_json TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE vms ADD COLUMN created_by TEXT",
            "ALTER TABLE vms ADD COLUMN token_id TEXT",
            "ALTER TABLE vms ADD COLUMN image TEXT",
            "ALTER TABLE vms ADD COLUMN accumulated_runtime_secs INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE vms ADD COLUMN stopped_ttl_secs INTEGER",
            "ALTER TABLE vms ADD COLUMN archived_at TEXT",
            "ALTER TABLE vms ADD COLUMN ttl_protected INTEGER NOT NULL DEFAULT 0",
        ] {
            let _ = sqlx::query(col_sql).execute(&self.pool).await;
        }
        Ok(())
    }

    pub async fn upsert_project(&self, id: &str, repo_url: &str, spec_toml: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO projects (id, repo_url, spec_toml, updated_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(id) DO UPDATE SET
                repo_url = excluded.repo_url,
                spec_toml = excluded.spec_toml,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(id)
        .bind(repo_url)
        .bind(spec_toml)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_project_toml(&self, id: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT spec_toml FROM projects WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get("spec_toml")))
    }

    pub async fn update_project_fingerprint(&self, id: &str, fingerprint: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE projects SET last_fingerprint = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(fingerprint)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_projects(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let rows = sqlx::query("SELECT id, repo_url, last_fingerprint FROM projects ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("id"), r.get("repo_url"), r.get("last_fingerprint")))
            .collect())
    }

    pub async fn insert_vm(&self, vm: &VmRecord) -> Result<(), StoreError> {
        let labels_json = serde_json::to_string(&vm.labels).unwrap_or_else(|_| "{}".to_string());
        let res = sqlx::query(
            r#"
            INSERT INTO vms (
                id, name, project_id, branch, state, fork_of,
                vcpus, mem_mib, volume_path, image, owner, labels_json, created_by, token_id,
                accumulated_runtime_secs, stopped_ttl_secs, archived_at, ttl_protected,
                last_active_at, last_started_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
            "#,
        )
        .bind(&vm.id)
        .bind(&vm.name)
        .bind(&vm.project_id)
        .bind(&vm.branch)
        .bind(vm.state.as_str())
        .bind(&vm.fork_of)
        .bind(i64::from(vm.vcpus))
        .bind(i64::from(vm.mem_mib))
        .bind(&vm.volume_path)
        .bind(&vm.image)
        .bind(&vm.owner)
        .bind(&labels_json)
        .bind(&vm.created_by)
        .bind(&vm.token_id)
        .bind(vm.accumulated_runtime_secs)
        .bind(vm.stopped_ttl_secs)
        .bind(vm.archived_at.map(|d| d.to_rfc3339()))
        .bind(if vm.ttl_protected { 1i64 } else { 0i64 })
        .bind(vm.last_active_at.to_rfc3339())
        .bind(vm.last_started_at.to_rfc3339())
        .bind(vm.created_at.to_rfc3339())
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("UNIQUE constraint failed: vms.name") {
                    Err(StoreError::NameConflict)
                } else {
                    Err(StoreError::Other(e.into()))
                }
            }
        }
    }

    /// Updates `last_active_at` to keep active VMs from being prematurely suspended (B1/B10).
    pub async fn touch_vm_active(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE vms SET last_active_at = ?1 WHERE id = ?2")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Soft-deletes a VM, atomically accumulates any running duration, and renames its unique `name`
    /// so the original name can be reused (B7).
    pub async fn soft_delete_vm(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let archived_suffix = format!("__del_{id}");
        sqlx::query(
            r#"
            UPDATE vms
            SET accumulated_runtime_secs = CASE
                    WHEN state = 'running' THEN accumulated_runtime_secs + MAX(0, CAST(strftime('%s', ?2) - strftime('%s', COALESCE(last_started_at, ?2)) AS INTEGER))
                    ELSE accumulated_runtime_secs
                END,
                state = 'deleted',
                name = name || ?1,
                last_active_at = ?2
            WHERE id = ?3
            "#,
        )
        .bind(&archived_suffix)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_vm(&self, id_or_name: &str) -> Result<Option<VmRecord>> {
        let row = sqlx::query("SELECT * FROM vms WHERE id = ?1 OR name = ?1")
            .bind(id_or_name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_vm))
    }

    pub async fn list_vms(&self) -> Result<Vec<VmRecord>> {
        let rows = sqlx::query("SELECT * FROM vms WHERE state != 'deleted' ORDER BY created_at DESC")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_vm).collect())
    }

    pub async fn list_all_vms(&self, include_deleted: bool) -> Result<Vec<VmRecord>> {
        if !include_deleted {
            return self.list_vms().await;
        }
        let rows = sqlx::query("SELECT * FROM vms ORDER BY created_at DESC")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_vm).collect())
    }

    /// Transitions a VM's state while atomically accumulating running runtime seconds whenever
    /// leaving (or re-starting from) `state = 'running'`.
    pub async fn update_vm_state(&self, id: &str, state: VmState, touch_started: bool) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        if touch_started {
            sqlx::query(
                r#"
                UPDATE vms
                SET accumulated_runtime_secs = CASE
                        WHEN state = 'running' THEN accumulated_runtime_secs + MAX(0, CAST(strftime('%s', ?2) - strftime('%s', COALESCE(last_started_at, ?2)) AS INTEGER))
                        ELSE accumulated_runtime_secs
                    END,
                    state = ?1,
                    last_active_at = ?2,
                    last_started_at = ?2
                WHERE id = ?3
                "#,
            )
            .bind(state.as_str())
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                r#"
                UPDATE vms
                SET accumulated_runtime_secs = CASE
                        WHEN state = 'running' THEN accumulated_runtime_secs + MAX(0, CAST(strftime('%s', ?2) - strftime('%s', COALESCE(last_started_at, ?2)) AS INTEGER))
                        ELSE accumulated_runtime_secs
                    END,
                    state = ?1,
                    last_active_at = ?2
                WHERE id = ?3
                "#,
            )
            .bind(state.as_str())
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Marks a stopped VM as `archived`, records `archived_at`, and clears `volume_path = NULL`.
    pub async fn archive_vm(&self, id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            r#"
            UPDATE vms
            SET state = 'archived',
                archived_at = ?1,
                volume_path = NULL,
                last_active_at = ?1
            WHERE id = ?2 AND state = 'stopped'
            "#,
        )
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn set_vm_ttl(
        &self,
        vm_id: &str,
        stopped_ttl_secs: Option<i64>,
        ttl_protected: bool,
    ) -> Result<Option<VmRecord>> {
        sqlx::query(
            "UPDATE vms SET stopped_ttl_secs = ?1, ttl_protected = ?2 WHERE id = ?3 AND state != 'deleted'",
        )
        .bind(stopped_ttl_secs)
        .bind(if ttl_protected { 1i64 } else { 0i64 })
        .bind(vm_id)
        .execute(&self.pool)
        .await?;
        self.get_vm(vm_id).await
    }

    /// Lists `stopped` VMs eligible for automatic TTL archive/reclaim.
    /// Guarantees existing VMs with `stopped_ttl_secs = NULL` are NEVER selected when
    /// `global_ttl_secs <= 0` (`BOXD_STOPPED_TTL_MODE=off`) or before `grace_cutoff`.
    pub async fn list_ttl_candidates(
        &self,
        now: DateTime<Utc>,
        global_ttl_secs: i64,
        grace_cutoff: Option<DateTime<Utc>>,
    ) -> Result<Vec<VmRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM vms WHERE state = 'stopped' AND ttl_protected = 0 ORDER BY last_active_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let active_leases = self.active_lease_expiries(now).await?;
        let mut out = Vec::new();
        for row in rows {
            let vm = row_to_vm(row);
            if active_leases.contains_key(&vm.id) {
                continue;
            }
            let idle_secs = now.signed_duration_since(vm.last_active_at).num_seconds();
            let eligible = match vm.stopped_ttl_secs {
                Some(per_vm_ttl) if per_vm_ttl > 0 => idle_secs >= per_vm_ttl,
                Some(_) => false,
                None => {
                    if global_ttl_secs <= 0 {
                        false
                    } else if let Some(cutoff) = grace_cutoff {
                        vm.created_at >= cutoff && idle_secs >= global_ttl_secs
                    } else {
                        idle_secs >= global_ttl_secs
                    }
                }
            };
            if eligible {
                out.push(vm);
            }
        }
        Ok(out)
    }

    /// Lists `stopped` VMs eligible for an explicit admin TTL sweep with an explicit `ttl_secs` threshold.
    /// Still strictly respects `ttl_protected = 0` and active `activity_leases`.
    pub async fn list_admin_ttl_candidates(
        &self,
        now: DateTime<Utc>,
        ttl_secs: i64,
    ) -> Result<Vec<VmRecord>> {
        let threshold = ttl_secs.max(0);
        let rows = sqlx::query(
            "SELECT * FROM vms WHERE state = 'stopped' AND ttl_protected = 0 ORDER BY last_active_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        let active_leases = self.active_lease_expiries(now).await?;
        let mut out = Vec::new();
        for row in rows {
            let vm = row_to_vm(row);
            if active_leases.contains_key(&vm.id) {
                continue;
            }
            let idle_secs = now.signed_duration_since(vm.last_active_at).num_seconds();
            if idle_secs >= threshold {
                out.push(vm);
            }
        }
        Ok(out)
    }

    pub async fn update_vm_volume(&self, id: &str, volume_path: &str) -> Result<()> {
        sqlx::query("UPDATE vms SET volume_path = ?1 WHERE id = ?2")
            .bind(volume_path)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn insert_snapshot(&self, snap: &SnapshotRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO snapshots (id, vm_or_project_id, name, backend, handle_path, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
        )
        .bind(&snap.id)
        .bind(&snap.vm_or_project_id)
        .bind(&snap.name)
        .bind(&snap.backend)
        .bind(&snap.handle_path)
        .bind(snap.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_latest_snapshot(&self, vm_or_project_id: &str) -> Result<Option<SnapshotRecord>> {
        let row = sqlx::query(
            "SELECT * FROM snapshots WHERE vm_or_project_id = ?1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(vm_or_project_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SnapshotRecord {
            id: r.get("id"),
            vm_or_project_id: r.get("vm_or_project_id"),
            name: r.get("name"),
            backend: r.get("backend"),
            handle_path: r.get("handle_path"),
            created_at: parse_ts(r.get("created_at")),
        }))
    }

    pub async fn get_snapshot_by_name(&self, vm_or_project_id: &str, name: &str) -> Result<Option<SnapshotRecord>> {
        let row = sqlx::query(
            "SELECT * FROM snapshots WHERE vm_or_project_id = ?1 AND name = ?2 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(vm_or_project_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SnapshotRecord {
            id: r.get("id"),
            vm_or_project_id: r.get("vm_or_project_id"),
            name: r.get("name"),
            backend: r.get("backend"),
            handle_path: r.get("handle_path"),
            created_at: parse_ts(r.get("created_at")),
        }))
    }

    pub async fn list_snapshots(&self, vm_or_project_id: &str) -> Result<Vec<SnapshotRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM snapshots WHERE vm_or_project_id = ?1 ORDER BY created_at DESC",
        )
        .bind(vm_or_project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| SnapshotRecord {
                id: r.get("id"),
                vm_or_project_id: r.get("vm_or_project_id"),
                name: r.get("name"),
                backend: r.get("backend"),
                handle_path: r.get("handle_path"),
                created_at: parse_ts(r.get("created_at")),
            })
            .collect())
    }

    pub async fn upsert_activity_lease(&self, vm_id: &str, task_id: &str, ttl_seconds: i64) -> Result<DateTime<Utc>> {
        let clamped = ttl_seconds.clamp(30, 3600);
        let expires = Utc::now() + ChronoDuration::seconds(clamped);
        sqlx::query(
            r#"
            INSERT INTO activity_leases (vm_id, task_id, expires_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(vm_id, task_id) DO UPDATE SET expires_at = excluded.expires_at
            "#,
        )
        .bind(vm_id)
        .bind(task_id)
        .bind(expires.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(expires)
    }

    pub async fn has_active_lease(&self, vm_id: &str, now: DateTime<Utc>) -> Result<bool> {
        let rows = sqlx::query("SELECT expires_at FROM activity_leases WHERE vm_id = ?1")
            .bind(vm_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .any(|r| parse_ts(r.get::<String, _>("expires_at")) > now))
    }

    /// Returns a map of `vm_id -> latest active lease expiry` for all unexpired leases (v2.6).
    pub async fn active_lease_expiries(
        &self,
        now: DateTime<Utc>,
    ) -> Result<std::collections::HashMap<String, DateTime<Utc>>> {
        let rows = sqlx::query("SELECT vm_id, expires_at FROM activity_leases")
            .fetch_all(&self.pool)
            .await?;
        let mut map: std::collections::HashMap<String, DateTime<Utc>> = std::collections::HashMap::new();
        for r in rows {
            let exp = parse_ts(r.get::<String, _>("expires_at"));
            if exp <= now {
                continue;
            }
            let vm_id: String = r.get("vm_id");
            map.entry(vm_id)
                .and_modify(|cur| {
                    if exp > *cur {
                        *cur = exp;
                    }
                })
                .or_insert(exp);
        }
        Ok(map)
    }

    /// Checks 7-day idempotency key; returns existing operation if matching hash,
    /// or `StoreError::IdempotencyConflict` if the same key is reused with different parameters.
    pub async fn find_idempotent_operation(
        &self,
        key: &str,
        request_hash: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM operations WHERE idempotency_key = ?1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| StoreError::Other(e.into()))?;
        let Some(r) = row else {
            return Ok(None);
        };
        let created_at = parse_ts(r.get::<String, _>("created_at"));
        if Utc::now().signed_duration_since(created_at) > ChronoDuration::days(7) {
            return Ok(None);
        }
        let stored_hash: String = r.get("request_hash");
        if stored_hash != request_hash {
            return Err(StoreError::IdempotencyConflict);
        }
        Ok(Some(OperationRecord {
            id: r.get("id"),
            idempotency_key: r.get("idempotency_key"),
            request_hash: stored_hash,
            resource_id: r.get("resource_id"),
            kind: r.get("kind"),
            status: r.get("status"),
            result_json: r.get("result_json"),
            created_at,
        }))
    }

    pub async fn insert_operation(&self, op: &OperationRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO operations (
                id, idempotency_key, request_hash, resource_id, kind, status, result_json, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
        )
        .bind(&op.id)
        .bind(&op.idempotency_key)
        .bind(&op.request_hash)
        .bind(&op.resource_id)
        .bind(&op.kind)
        .bind(&op.status)
        .bind(&op.result_json)
        .bind(op.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_operation(&self, id: &str) -> Result<Option<OperationRecord>> {
        let row = sqlx::query("SELECT * FROM operations WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| OperationRecord {
            id: r.get("id"),
            idempotency_key: r.get("idempotency_key"),
            request_hash: r.get("request_hash"),
            resource_id: r.get("resource_id"),
            kind: r.get("kind"),
            status: r.get("status"),
            result_json: r.get("result_json"),
            created_at: parse_ts(r.get("created_at")),
        }))
    }

    pub async fn update_operation_status(
        &self,
        id: &str,
        status: &str,
        result_json: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE operations SET status = ?1, result_json = ?2 WHERE id = ?3")
            .bind(status)
            .bind(result_json)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Persists an exec log capped at 64 KiB stdout/stderr and retains only the latest 200 entries per VM.
    pub async fn record_exec_log(
        &self,
        vm_id: &str,
        command: &str,
        exit_code: i32,
        stdout: &str,
        stderr: &str,
        duration_ms: i64,
    ) -> Result<i64> {
        let out_cap = truncate_utf8(stdout, MAX_EXEC_LOG_BYTES);
        let err_cap = truncate_utf8(stderr, MAX_EXEC_LOG_BYTES);
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            r#"
            INSERT INTO exec_logs (vm_id, command, exit_code, stdout, stderr, duration_ms, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
        )
        .bind(vm_id)
        .bind(command)
        .bind(exit_code)
        .bind(out_cap)
        .bind(err_cap)
        .bind(duration_ms)
        .bind(now)
        .execute(&self.pool)
        .await?;

        // Index-backed cutoff prune (Issue #5): avoids full-table `NOT IN` scans under lock.
        if let Some(cutoff_row) = sqlx::query(
            "SELECT id FROM exec_logs WHERE vm_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
        )
        .bind(vm_id)
        .bind(MAX_EXEC_LOGS_PER_VM)
        .fetch_optional(&self.pool)
        .await?
        {
            let cutoff_id: i64 = cutoff_row.get("id");
            sqlx::query("DELETE FROM exec_logs WHERE vm_id = ?1 AND id <= ?2")
                .bind(vm_id)
                .bind(cutoff_id)
                .execute(&self.pool)
                .await?;
        }

        // Keep VM activity timestamp fresh on every recorded exec (fixes B1 premature suspend).
        let _ = self.touch_vm_active(vm_id).await;

        Ok(res.last_insert_rowid())
    }

    pub async fn insert_exec_task(&self, task: &ExecTaskRecord) -> Result<()> {
        let out_total = task.stdout.len() as i64;
        let err_total = task.stderr.len() as i64;
        let out_trunc = out_total > MAX_EXEC_LOG_BYTES as i64;
        let err_trunc = err_total > MAX_EXEC_LOG_BYTES as i64;
        sqlx::query(
            r#"
            INSERT INTO exec_tasks (
                id, vm_id, exec_id, command, is_build, status, exit_code,
                stdout, stderr, stdout_total_bytes, stderr_total_bytes, stdout_truncated, stderr_truncated,
                duration_ms, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
            "#,
        )
        .bind(&task.id)
        .bind(&task.vm_id)
        .bind(&task.exec_id)
        .bind(&task.command)
        .bind(if task.is_build { 1i64 } else { 0i64 })
        .bind(&task.status)
        .bind(task.exit_code.map(i64::from))
        .bind(truncate_utf8(&task.stdout, MAX_EXEC_LOG_BYTES))
        .bind(truncate_utf8(&task.stderr, MAX_EXEC_LOG_BYTES))
        .bind(out_total)
        .bind(err_total)
        .bind(if out_trunc { 1i64 } else { 0i64 })
        .bind(if err_trunc { 1i64 } else { 0i64 })
        .bind(task.duration_ms)
        .bind(task.created_at.to_rfc3339())
        .bind(task.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        if task.timing.is_some() || task.sccache.is_some() {
            let _ = self
                .update_exec_task_stats(&task.id, task.timing.as_ref(), task.sccache.as_ref())
                .await;
        }

        // Enforce per-VM task retention cap (N6).
        let _ = sqlx::query(
            r#"
            DELETE FROM exec_tasks
            WHERE vm_id = ?1 AND status NOT IN ('queued', 'running') AND id NOT IN (
                SELECT id FROM exec_tasks WHERE vm_id = ?1 ORDER BY created_at DESC LIMIT ?2
            )
            "#,
        )
        .bind(&task.vm_id)
        .bind(MAX_EXEC_TASKS_PER_VM)
        .execute(&self.pool)
        .await;
        Ok(())
    }

    pub async fn update_exec_task(
        &self,
        id: &str,
        status: &str,
        exit_code: Option<i32>,
        stdout: &str,
        stderr: &str,
        duration_ms: Option<i64>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let out_total = stdout.len() as i64;
        let err_total = stderr.len() as i64;
        let out_trunc = out_total > MAX_EXEC_LOG_BYTES as i64;
        let err_trunc = err_total > MAX_EXEC_LOG_BYTES as i64;
        sqlx::query(
            r#"
            UPDATE exec_tasks
            SET status = CASE WHEN status = 'cancelled' THEN status ELSE ?1 END,
                exit_code = ?2, stdout = ?3, stderr = ?4,
                stdout_total_bytes = ?5, stderr_total_bytes = ?6,
                stdout_truncated = ?7, stderr_truncated = ?8,
                duration_ms = ?9, updated_at = ?10
            WHERE id = ?11
            "#,
        )
        .bind(status)
        .bind(exit_code.map(i64::from))
        .bind(truncate_utf8(stdout, MAX_EXEC_LOG_BYTES))
        .bind(truncate_utf8(stderr, MAX_EXEC_LOG_BYTES))
        .bind(out_total)
        .bind(err_total)
        .bind(if out_trunc { 1i64 } else { 0i64 })
        .bind(if err_trunc { 1i64 } else { 0i64 })
        .bind(duration_ms)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Cancellation must not write an earlier snapshot of the task's logs.
    pub async fn mark_exec_task_cancelled(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE exec_tasks SET status = 'cancelled', updated_at = ?1 WHERE id = ?2")
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&self.pool).await?;
        Ok(())
    }

    pub async fn update_exec_task_stats(
        &self,
        id: &str,
        timing: Option<&serde_json::Value>,
        sccache: Option<&serde_json::Value>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let payload = serde_json::json!({
            "timing": timing,
            "sccache": sccache,
        });
        let raw = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
        sqlx::query("UPDATE exec_tasks SET stats_json = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(&raw)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_project_counter(&self, project_id: &str, name: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM project_counters WHERE project_id = ?1 AND name = ?2")
            .bind(project_id)
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn get_exec_task(&self, id: &str) -> Result<Option<ExecTaskRecord>> {
        let row = sqlx::query("SELECT * FROM exec_tasks WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_exec_task))
    }

    pub async fn list_vm_exec_tasks(&self, vm_id: &str, limit: i64) -> Result<Vec<ExecTaskRecord>> {
        self.list_exec_tasks(Some(vm_id), None, limit).await
    }

    pub async fn list_exec_tasks(
        &self,
        vm_id: Option<&str>,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<ExecTaskRecord>> {
        let lim = limit.clamp(1, 200);
        let rows = match (vm_id, status) {
            (Some(v), Some(s)) => {
                sqlx::query("SELECT * FROM exec_tasks WHERE vm_id = ?1 AND status = ?2 ORDER BY created_at DESC LIMIT ?3")
                    .bind(v)
                    .bind(s)
                    .bind(lim)
                    .fetch_all(&self.pool)
                    .await?
            }
            (Some(v), None) => {
                sqlx::query("SELECT * FROM exec_tasks WHERE vm_id = ?1 ORDER BY created_at DESC LIMIT ?2")
                    .bind(v)
                    .bind(lim)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, Some(s)) => {
                sqlx::query("SELECT * FROM exec_tasks WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2")
                    .bind(s)
                    .bind(lim)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, None) => {
                sqlx::query("SELECT * FROM exec_tasks ORDER BY created_at DESC LIMIT ?1")
                    .bind(lim)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.into_iter().map(row_to_exec_task).collect())
    }

    /// Removes completed/terminal tasks (`succeeded`, `failed`, `timed_out`, `cancelled`) — N6.
    pub async fn purge_exec_tasks(&self, vm_id: Option<&str>) -> Result<u64> {
        let res = match vm_id {
            Some(v) => {
                sqlx::query("DELETE FROM exec_tasks WHERE vm_id = ?1 AND status NOT IN ('queued', 'running')")
                    .bind(v)
                    .execute(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("DELETE FROM exec_tasks WHERE status NOT IN ('queued', 'running')")
                    .execute(&self.pool)
                    .await?
            }
        };
        Ok(res.rows_affected())
    }

    pub async fn list_exec_logs(&self, vm_id: &str, limit: i64) -> Result<Vec<ExecLogRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM exec_logs WHERE vm_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(vm_id)
        .bind(limit.clamp(1, MAX_EXEC_LOGS_PER_VM))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ExecLogRecord {
                id: r.get("id"),
                vm_id: r.get("vm_id"),
                command: r.get("command"),
                exit_code: r.get("exit_code"),
                stdout: r.get("stdout"),
                stderr: r.get("stderr"),
                duration_ms: r.get("duration_ms"),
                created_at: parse_ts(r.get("created_at")),
            })
            .collect())
    }

    // --- Scoped API Tokens (v2.4) ---

    pub async fn insert_api_token(&self, tok: &ApiTokenRecord, token_hash: &str) -> Result<()> {
        let allowed_json = serde_json::to_string(&tok.allowed_vm_ids).unwrap_or_else(|_| "[]".into());
        let scopes_json = serde_json::to_string(&tok.scopes).unwrap_or_else(|_| "[\"*\"]".into());
        sqlx::query(
            r#"
            INSERT INTO api_tokens (
                id, label, token_hash, owner, project_id, allowed_vm_ids_json, scopes_json,
                expires_at, revoked_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#,
        )
        .bind(&tok.id)
        .bind(&tok.label)
        .bind(token_hash)
        .bind(&tok.owner)
        .bind(&tok.project_id)
        .bind(&allowed_json)
        .bind(&scopes_json)
        .bind(tok.expires_at.map(|d| d.to_rfc3339()))
        .bind(tok.revoked_at.map(|d| d.to_rfc3339()))
        .bind(tok.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn find_active_api_token_by_hash(&self, token_hash: &str) -> Result<Option<ApiTokenRecord>> {
        let row = sqlx::query(
            "SELECT * FROM api_tokens WHERE token_hash = ?1 AND revoked_at IS NULL LIMIT 1",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else {
            return Ok(None);
        };
        let tok = row_to_api_token(r);
        if let Some(exp) = tok.expires_at {
            if exp <= Utc::now() {
                return Ok(None);
            }
        }
        Ok(Some(tok))
    }

    pub async fn list_api_tokens(&self) -> Result<Vec<ApiTokenRecord>> {
        let rows = sqlx::query("SELECT * FROM api_tokens ORDER BY created_at DESC")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_api_token).collect())
    }

    pub async fn revoke_api_token(&self, id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE api_tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    // --- Atomic Project Counters (v2.4) ---

    pub async fn list_project_counters(&self, project_id: &str) -> Result<Vec<ProjectCounterRecord>> {
        let rows = sqlx::query(
            "SELECT project_id, name, value, updated_at FROM project_counters WHERE project_id = ?1 ORDER BY name",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ProjectCounterRecord {
                project_id: r.get("project_id"),
                name: r.get("name"),
                value: r.get("value"),
                updated_at: parse_ts(r.get("updated_at")),
            })
            .collect())
    }

    pub async fn get_project_counter(&self, project_id: &str, name: &str) -> Result<Option<ProjectCounterRecord>> {
        let row = sqlx::query(
            "SELECT project_id, name, value, updated_at FROM project_counters WHERE project_id = ?1 AND name = ?2",
        )
        .bind(project_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| ProjectCounterRecord {
            project_id: r.get("project_id"),
            name: r.get("name"),
            value: r.get("value"),
            updated_at: parse_ts(r.get("updated_at")),
        }))
    }

    /// Atomically allocates the next counter value (at least `min_value` if specified).
    pub async fn next_project_counter(
        &self,
        project_id: &str,
        name: &str,
        min_value: Option<i64>,
    ) -> Result<ProjectCounterRecord> {
        let now = Utc::now().to_rfc3339();
        let seed = min_value.unwrap_or(1).max(1);
        let row = sqlx::query(
            r#"
            INSERT INTO project_counters (project_id, name, value, updated_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(project_id, name) DO UPDATE SET
                value = MAX(project_counters.value + 1, excluded.value),
                updated_at = excluded.updated_at
            RETURNING project_id, name, value, updated_at
            "#,
        )
        .bind(project_id)
        .bind(name)
        .bind(seed)
        .bind(&now)
        .fetch_one(&self.pool)
        .await?;
        Ok(ProjectCounterRecord {
            project_id: row.get("project_id"),
            name: row.get("name"),
            value: row.get("value"),
            updated_at: parse_ts(row.get("updated_at")),
        })
    }

    /// Sets or raises a project counter floor. Refuses lowering unless `force == true`.
    pub async fn set_project_counter(
        &self,
        project_id: &str,
        name: &str,
        value: i64,
        force: bool,
    ) -> Result<ProjectCounterRecord, StoreError> {
        if let Some(existing) = self.get_project_counter(project_id, name).await? {
            if value < existing.value && !force {
                return Err(StoreError::OperationConflict);
            }
        }
        let now = Utc::now().to_rfc3339();
        let row = sqlx::query(
            r#"
            INSERT INTO project_counters (project_id, name, value, updated_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(project_id, name) DO UPDATE SET
                value = excluded.value,
                updated_at = excluded.updated_at
            RETURNING project_id, name, value, updated_at
            "#,
        )
        .bind(project_id)
        .bind(name)
        .bind(value)
        .bind(&now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| StoreError::Other(e.into()))?;
        Ok(ProjectCounterRecord {
            project_id: row.get("project_id"),
            name: row.get("name"),
            value: row.get("value"),
            updated_at: parse_ts(row.get("updated_at")),
        })
    }

    // --- Per-VM Persistent Event Timeline (v2.7) ---

    pub async fn record_vm_event(
        &self,
        vm_id: &str,
        kind: &str,
        message: &str,
        metadata: &serde_json::Value,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let meta_s = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".into());
        sqlx::query(
            "INSERT INTO vm_events (vm_id, kind, message, metadata_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(vm_id)
        .bind(kind)
        .bind(truncate_utf8(message, 1024))
        .bind(&meta_s)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        // Index-backed cutoff prune (Issue #5): skips DELETE completely when row count <= limit.
        if let Ok(Some(cutoff_row)) = sqlx::query(
            "SELECT id FROM vm_events WHERE vm_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
        )
        .bind(vm_id)
        .bind(MAX_VM_EVENTS_PER_VM)
        .fetch_optional(&self.pool)
        .await
        {
            let cutoff_id: i64 = cutoff_row.get("id");
            let _ = sqlx::query("DELETE FROM vm_events WHERE vm_id = ?1 AND id <= ?2")
                .bind(vm_id)
                .bind(cutoff_id)
                .execute(&self.pool)
                .await;
        }
        Ok(())
    }

    pub async fn list_vm_events(&self, vm_id: &str, limit: i64) -> Result<Vec<VmEventRecord>> {
        let rows = sqlx::query(
            "SELECT id, vm_id, kind, message, metadata_json, created_at FROM vm_events WHERE vm_id = ?1 ORDER BY id DESC LIMIT ?2",
        )
        .bind(vm_id)
        .bind(limit.clamp(1, MAX_VM_EVENTS_PER_VM))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let raw: String = r.get("metadata_json");
                VmEventRecord {
                    id: r.get("id"),
                    vm_id: r.get("vm_id"),
                    kind: r.get("kind"),
                    message: r.get("message"),
                    metadata: serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({})),
                    created_at: parse_ts(r.get("created_at")),
                }
            })
            .collect())
    }

    // --- Dynamic `repo@ref` Templates (v2.7) ---

    pub async fn upsert_repo_template(&self, tpl: &RepoTemplateRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO repo_templates (
                id, repo_url, git_ref, resolved_commit, snapshot_path, status, error, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(repo_url, git_ref) DO UPDATE SET
                resolved_commit = excluded.resolved_commit,
                snapshot_path = excluded.snapshot_path,
                status = excluded.status,
                error = excluded.error,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(&tpl.id)
        .bind(&tpl.repo_url)
        .bind(&tpl.git_ref)
        .bind(&tpl.resolved_commit)
        .bind(&tpl.snapshot_path)
        .bind(&tpl.status)
        .bind(&tpl.error)
        .bind(tpl.created_at.to_rfc3339())
        .bind(tpl.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_repo_template(&self, repo_url: &str, git_ref: &str) -> Result<Option<RepoTemplateRecord>> {
        let row = sqlx::query(
            "SELECT * FROM repo_templates WHERE repo_url = ?1 AND git_ref = ?2 LIMIT 1",
        )
        .bind(repo_url)
        .bind(git_ref)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(row_to_repo_template))
    }

    pub async fn list_repo_templates(&self) -> Result<Vec<RepoTemplateRecord>> {
        let rows = sqlx::query("SELECT * FROM repo_templates ORDER BY updated_at DESC")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_repo_template).collect())
    }

    // --- `sccache` Namespaces & Objects (v2.8 / #9) ---

    pub async fn insert_cache_namespace(&self, ns: &CacheNamespaceRecord) -> Result<(), StoreError> {
        let fallback_json = serde_json::to_string(&ns.fallback_prefixes).unwrap_or_else(|_| "[]".into());
        sqlx::query(
            r#"
            INSERT INTO cache_namespaces (
                id, project_id, branch, prefix, vm_id, owner, token_id,
                access_key, secret_key, writable, allow_protected_write,
                fallback_prefixes_json, max_bytes, revoked_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            "#,
        )
        .bind(&ns.id)
        .bind(&ns.project_id)
        .bind(&ns.branch)
        .bind(&ns.prefix)
        .bind(&ns.vm_id)
        .bind(&ns.owner)
        .bind(&ns.token_id)
        .bind(&ns.access_key)
        .bind(&ns.secret_key)
        .bind(if ns.writable { 1i64 } else { 0i64 })
        .bind(if ns.allow_protected_write { 1i64 } else { 0i64 })
        .bind(&fallback_json)
        .bind(ns.max_bytes.map(|v| v as i64))
        .bind(ns.revoked_at.map(|d| d.to_rfc3339()))
        .bind(ns.created_at.to_rfc3339())
        .execute(&self.pool)
        .await
        .map_err(|e| StoreError::Other(e.into()))?;
        Ok(())
    }

    pub async fn get_cache_namespace(&self, id: &str) -> Result<Option<CacheNamespaceRecord>> {
        let row = sqlx::query("SELECT * FROM cache_namespaces WHERE id = ?1 LIMIT 1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_cache_namespace))
    }

    pub async fn find_active_cache_namespace_by_access_key(
        &self,
        access_key: &str,
    ) -> Result<Option<CacheNamespaceRecord>> {
        let row = sqlx::query(
            "SELECT * FROM cache_namespaces WHERE access_key = ?1 AND revoked_at IS NULL LIMIT 1",
        )
        .bind(access_key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(row_to_cache_namespace))
    }

    pub async fn find_active_cache_namespace_for_branch(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<Option<CacheNamespaceRecord>> {
        let row = sqlx::query(
            "SELECT * FROM cache_namespaces WHERE project_id = ?1 AND branch = ?2 AND revoked_at IS NULL ORDER BY created_at DESC LIMIT 1",
        )
        .bind(project_id)
        .bind(branch)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(row_to_cache_namespace))
    }

    pub async fn list_cache_namespaces(
        &self,
        project_id: Option<&str>,
        include_revoked: bool,
    ) -> Result<Vec<CacheNamespaceRecord>> {
        let rows = match (project_id, include_revoked) {
            (Some(p), true) => {
                sqlx::query("SELECT * FROM cache_namespaces WHERE project_id = ?1 ORDER BY created_at DESC")
                    .bind(p)
                    .fetch_all(&self.pool)
                    .await?
            }
            (Some(p), false) => {
                sqlx::query("SELECT * FROM cache_namespaces WHERE project_id = ?1 AND revoked_at IS NULL ORDER BY created_at DESC")
                    .bind(p)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, true) => {
                sqlx::query("SELECT * FROM cache_namespaces ORDER BY created_at DESC")
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, false) => {
                sqlx::query("SELECT * FROM cache_namespaces WHERE revoked_at IS NULL ORDER BY created_at DESC")
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.into_iter().map(row_to_cache_namespace).collect())
    }

    pub async fn revoke_cache_namespace(&self, id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE cache_namespaces SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn revoke_cache_namespaces_for_vm(&self, vm_id: &str) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE cache_namespaces SET revoked_at = ?1 WHERE vm_id = ?2 AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(vm_id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected())
    }

    pub async fn upsert_cache_object(&self, obj: &CacheObjectRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO cache_objects (
                object_key, bucket, namespace_id, project_id, branch, owner, token_id,
                size_bytes, protected, last_accessed_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(object_key) DO UPDATE SET
                bucket = excluded.bucket,
                namespace_id = COALESCE(excluded.namespace_id, cache_objects.namespace_id),
                project_id = COALESCE(excluded.project_id, cache_objects.project_id),
                branch = COALESCE(excluded.branch, cache_objects.branch),
                owner = COALESCE(excluded.owner, cache_objects.owner),
                token_id = COALESCE(excluded.token_id, cache_objects.token_id),
                size_bytes = excluded.size_bytes,
                protected = excluded.protected,
                last_accessed_at = excluded.last_accessed_at
            "#,
        )
        .bind(&obj.object_key)
        .bind(&obj.bucket)
        .bind(&obj.namespace_id)
        .bind(&obj.project_id)
        .bind(&obj.branch)
        .bind(&obj.owner)
        .bind(&obj.token_id)
        .bind(obj.size_bytes as i64)
        .bind(if obj.protected { 1i64 } else { 0i64 })
        .bind(obj.last_accessed_at.to_rfc3339())
        .bind(obj.created_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn touch_cache_object_access(&self, object_key: &str, at: DateTime<Utc>) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE cache_objects SET last_accessed_at = ?1 WHERE object_key = ?2",
        )
        .bind(at.to_rfc3339())
        .bind(object_key)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn get_cache_object(&self, object_key: &str) -> Result<Option<CacheObjectRecord>> {
        let row = sqlx::query("SELECT * FROM cache_objects WHERE object_key = ?1 LIMIT 1")
            .bind(object_key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_cache_object))
    }

    /// Lists cache objects ordered for LRU eviction (oldest `last_accessed_at`, `created_at` first;
    /// `.sccache_check` sentinel files evicted last). Excludes `protected = 1` unless `include_protected`.
    pub async fn list_lru_evictable_cache_objects(
        &self,
        namespace_id: Option<&str>,
        include_protected: bool,
        limit: i64,
    ) -> Result<Vec<CacheObjectRecord>> {
        let lim = limit.clamp(1, 50_000);
        let rows = match (namespace_id, include_protected) {
            (Some(ns), false) => {
                sqlx::query(
                    r#"
                    SELECT * FROM cache_objects
                    WHERE namespace_id = ?1 AND protected = 0
                    ORDER BY CASE WHEN object_key LIKE '%/.sccache_check' THEN 1 ELSE 0 END ASC,
                             last_accessed_at ASC, created_at ASC
                    LIMIT ?2
                    "#,
                )
                .bind(ns)
                .bind(lim)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(ns), true) => {
                sqlx::query(
                    r#"
                    SELECT * FROM cache_objects
                    WHERE namespace_id = ?1
                    ORDER BY CASE WHEN object_key LIKE '%/.sccache_check' THEN 1 ELSE 0 END ASC,
                             last_accessed_at ASC, created_at ASC
                    LIMIT ?2
                    "#,
                )
                .bind(ns)
                .bind(lim)
                .fetch_all(&self.pool)
                .await?
            }
            (None, false) => {
                sqlx::query(
                    r#"
                    SELECT * FROM cache_objects
                    WHERE protected = 0
                    ORDER BY CASE WHEN object_key LIKE '%/.sccache_check' THEN 1 ELSE 0 END ASC,
                             last_accessed_at ASC, created_at ASC
                    LIMIT ?1
                    "#,
                )
                .bind(lim)
                .fetch_all(&self.pool)
                .await?
            }
            (None, true) => {
                sqlx::query(
                    r#"
                    SELECT * FROM cache_objects
                    ORDER BY CASE WHEN object_key LIKE '%/.sccache_check' THEN 1 ELSE 0 END ASC,
                             last_accessed_at ASC, created_at ASC
                    LIMIT ?1
                    "#,
                )
                .bind(lim)
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows.into_iter().map(row_to_cache_object).collect())
    }

    pub async fn namespace_cache_usage(&self, namespace_id: &str) -> Result<(u64, u64)> {
        let row = sqlx::query(
            "SELECT COALESCE(SUM(size_bytes), 0) AS total_bytes, COUNT(*) AS cnt FROM cache_objects WHERE namespace_id = ?1",
        )
        .bind(namespace_id)
        .fetch_one(&self.pool)
        .await?;
        let total = row.get::<i64, _>("total_bytes").max(0) as u64;
        let cnt = row.get::<i64, _>("cnt").max(0) as u64;
        Ok((total, cnt))
    }

    pub async fn delete_cache_object(&self, object_key: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM cache_objects WHERE object_key = ?1")
            .bind(object_key)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_cache_objects(&self, object_keys: &[String]) -> Result<u64> {
        let mut deleted = 0u64;
        for chunk in object_keys.chunks(200) {
            let mut tx = self.pool.begin().await?;
            for k in chunk {
                let res = sqlx::query("DELETE FROM cache_objects WHERE object_key = ?1")
                    .bind(k)
                    .execute(&mut *tx)
                    .await?;
                deleted += res.rows_affected();
            }
            tx.commit().await?;
        }
        Ok(deleted)
    }

    pub async fn cache_stats(&self) -> Result<CacheStats> {
        let rows = sqlx::query("SELECT * FROM cache_objects").fetch_all(&self.pool).await?;
        let mut stats = CacheStats::default();
        let mut by_proj: BTreeMap<String, CacheScopeStats> = BTreeMap::new();
        let mut by_ns: BTreeMap<String, CacheScopeStats> = BTreeMap::new();
        let mut by_owner: BTreeMap<String, CacheScopeStats> = BTreeMap::new();
        let mut by_token: BTreeMap<String, CacheScopeStats> = BTreeMap::new();

        for r in rows {
            let obj = row_to_cache_object(r);
            stats.total_bytes = stats.total_bytes.saturating_add(obj.size_bytes);
            stats.object_count = stats.object_count.saturating_add(1);
            if obj.protected {
                stats.protected_bytes = stats.protected_bytes.saturating_add(obj.size_bytes);
            } else {
                stats.evictable_bytes = stats.evictable_bytes.saturating_add(obj.size_bytes);
            }

            let add_scope = |map: &mut BTreeMap<String, CacheScopeStats>, key: String| {
                let entry = map.entry(key.clone()).or_insert_with(|| CacheScopeStats {
                    scope: key,
                    ..Default::default()
                });
                entry.total_bytes = entry.total_bytes.saturating_add(obj.size_bytes);
                entry.object_count = entry.object_count.saturating_add(1);
                if obj.protected {
                    entry.protected_bytes = entry.protected_bytes.saturating_add(obj.size_bytes);
                } else {
                    entry.evictable_bytes = entry.evictable_bytes.saturating_add(obj.size_bytes);
                }
            };

            let proj_key = obj
                .project_id
                .clone()
                .unwrap_or_else(|| "_unassigned".to_string());
            add_scope(&mut by_proj, proj_key);

            let ns_key = obj
                .namespace_id
                .clone()
                .unwrap_or_else(|| "_upstream".to_string());
            add_scope(&mut by_ns, ns_key);

            let owner_key = obj.owner.clone().unwrap_or_else(|| "_unassigned".to_string());
            add_scope(&mut by_owner, owner_key);

            let token_key = obj.token_id.clone().unwrap_or_else(|| "_admin".to_string());
            add_scope(&mut by_token, token_key);
        }

        stats.by_project = by_proj.into_values().collect();
        stats.by_namespace = by_ns.into_values().collect();
        stats.by_owner = by_owner.into_values().collect();
        stats.by_token = by_token.into_values().collect();
        Ok(stats)
    }

    // --- Quotas & Cost Aggregation (v2.8 / #10) ---

    pub async fn upsert_quota(&self, q: &QuotaRecord) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO quotas (
                scope_type, scope_id, max_vms, max_running_vms, max_disk_bytes,
                max_runtime_secs, max_cache_bytes, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(scope_type, scope_id) DO UPDATE SET
                max_vms = excluded.max_vms,
                max_running_vms = excluded.max_running_vms,
                max_disk_bytes = excluded.max_disk_bytes,
                max_runtime_secs = excluded.max_runtime_secs,
                max_cache_bytes = excluded.max_cache_bytes,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(q.scope_type.as_str())
        .bind(&q.scope_id)
        .bind(q.max_vms)
        .bind(q.max_running_vms)
        .bind(q.max_disk_bytes)
        .bind(q.max_runtime_secs)
        .bind(q.max_cache_bytes)
        .bind(q.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_quota(
        &self,
        scope_type: QuotaScopeType,
        scope_id: &str,
    ) -> Result<Option<QuotaRecord>> {
        let row = sqlx::query(
            "SELECT * FROM quotas WHERE scope_type = ?1 AND scope_id = ?2 LIMIT 1",
        )
        .bind(scope_type.as_str())
        .bind(scope_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(row_to_quota))
    }

    pub async fn list_quotas(
        &self,
        scope_type: Option<QuotaScopeType>,
        scope_id: Option<&str>,
    ) -> Result<Vec<QuotaRecord>> {
        let rows = match (scope_type, scope_id) {
            (Some(st), Some(sid)) => {
                sqlx::query(
                    "SELECT * FROM quotas WHERE scope_type = ?1 AND scope_id = ?2 ORDER BY scope_type, scope_id",
                )
                .bind(st.as_str())
                .bind(sid)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(st), None) => {
                sqlx::query("SELECT * FROM quotas WHERE scope_type = ?1 ORDER BY scope_id")
                    .bind(st.as_str())
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, Some(sid)) => {
                sqlx::query("SELECT * FROM quotas WHERE scope_id = ?1 ORDER BY scope_type")
                    .bind(sid)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, None) => {
                sqlx::query("SELECT * FROM quotas ORDER BY scope_type, scope_id")
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.into_iter().filter_map(row_to_quota).collect())
    }

    pub async fn delete_quota(&self, scope_type: QuotaScopeType, scope_id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM quotas WHERE scope_type = ?1 AND scope_id = ?2")
            .bind(scope_type.as_str())
            .bind(scope_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Checks configured project/owner/token quotas before creating, forking, or resuming VMs.
    pub async fn check_vm_quotas(
        &self,
        project_id: &str,
        owner: Option<&str>,
        token_id: Option<&str>,
        additional_vms: i64,
        additional_running_vms: i64,
        additional_disk_bytes: i64,
    ) -> Result<Option<QuotaViolation>> {
        let mut scopes: Vec<(QuotaScopeType, &str)> = vec![(QuotaScopeType::Project, project_id)];
        if let Some(o) = owner.map(str::trim).filter(|s| !s.is_empty()) {
            scopes.push((QuotaScopeType::Owner, o));
        }
        if let Some(t) = token_id.map(str::trim).filter(|s| !s.is_empty()) {
            scopes.push((QuotaScopeType::Token, t));
        }

        let mut active_quotas = Vec::new();
        for (st, sid) in scopes {
            if let Some(q) = self.get_quota(st, sid).await? {
                active_quotas.push(q);
            }
        }
        if active_quotas.is_empty() {
            return Ok(None);
        }

        let vms = self.list_vms().await?;
        let now = Utc::now();

        for q in active_quotas {
            let matching: Vec<&VmRecord> = vms
                .iter()
                .filter(|vm| match q.scope_type {
                    QuotaScopeType::Project => vm.project_id == q.scope_id,
                    QuotaScopeType::Owner => vm.owner.as_deref() == Some(q.scope_id.as_str()),
                    QuotaScopeType::Token => vm.token_id.as_deref() == Some(q.scope_id.as_str()),
                })
                .collect();

            let cur_vms = matching.len() as i64;
            let cur_running = matching.iter().filter(|v| v.state == VmState::Running).count() as i64;
            let cur_disk_bytes: i64 = matching
                .iter()
                .filter_map(|v| v.volume_path.as_deref())
                .map(|p| file_actual_bytes(Path::new(p)) as i64)
                .sum();
            let cur_runtime_secs: i64 = matching
                .iter()
                .map(|v| v.effective_runtime_secs(now))
                .sum();

            if additional_vms > 0 {
                if let Some(limit) = q.max_vms {
                    if cur_vms.saturating_add(additional_vms) > limit {
                        return Ok(Some(QuotaViolation {
                            scope_type: q.scope_type,
                            scope_id: q.scope_id,
                            metric: "max_vms".to_string(),
                            limit,
                            current: cur_vms,
                            requested: cur_vms.saturating_add(additional_vms),
                        }));
                    }
                }
            }
            if additional_running_vms > 0 {
                if let Some(limit) = q.max_running_vms {
                    if cur_running.saturating_add(additional_running_vms) > limit {
                        return Ok(Some(QuotaViolation {
                            scope_type: q.scope_type,
                            scope_id: q.scope_id,
                            metric: "max_running_vms".to_string(),
                            limit,
                            current: cur_running,
                            requested: cur_running.saturating_add(additional_running_vms),
                        }));
                    }
                }
            }
            if additional_disk_bytes > 0 {
                if let Some(limit) = q.max_disk_bytes {
                    if cur_disk_bytes.saturating_add(additional_disk_bytes) > limit {
                        return Ok(Some(QuotaViolation {
                            scope_type: q.scope_type,
                            scope_id: q.scope_id,
                            metric: "max_disk_bytes".to_string(),
                            limit,
                            current: cur_disk_bytes,
                            requested: cur_disk_bytes.saturating_add(additional_disk_bytes),
                        }));
                    }
                }
            }
            if (additional_vms > 0 || additional_running_vms > 0) && q.max_runtime_secs.is_some() {
                let limit = q.max_runtime_secs.unwrap_or(i64::MAX);
                if cur_runtime_secs >= limit {
                    return Ok(Some(QuotaViolation {
                        scope_type: q.scope_type,
                        scope_id: q.scope_id,
                        metric: "max_runtime_secs".to_string(),
                        limit,
                        current: cur_runtime_secs,
                        requested: cur_runtime_secs,
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Aggregates command execution duration (ms) per VM from `exec_logs` and `exec_tasks`
    /// without double-counting async tasks that also write into `exec_logs`.
    pub async fn exec_duration_by_vm(&self) -> Result<HashMap<String, i64>> {
        let mut by_vm: HashMap<String, i64> = HashMap::new();
        let log_rows = sqlx::query(
            "SELECT vm_id, COALESCE(SUM(duration_ms), 0) AS total_ms FROM exec_logs GROUP BY vm_id",
        )
        .fetch_all(&self.pool)
        .await?;
        for r in log_rows {
            let vm_id: String = r.get("vm_id");
            let ms: i64 = r.get("total_ms");
            by_vm.insert(vm_id, ms.max(0));
        }

        let task_rows = sqlx::query(
            "SELECT vm_id, COALESCE(SUM(COALESCE(duration_ms, 0)), 0) AS total_ms FROM exec_tasks GROUP BY vm_id",
        )
        .fetch_all(&self.pool)
        .await?;
        for r in task_rows {
            let vm_id: String = r.get("vm_id");
            let ms: i64 = r.get("total_ms");
            by_vm
                .entry(vm_id)
                .and_modify(|cur| {
                    if ms > *cur {
                        *cur = ms;
                    }
                })
                .or_insert_with(|| ms.max(0));
        }
        Ok(by_vm)
    }

    /// Builds a complete cost/usage report aggregated by project, owner, and token.
    pub async fn build_cost_report(
        &self,
        mem_snapshot_dir: Option<&Path>,
        project_filter: Option<&str>,
        owner_filter: Option<&str>,
        token_filter: Option<&str>,
        include_deleted: bool,
    ) -> Result<CostReport> {
        let now = Utc::now();
        let all_vms = self.list_all_vms(include_deleted).await?;
        let exec_ms_map = self.exec_duration_by_vm().await?;
        let tokens = self.list_api_tokens().await?;
        let token_labels: HashMap<String, String> = tokens
            .into_iter()
            .map(|t| (t.id, t.label))
            .collect();
        let quotas = self.list_quotas(None, None).await?;
        let quota_map: HashMap<(QuotaScopeType, String), QuotaRecord> = quotas
            .into_iter()
            .map(|q| ((q.scope_type, q.scope_id.clone()), q))
            .collect();

        let cache_rows = sqlx::query("SELECT * FROM cache_objects")
            .fetch_all(&self.pool)
            .await?;

        let mut report = CostReport::default();
        let mut by_project: BTreeMap<String, ScopeCostSummary> = BTreeMap::new();
        let mut by_owner: BTreeMap<String, ScopeCostSummary> = BTreeMap::new();
        let mut by_token: BTreeMap<String, ScopeCostSummary> = BTreeMap::new();

        for vm in all_vms {
            if let Some(pf) = project_filter {
                if vm.project_id != pf {
                    continue;
                }
            }
            if let Some(of) = owner_filter {
                if vm.owner.as_deref() != Some(of) {
                    continue;
                }
            }
            if let Some(tf) = token_filter {
                if vm.token_id.as_deref() != Some(tf) {
                    continue;
                }
            }

            let runtime_secs = vm.effective_runtime_secs(now);
            let vcpu_hours = (runtime_secs as f64 / 3600.0) * f64::from(vm.vcpus);
            let mem_gib_hours = (runtime_secs as f64 / 3600.0) * (f64::from(vm.mem_mib) / 1024.0);
            let exec_ms = exec_ms_map.get(&vm.id).copied().unwrap_or(0);
            let (disk_apparent, disk_actual) = vm
                .volume_path
                .as_deref()
                .map(|p| file_disk_usage_bytes(Path::new(p)))
                .unwrap_or((0, 0));
            let mem_snap = mem_snapshot_dir
                .map(|dir| dir_size_bytes_local(&dir.join(&vm.id)))
                .unwrap_or(0);

            report.totals.vm_count += 1;
            bump_state_count(&mut report.totals.by_state, vm.state);
            report.totals.runtime_secs = report.totals.runtime_secs.saturating_add(runtime_secs);
            report.totals.vcpu_hours += vcpu_hours;
            report.totals.mem_gib_hours += mem_gib_hours;
            report.totals.exec_duration_ms = report.totals.exec_duration_ms.saturating_add(exec_ms);
            report.totals.disk_actual_bytes = report.totals.disk_actual_bytes.saturating_add(disk_actual);
            report.totals.disk_apparent_bytes = report.totals.disk_apparent_bytes.saturating_add(disk_apparent);
            report.totals.mem_snapshot_bytes = report.totals.mem_snapshot_bytes.saturating_add(mem_snap);

            let owner_key = vm.owner.clone().unwrap_or_else(|| "_unassigned".to_string());
            let token_key = vm.token_id.clone().unwrap_or_else(|| "_admin".to_string());
            let token_lbl = vm
                .token_id
                .as_ref()
                .and_then(|tid| token_labels.get(tid).cloned())
                .or_else(|| Some("admin".to_string()));

            let accumulate_vm = |summary: &mut ScopeCostSummary| {
                summary.vm_count += 1;
                bump_state_count(&mut summary.by_state, vm.state);
                summary.runtime_secs = summary.runtime_secs.saturating_add(runtime_secs);
                summary.vcpu_hours += vcpu_hours;
                summary.mem_gib_hours += mem_gib_hours;
                summary.exec_duration_ms = summary.exec_duration_ms.saturating_add(exec_ms);
                summary.disk_actual_bytes = summary.disk_actual_bytes.saturating_add(disk_actual);
                summary.disk_apparent_bytes = summary.disk_apparent_bytes.saturating_add(disk_apparent);
                summary.mem_snapshot_bytes = summary.mem_snapshot_bytes.saturating_add(mem_snap);
            };

            accumulate_vm(
                by_project
                    .entry(vm.project_id.clone())
                    .or_insert_with(|| ScopeCostSummary {
                        scope_id: vm.project_id.clone(),
                        ..Default::default()
                    }),
            );
            accumulate_vm(
                by_owner
                    .entry(owner_key.clone())
                    .or_insert_with(|| ScopeCostSummary {
                        scope_id: owner_key,
                        ..Default::default()
                    }),
            );
            accumulate_vm(
                by_token
                    .entry(token_key.clone())
                    .or_insert_with(|| ScopeCostSummary {
                        scope_id: token_key,
                        label: token_lbl,
                        ..Default::default()
                    }),
            );
        }

        for r in cache_rows {
            let obj = row_to_cache_object(r);
            if let Some(pf) = project_filter {
                if obj.project_id.as_deref() != Some(pf) {
                    continue;
                }
            }
            if let Some(of) = owner_filter {
                if obj.owner.as_deref() != Some(of) {
                    continue;
                }
            }
            if let Some(tf) = token_filter {
                if obj.token_id.as_deref() != Some(tf) {
                    continue;
                }
            }

            report.totals.cache_bytes = report.totals.cache_bytes.saturating_add(obj.size_bytes);
            report.totals.cache_objects = report.totals.cache_objects.saturating_add(1);

            let proj_key = obj
                .project_id
                .clone()
                .unwrap_or_else(|| "_unassigned".to_string());
            let owner_key = obj.owner.clone().unwrap_or_else(|| "_unassigned".to_string());
            let token_key = obj.token_id.clone().unwrap_or_else(|| "_admin".to_string());
            let token_lbl = obj
                .token_id
                .as_ref()
                .and_then(|tid| token_labels.get(tid).cloned())
                .or_else(|| Some("admin".to_string()));

            let p_entry = by_project.entry(proj_key.clone()).or_insert_with(|| ScopeCostSummary {
                scope_id: proj_key,
                ..Default::default()
            });
            p_entry.cache_bytes = p_entry.cache_bytes.saturating_add(obj.size_bytes);
            p_entry.cache_objects = p_entry.cache_objects.saturating_add(1);

            let o_entry = by_owner.entry(owner_key.clone()).or_insert_with(|| ScopeCostSummary {
                scope_id: owner_key,
                ..Default::default()
            });
            o_entry.cache_bytes = o_entry.cache_bytes.saturating_add(obj.size_bytes);
            o_entry.cache_objects = o_entry.cache_objects.saturating_add(1);

            let t_entry = by_token.entry(token_key.clone()).or_insert_with(|| ScopeCostSummary {
                scope_id: token_key,
                label: token_lbl,
                ..Default::default()
            });
            t_entry.cache_bytes = t_entry.cache_bytes.saturating_add(obj.size_bytes);
            t_entry.cache_objects = t_entry.cache_objects.saturating_add(1);
        }

        let attach_quota = |summary: &mut ScopeCostSummary, scope_type: QuotaScopeType| {
            if let Some(q) = quota_map.get(&(scope_type, summary.scope_id.clone())) {
                let mut exceeded = Vec::new();
                if let Some(lim) = q.max_vms {
                    if (summary.vm_count as i64) > lim {
                        exceeded.push("max_vms".to_string());
                    }
                }
                if let Some(lim) = q.max_running_vms {
                    if (summary.by_state.running as i64) > lim {
                        exceeded.push("max_running_vms".to_string());
                    }
                }
                if let Some(lim) = q.max_disk_bytes {
                    if (summary.disk_actual_bytes as i64) > lim {
                        exceeded.push("max_disk_bytes".to_string());
                    }
                }
                if let Some(lim) = q.max_runtime_secs {
                    if summary.runtime_secs > lim {
                        exceeded.push("max_runtime_secs".to_string());
                    }
                }
                if let Some(lim) = q.max_cache_bytes {
                    if (summary.cache_bytes as i64) > lim {
                        exceeded.push("max_cache_bytes".to_string());
                    }
                }
                summary.quota = Some(q.clone());
                summary.quota_exceeded = exceeded;
            }
        };

        for s in by_project.values_mut() {
            attach_quota(s, QuotaScopeType::Project);
        }
        for s in by_owner.values_mut() {
            attach_quota(s, QuotaScopeType::Owner);
        }
        for s in by_token.values_mut() {
            attach_quota(s, QuotaScopeType::Token);
        }

        report.by_project = by_project.into_values().collect();
        report.by_owner = by_owner.into_values().collect();
        report.by_token = by_token.into_values().collect();
        Ok(report)
    }
}

fn bump_state_count(counts: &mut VmStateCounts, state: VmState) {
    match state {
        VmState::Running => counts.running += 1,
        VmState::Paused => counts.paused += 1,
        VmState::Stopped => counts.stopped += 1,
        VmState::Archived => counts.archived += 1,
        VmState::Deleted => counts.deleted += 1,
        VmState::Error => counts.error += 1,
        VmState::Creating => counts.creating += 1,
    }
}

fn file_disk_usage_bytes(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    if !meta.is_file() {
        return (0, 0);
    }
    let apparent = meta.len();
    #[cfg(unix)]
    let actual = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    };
    #[cfg(not(unix))]
    let actual = apparent;
    (apparent, actual)
}

fn file_actual_bytes(path: &Path) -> u64 {
    file_disk_usage_bytes(path).1
}

fn dir_size_bytes_local(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes_local(&p));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn row_to_cache_namespace(r: sqlx::sqlite::SqliteRow) -> CacheNamespaceRecord {
    let fallback_raw: String = r
        .try_get("fallback_prefixes_json")
        .unwrap_or_else(|_| "[]".into());
    let writable_i: i64 = r.get("writable");
    let allow_prot_i: i64 = r.get("allow_protected_write");
    let max_b: Option<i64> = r.get("max_bytes");
    CacheNamespaceRecord {
        id: r.get("id"),
        project_id: r.get("project_id"),
        branch: r.get("branch"),
        prefix: r.get("prefix"),
        vm_id: r.get("vm_id"),
        owner: r.get("owner"),
        token_id: r.get("token_id"),
        access_key: r.get("access_key"),
        secret_key: r.get("secret_key"),
        writable: writable_i != 0,
        allow_protected_write: allow_prot_i != 0,
        fallback_prefixes: serde_json::from_str(&fallback_raw).unwrap_or_default(),
        max_bytes: max_b.map(|v| v.max(0) as u64),
        revoked_at: r.get::<Option<String>, _>("revoked_at").map(parse_ts),
        created_at: parse_ts(r.get("created_at")),
    }
}

fn row_to_cache_object(r: sqlx::sqlite::SqliteRow) -> CacheObjectRecord {
    let prot_i: i64 = r.get("protected");
    let size_i: i64 = r.get("size_bytes");
    CacheObjectRecord {
        object_key: r.get("object_key"),
        bucket: r.get("bucket"),
        namespace_id: r.get("namespace_id"),
        project_id: r.get("project_id"),
        branch: r.get("branch"),
        owner: r.get("owner"),
        token_id: r.get("token_id"),
        size_bytes: size_i.max(0) as u64,
        protected: prot_i != 0,
        last_accessed_at: parse_ts(r.get("last_accessed_at")),
        created_at: parse_ts(r.get("created_at")),
    }
}

fn row_to_quota(r: sqlx::sqlite::SqliteRow) -> Option<QuotaRecord> {
    let st_raw: String = r.get("scope_type");
    let scope_type = QuotaScopeType::from_db(&st_raw)?;
    Some(QuotaRecord {
        scope_type,
        scope_id: r.get("scope_id"),
        max_vms: r.get("max_vms"),
        max_running_vms: r.get("max_running_vms"),
        max_disk_bytes: r.get("max_disk_bytes"),
        max_runtime_secs: r.get("max_runtime_secs"),
        max_cache_bytes: r.get("max_cache_bytes"),
        updated_at: parse_ts(r.get("updated_at")),
    })
}

fn row_to_repo_template(r: sqlx::sqlite::SqliteRow) -> RepoTemplateRecord {
    RepoTemplateRecord {
        id: r.get("id"),
        repo_url: r.get("repo_url"),
        git_ref: r.get("git_ref"),
        resolved_commit: r.get("resolved_commit"),
        snapshot_path: r.get("snapshot_path"),
        status: r.get("status"),
        error: r.get("error"),
        created_at: parse_ts(r.get("created_at")),
        updated_at: parse_ts(r.get("updated_at")),
    }
}

fn row_to_api_token(r: sqlx::sqlite::SqliteRow) -> ApiTokenRecord {
    let allowed_raw: String = r.get("allowed_vm_ids_json");
    let scopes_raw: String = r.get("scopes_json");
    ApiTokenRecord {
        id: r.get("id"),
        label: r.get("label"),
        owner: r.get("owner"),
        project_id: r.get("project_id"),
        allowed_vm_ids: serde_json::from_str(&allowed_raw).unwrap_or_default(),
        scopes: serde_json::from_str(&scopes_raw).unwrap_or_else(|_| vec!["*".into()]),
        expires_at: r.get::<Option<String>, _>("expires_at").map(parse_ts),
        revoked_at: r.get::<Option<String>, _>("revoked_at").map(parse_ts),
        created_at: parse_ts(r.get("created_at")),
    }
}

fn row_to_exec_task(r: sqlx::sqlite::SqliteRow) -> ExecTaskRecord {
    let is_build_i: i64 = r.get("is_build");
    let exit_i: Option<i64> = r.get("exit_code");
    let out_trunc_i: i64 = r.get("stdout_truncated");
    let err_trunc_i: i64 = r.get("stderr_truncated");
    let stats_raw: Option<String> = r.try_get("stats_json").ok().flatten();
    let (timing, sccache) = match stats_raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) {
        Some(v) => (
            v.get("timing").filter(|x| !x.is_null()).cloned(),
            v.get("sccache").filter(|x| !x.is_null()).cloned(),
        ),
        None => (None, None),
    };
    ExecTaskRecord {
        id: r.get("id"),
        vm_id: r.get("vm_id"),
        exec_id: r.get("exec_id"),
        command: r.get("command"),
        is_build: is_build_i != 0,
        status: r.get("status"),
        exit_code: exit_i.map(|v| v as i32),
        stdout: r.get("stdout"),
        stderr: r.get("stderr"),
        stdout_total_bytes: r.get("stdout_total_bytes"),
        stderr_total_bytes: r.get("stderr_total_bytes"),
        stdout_truncated: out_trunc_i != 0,
        stderr_truncated: err_trunc_i != 0,
        duration_ms: r.get("duration_ms"),
        timing,
        sccache,
        created_at: parse_ts(r.get("created_at")),
        updated_at: parse_ts(r.get("updated_at")),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn parse_ts(raw: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn row_to_vm(r: sqlx::sqlite::SqliteRow) -> VmRecord {
    let labels_raw: String = r.try_get("labels_json").unwrap_or_else(|_| "{}".into());
    let ttl_prot_i: i64 = r.try_get("ttl_protected").unwrap_or(0);
    VmRecord {
        id: r.get("id"),
        name: r.get("name"),
        project_id: r.get("project_id"),
        branch: r.get("branch"),
        state: VmState::from_db(&r.get::<String, _>("state")),
        fork_of: r.get("fork_of"),
        vcpus: r.get::<i64, _>("vcpus") as u32,
        mem_mib: r.get::<i64, _>("mem_mib") as u32,
        volume_path: r.get("volume_path"),
        image: r.try_get("image").ok().flatten(),
        owner: r.try_get("owner").ok().flatten(),
        labels: serde_json::from_str(&labels_raw).unwrap_or_default(),
        created_by: r.try_get("created_by").ok().flatten(),
        token_id: r.try_get("token_id").ok().flatten(),
        accumulated_runtime_secs: r.try_get("accumulated_runtime_secs").unwrap_or(0),
        stopped_ttl_secs: r.try_get("stopped_ttl_secs").ok().flatten(),
        archived_at: r
            .try_get::<Option<String>, _>("archived_at")
            .ok()
            .flatten()
            .map(parse_ts),
        ttl_protected: ttl_prot_i != 0,
        last_active_at: parse_ts(r.get("last_active_at")),
        last_started_at: parse_ts(r.get("last_started_at")),
        created_at: parse_ts(r.get("created_at")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_preserves_terminal_logs_and_truncation_in_both_orders() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let stdout = format!("{}€", "x".repeat(MAX_EXEC_LOG_BYTES - 1));
        let stderr = "terminal marker";
        for (id, cancel_first) in [("task-before", true), ("task-after", false)] {
            let task = ExecTaskRecord {
                id: id.into(),
                vm_id: "vm-test".into(),
                exec_id: format!("exec-{id}"),
                command: "fixture".into(),
                is_build: false,
                status: "running".into(),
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
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            store.insert_exec_task(&task).await.unwrap();
            if cancel_first {
                store.mark_exec_task_cancelled(id).await.unwrap();
            }
            store.update_exec_task(id, "timed_out", Some(124), &stdout, stderr, Some(8000))
                .await.unwrap();
            if !cancel_first {
                store.mark_exec_task_cancelled(id).await.unwrap();
            }
            let saved = store.get_exec_task(id).await.unwrap().unwrap();
            assert_eq!(saved.status, "cancelled");
            assert_eq!(saved.exit_code, Some(124));
            assert_eq!(saved.duration_ms, Some(8000));
            assert_eq!(saved.stdout.len(), MAX_EXEC_LOG_BYTES - 1);
            assert_eq!(saved.stdout_total_bytes, stdout.len() as i64);
            assert!(saved.stdout_truncated);
            assert_eq!(saved.stderr, stderr);
            assert_eq!(saved.stderr_total_bytes, stderr.len() as i64);
            assert!(!saved.stderr_truncated);
        }
    }

    #[tokio::test]
    async fn retains_max_200_exec_logs_and_checks_idempotency() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        for i in 0..205 {
            store
                .record_exec_log("vm-1", &format!("echo {i}"), 0, "ok", "", 5)
                .await
                .unwrap();
        }
        let logs = store.list_exec_logs("vm-1", 300).await.unwrap();
        assert_eq!(logs.len(), 200);
        assert_eq!(logs[0].command, "echo 204");

        let op = OperationRecord {
            id: "op-1".into(),
            idempotency_key: Some("k-1".into()),
            request_hash: "h-1".into(),
            resource_id: "vm-1".into(),
            kind: "create".into(),
            status: "accepted".into(),
            result_json: None,
            created_at: Utc::now(),
        };
        store.insert_operation(&op).await.unwrap();
        assert!(store.find_idempotent_operation("k-1", "h-1").await.unwrap().is_some());
        assert!(matches!(
            store.find_idempotent_operation("k-1", "h-different").await,
            Err(StoreError::IdempotencyConflict)
        ));
    }

    #[tokio::test]
    async fn api_tokens_and_atomic_project_counters() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();

        // Tokens: active lookup, revocation
        let tok = ApiTokenRecord {
            id: "tok-1".into(),
            label: "sess-a".into(),
            owner: Some("sess-a".into()),
            project_id: Some("medivhc-nexus-next".into()),
            allowed_vm_ids: vec![],
            scopes: vec!["*".into()],
            expires_at: None,
            revoked_at: None,
            created_at: Utc::now(),
        };
        store.insert_api_token(&tok, "hash-abc").await.unwrap();
        assert!(store.find_active_api_token_by_hash("hash-abc").await.unwrap().is_some());
        assert!(store.revoke_api_token("tok-1").await.unwrap());
        assert!(store.find_active_api_token_by_hash("hash-abc").await.unwrap().is_none());

        // Atomic counters: seed floor, increment, prevent accidental lowering
        let c1 = store.next_project_counter("demo", "R", Some(272)).await.unwrap();
        assert_eq!(c1.value, 272);
        let c2 = store.next_project_counter("demo", "R", None).await.unwrap();
        assert_eq!(c2.value, 273);
        let c3 = store.next_project_counter("demo", "R", Some(270)).await.unwrap();
        assert_eq!(c3.value, 274);
        assert!(matches!(
            store.set_project_counter("demo", "R", 200, false).await,
            Err(StoreError::OperationConflict)
        ));
        let c4 = store.set_project_counter("demo", "R", 300, false).await.unwrap();
        assert_eq!(c4.value, 300);
        let c5 = store.set_project_counter("demo", "R", 10, true).await.unwrap();
        assert_eq!(c5.value, 10);
    }

    #[tokio::test]
    async fn runtime_accumulation_archive_and_safe_ttl_candidates() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let now = Utc::now();
        let old_started = now - ChronoDuration::seconds(120);
        let old_active = now - ChronoDuration::seconds(600);

        let legacy_stopped = VmRecord {
            id: "vm-legacy".into(),
            name: "vm-legacy".into(),
            project_id: "proj-a".into(),
            branch: "main".into(),
            state: VmState::Stopped,
            fork_of: None,
            vcpus: 2,
            mem_mib: 2048,
            volume_path: Some("/tmp/nonexistent-legacy.img".into()),
            image: None,
            owner: Some("alice".into()),
            labels: Default::default(),
            created_by: None,
            token_id: None,
            accumulated_runtime_secs: 0,
            stopped_ttl_secs: None,
            archived_at: None,
            ttl_protected: false,
            last_active_at: old_active,
            last_started_at: old_started,
            created_at: now - ChronoDuration::days(1),
        };
        store.insert_vm(&legacy_stopped).await.unwrap();

        let running_vm = VmRecord {
            id: "vm-run".into(),
            name: "vm-run".into(),
            project_id: "proj-a".into(),
            branch: "feat/x".into(),
            state: VmState::Running,
            fork_of: None,
            vcpus: 4,
            mem_mib: 4096,
            volume_path: None,
            image: Some("android-build-v1".into()),
            owner: Some("alice".into()),
            labels: Default::default(),
            created_by: None,
            token_id: Some("tok-1".into()),
            accumulated_runtime_secs: 10,
            stopped_ttl_secs: Some(300),
            archived_at: None,
            ttl_protected: false,
            last_active_at: old_active,
            last_started_at: old_started,
            created_at: now,
        };
        store.insert_vm(&running_vm).await.unwrap();

        // Running -> Paused accumulates ~120s
        store.update_vm_state("vm-run", VmState::Paused, false).await.unwrap();
        let paused = store.get_vm("vm-run").await.unwrap().unwrap();
        assert_eq!(paused.state, VmState::Paused);
        assert!(paused.accumulated_runtime_secs >= 125, "got {}", paused.accumulated_runtime_secs);
        assert_eq!(paused.image.as_deref(), Some("android-build-v1"));

        // Backdate last_active_at to simulate stopped VM past TTL
        sqlx::query("UPDATE vms SET state = 'stopped', last_active_at = ?1 WHERE id = 'vm-run'")
            .bind(old_active.to_rfc3339())
            .execute(&store.pool)
            .await
            .unwrap();

        // With global_ttl_secs = 0 ("off"), ONLY vm-run (opt-in stopped_ttl_secs=300) is selected;
        // vm-legacy (stopped_ttl_secs = NULL) is untouched!
        let cands = store.list_ttl_candidates(Utc::now(), 0, None).await.unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].id, "vm-run");

        // Protecting vm-run shields it
        store.set_vm_ttl("vm-run", Some(300), true).await.unwrap();
        sqlx::query("UPDATE vms SET last_active_at = ?1 WHERE id = 'vm-run'")
            .bind(old_active.to_rfc3339())
            .execute(&store.pool)
            .await
            .unwrap();
        assert!(store.list_ttl_candidates(Utc::now(), 0, None).await.unwrap().is_empty());

        // Archive vm-legacy transitions Stopped -> Archived and clears volume_path
        assert!(store.archive_vm("vm-legacy").await.unwrap());
        let arch = store.get_vm("vm-legacy").await.unwrap().unwrap();
        assert_eq!(arch.state, VmState::Archived);
        assert!(arch.volume_path.is_none());
        assert!(arch.archived_at.is_some());
        assert!(!store.archive_vm("vm-legacy").await.unwrap());

        // Running -> Stopped and Running -> Deleted accumulate elapsed runtime_secs
        let vm_stop = VmRecord {
            id: "vm-stop-acc".into(),
            name: "vm-stop-acc".into(),
            project_id: "proj-a".into(),
            branch: "main".into(),
            state: VmState::Running,
            fork_of: None,
            vcpus: 2,
            mem_mib: 1024,
            volume_path: None,
            image: None,
            owner: Some("alice".into()),
            labels: Default::default(),
            created_by: None,
            token_id: None,
            accumulated_runtime_secs: 20,
            stopped_ttl_secs: None,
            archived_at: None,
            ttl_protected: false,
            last_active_at: now,
            last_started_at: now - ChronoDuration::seconds(50),
            created_at: now,
        };
        store.insert_vm(&vm_stop).await.unwrap();
        store.update_vm_state("vm-stop-acc", VmState::Stopped, false).await.unwrap();
        let stopped_rec = store.get_vm("vm-stop-acc").await.unwrap().unwrap();
        assert_eq!(stopped_rec.state, VmState::Stopped);
        assert!(stopped_rec.accumulated_runtime_secs >= 68, "got {}", stopped_rec.accumulated_runtime_secs);

        let vm_del = VmRecord {
            id: "vm-del-acc".into(),
            name: "vm-del-acc".into(),
            last_started_at: now - ChronoDuration::seconds(40),
            ..vm_stop
        };
        store.insert_vm(&vm_del).await.unwrap();
        store.soft_delete_vm("vm-del-acc").await.unwrap();
        let all_incl = store.list_all_vms(true).await.unwrap();
        let del_rec = all_incl.into_iter().find(|v| v.id == "vm-del-acc").unwrap();
        assert_eq!(del_rec.state, VmState::Deleted);
        assert!(del_rec.accumulated_runtime_secs >= 58, "got {}", del_rec.accumulated_runtime_secs);
    }

    #[tokio::test]
    async fn cache_namespaces_lru_quotas_and_cost_report() {
        let store = BoxdStore::connect("sqlite::memory:").await.unwrap();
        let now = Utc::now();

        let ns = CacheNamespaceRecord {
            id: "ns-1".into(),
            project_id: "proj-a".into(),
            branch: "feat/x".into(),
            prefix: "projects/proj-a/branches/feat-x/".into(),
            vm_id: Some("vm-1".into()),
            owner: Some("alice".into()),
            token_id: Some("tok-1".into()),
            access_key: "bxc_test1".into(),
            secret_key: "sec_test1".into(),
            writable: true,
            allow_protected_write: false,
            fallback_prefixes: vec!["medivhc-nexus-next/".into()],
            max_bytes: Some(1000),
            revoked_at: None,
            created_at: now,
        };
        store.insert_cache_namespace(&ns).await.unwrap();
        assert!(store.find_active_cache_namespace_by_access_key("bxc_test1").await.unwrap().is_some());

        // Insert protected + 2 evictable objects; touch oldest to make second-oldest LRU
        store.upsert_cache_object(&CacheObjectRecord {
            object_key: "medivhc-nexus-next/keep".into(),
            bucket: "boxd-sccache".into(),
            namespace_id: None,
            project_id: Some("medivhc-nexus-next".into()),
            branch: Some("main".into()),
            owner: None,
            token_id: None,
            size_bytes: 500,
            protected: true,
            last_accessed_at: now - ChronoDuration::hours(10),
            created_at: now - ChronoDuration::hours(10),
        }).await.unwrap();

        store.upsert_cache_object(&CacheObjectRecord {
            object_key: "projects/proj-a/branches/feat-x/obj1".into(),
            bucket: "boxd-sccache".into(),
            namespace_id: Some("ns-1".into()),
            project_id: Some("proj-a".into()),
            branch: Some("feat/x".into()),
            owner: Some("alice".into()),
            token_id: Some("tok-1".into()),
            size_bytes: 300,
            protected: false,
            last_accessed_at: now - ChronoDuration::minutes(20),
            created_at: now - ChronoDuration::minutes(20),
        }).await.unwrap();

        store.upsert_cache_object(&CacheObjectRecord {
            object_key: "projects/proj-a/branches/feat-x/obj2".into(),
            bucket: "boxd-sccache".into(),
            namespace_id: Some("ns-1".into()),
            project_id: Some("proj-a".into()),
            branch: Some("feat/x".into()),
            owner: Some("alice".into()),
            token_id: Some("tok-1".into()),
            size_bytes: 400,
            protected: false,
            last_accessed_at: now - ChronoDuration::minutes(10),
            created_at: now - ChronoDuration::minutes(10),
        }).await.unwrap();

        // Touch obj1 so obj2 becomes the LRU candidate
        store.touch_cache_object_access("projects/proj-a/branches/feat-x/obj1", now).await.unwrap();

        let lru = store.list_lru_evictable_cache_objects(None, false, 10).await.unwrap();
        assert_eq!(lru.len(), 2);
        assert_eq!(lru[0].object_key, "projects/proj-a/branches/feat-x/obj2");
        assert_eq!(lru[1].object_key, "projects/proj-a/branches/feat-x/obj1");

        let stats = store.cache_stats().await.unwrap();
        assert_eq!(stats.total_bytes, 1200);
        assert_eq!(stats.protected_bytes, 500);
        assert_eq!(stats.evictable_bytes, 700);

        // Quota + Cost report
        store.upsert_quota(&QuotaRecord {
            scope_type: QuotaScopeType::Project,
            scope_id: "proj-a".into(),
            max_vms: Some(1),
            max_running_vms: Some(1),
            max_disk_bytes: None,
            max_runtime_secs: None,
            max_cache_bytes: Some(500),
            updated_at: now,
        }).await.unwrap();

        let report = store.build_cost_report(None, None, None, None, false).await.unwrap();
        let proj_a = report.by_project.iter().find(|p| p.scope_id == "proj-a").unwrap();
        assert_eq!(proj_a.cache_bytes, 700);
        assert!(proj_a.quota_exceeded.contains(&"max_cache_bytes".to_string()));

        assert_eq!(store.revoke_cache_namespaces_for_vm("vm-1").await.unwrap(), 1);
        assert!(store.find_active_cache_namespace_by_access_key("bxc_test1").await.unwrap().is_none());
    }
}
