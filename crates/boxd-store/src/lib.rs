use anyhow::{Context, Result};
use boxd_domain::vm::{VmRecord, VmState};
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
        // Enable WAL + busy_timeout so concurrent control-plane/stats reads never stall 1-5s
        // behind snapshot/exec writes (addresses journal slow statements & C1 resets).
        for pragma in [
            "PRAGMA journal_mode = WAL;",
            "PRAGMA synchronous = NORMAL;",
            "PRAGMA busy_timeout = 5000;",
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
                owner TEXT,
                labels_json TEXT NOT NULL DEFAULT '{}',
                created_by TEXT,
                token_id TEXT,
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
            "#,
        )
        .execute(&self.pool)
        .await?;
        // Safe idempotent column additions for existing databases upgraded from v2.0-v2.6.
        for col_sql in [
            "ALTER TABLE exec_tasks ADD COLUMN stdout_total_bytes INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stderr_total_bytes INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stdout_truncated INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE exec_tasks ADD COLUMN stderr_truncated INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE vms ADD COLUMN owner TEXT",
            "ALTER TABLE vms ADD COLUMN labels_json TEXT NOT NULL DEFAULT '{}'",
            "ALTER TABLE vms ADD COLUMN created_by TEXT",
            "ALTER TABLE vms ADD COLUMN token_id TEXT",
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
                vcpus, mem_mib, volume_path, owner, labels_json, created_by, token_id,
                last_active_at, last_started_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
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
        .bind(&vm.owner)
        .bind(&labels_json)
        .bind(&vm.created_by)
        .bind(&vm.token_id)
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

    /// Soft-deletes a VM and renames its unique `name` so the original name can be reused (B7).
    pub async fn soft_delete_vm(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let archived_suffix = format!("__del_{id}");
        sqlx::query("UPDATE vms SET state = 'deleted', name = name || ?1, last_active_at = ?2 WHERE id = ?3")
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

    pub async fn update_vm_state(&self, id: &str, state: VmState, touch_started: bool) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        if touch_started {
            sqlx::query("UPDATE vms SET state = ?1, last_active_at = ?2, last_started_at = ?2 WHERE id = ?3")
                .bind(state.as_str())
                .bind(&now)
                .bind(id)
                .execute(&self.pool)
                .await?;
        } else {
            sqlx::query("UPDATE vms SET state = ?1, last_active_at = ?2 WHERE id = ?3")
                .bind(state.as_str())
                .bind(&now)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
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

        sqlx::query(
            r#"
            DELETE FROM exec_logs
            WHERE vm_id = ?1 AND id NOT IN (
                SELECT id FROM exec_logs WHERE vm_id = ?1 ORDER BY id DESC LIMIT ?2
            )
            "#,
        )
        .bind(vm_id)
        .bind(MAX_EXEC_LOGS_PER_VM)
        .execute(&self.pool)
        .await?;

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
            SET status = ?1, exit_code = ?2, stdout = ?3, stderr = ?4,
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
        let _ = sqlx::query(
            r#"
            DELETE FROM vm_events
            WHERE vm_id = ?1 AND id NOT IN (
                SELECT id FROM vm_events WHERE vm_id = ?1 ORDER BY id DESC LIMIT ?2
            )
            "#,
        )
        .bind(vm_id)
        .bind(MAX_VM_EVENTS_PER_VM)
        .execute(&self.pool)
        .await;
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
        owner: r.try_get("owner").ok().flatten(),
        labels: serde_json::from_str(&labels_raw).unwrap_or_default(),
        created_by: r.try_get("created_by").ok().flatten(),
        token_id: r.try_get("token_id").ok().flatten(),
        last_active_at: parse_ts(r.get("last_active_at")),
        last_started_at: parse_ts(r.get("last_started_at")),
        created_at: parse_ts(r.get("created_at")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
