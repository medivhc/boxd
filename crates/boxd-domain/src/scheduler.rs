use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Resource scheduling policy implementing D5:
/// - Two-tier idle downgrade (`Running` -> `Paused` -> `Stopped`)
/// - LRU 5-minute minimum residency TTL (anti-thrash cooldown)
/// - Bounded concurrent compilation slots
/// - Optional stopped-VM auto-TTL archive/reclaim (`off` by default)
#[derive(Debug, Clone)]
pub struct SchedulerPolicy {
    pub min_residency_secs: i64,
    pub idle_pause_secs: i64,
    pub paused_stop_secs: i64,
    pub max_paused_vms: usize,
    pub max_concurrent_builds: usize,
    /// `"off"` | `"dry_run"` | `"archive"` | `"reclaim"`
    pub stopped_ttl_mode: String,
    /// Global stopped TTL in seconds (`0` = disabled unless VM opts in via `stopped_ttl_secs`).
    pub stopped_ttl_secs: i64,
    /// Optional cutoff: VMs created before this timestamp are excluded from global TTL sweeps.
    pub ttl_grace_cutoff: Option<DateTime<Utc>>,
}

impl Default for SchedulerPolicy {
    /// Scaled default suitable for a 15 GiB RAM L0 host (6–8 GiB L1).
    fn default() -> Self {
        Self {
            min_residency_secs: 300, // 5 minutes cooldown
            idle_pause_secs: 1800,   // 30 minutes idle -> pause (or stop in Phase 1)
            paused_stop_secs: 21600, // 6 hours paused -> downgrade to stopped
            max_paused_vms: 4,
            max_concurrent_builds: 2,
            stopped_ttl_mode: "off".to_string(),
            stopped_ttl_secs: 0,
            ttl_grace_cutoff: None,
        }
    }
}

impl SchedulerPolicy {
    /// Returns true if a VM started/resumed at `last_started_at` is eligible for LRU eviction.
    pub fn can_evict_lru(&self, last_started_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        now.signed_duration_since(last_started_at) >= ChronoDuration::seconds(self.min_residency_secs)
    }

    pub fn remaining_cooldown_secs(&self, last_started_at: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
        let elapsed = now.signed_duration_since(last_started_at).num_seconds();
        (self.min_residency_secs - elapsed).max(0)
    }

    pub fn should_downgrade_paused(&self, paused_since: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        now.signed_duration_since(paused_since) >= ChronoDuration::seconds(self.paused_stop_secs)
    }

    pub fn normalized_ttl_mode(&self) -> &str {
        match self.stopped_ttl_mode.trim() {
            "dry_run" | "archive" | "reclaim" | "off" => self.stopped_ttl_mode.trim(),
            _ => "off",
        }
    }

    pub fn is_global_ttl_active(&self) -> bool {
        self.stopped_ttl_secs > 0 && self.normalized_ttl_mode() != "off"
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum QuotaScopeType {
    Project,
    Owner,
    Token,
}

impl QuotaScopeType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Owner => "owner",
            Self::Token => "token",
        }
    }

    pub fn from_db(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "project" => Some(Self::Project),
            "owner" => Some(Self::Owner),
            "token" => Some(Self::Token),
            _ => None,
        }
    }
}

impl fmt::Display for QuotaScopeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
#[error("unknown quota scope type: {0}")]
pub struct ParseQuotaScopeTypeError(pub String);

impl FromStr for QuotaScopeType {
    type Err = ParseQuotaScopeTypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_db(s).ok_or_else(|| ParseQuotaScopeTypeError(s.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaRecord {
    pub scope_type: QuotaScopeType,
    pub scope_id: String,
    pub max_vms: Option<i64>,
    pub max_running_vms: Option<i64>,
    pub max_disk_bytes: Option<i64>,
    pub max_runtime_secs: Option<i64>,
    pub max_cache_bytes: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaViolation {
    pub scope_type: QuotaScopeType,
    pub scope_id: String,
    pub metric: String,
    pub limit: i64,
    pub current: i64,
    pub requested: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmStateCounts {
    pub running: usize,
    pub paused: usize,
    pub stopped: usize,
    pub archived: usize,
    pub deleted: usize,
    pub error: usize,
    pub creating: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScopeCostSummary {
    pub scope_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub vm_count: usize,
    pub by_state: VmStateCounts,
    pub runtime_secs: i64,
    pub vcpu_hours: f64,
    pub mem_gib_hours: f64,
    pub exec_duration_ms: i64,
    pub disk_actual_bytes: u64,
    pub disk_apparent_bytes: u64,
    pub mem_snapshot_bytes: u64,
    pub cache_bytes: u64,
    pub cache_objects: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<QuotaRecord>,
    #[serde(default)]
    pub quota_exceeded: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostTotals {
    pub vm_count: usize,
    pub by_state: VmStateCounts,
    pub runtime_secs: i64,
    pub vcpu_hours: f64,
    pub mem_gib_hours: f64,
    pub exec_duration_ms: i64,
    pub disk_actual_bytes: u64,
    pub disk_apparent_bytes: u64,
    pub mem_snapshot_bytes: u64,
    pub cache_bytes: u64,
    pub cache_objects: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostReport {
    pub totals: CostTotals,
    pub by_project: Vec<ScopeCostSummary>,
    pub by_owner: Vec<ScopeCostSummary>,
    pub by_token: Vec<ScopeCostSummary>,
}

#[derive(Clone)]
pub struct BuildSemaphore {
    inner: Arc<Semaphore>,
    capacity: usize,
    waiting: Arc<AtomicUsize>,
    avg_build_ms: Arc<AtomicU64>,
    completed_builds: Arc<AtomicU64>,
}

impl BuildSemaphore {
    pub fn new(max_concurrent_builds: usize) -> Self {
        let cap = max_concurrent_builds.max(1);
        Self {
            inner: Arc::new(Semaphore::new(cap)),
            capacity: cap,
            waiting: Arc::new(AtomicUsize::new(0)),
            avg_build_ms: Arc::new(AtomicU64::new(30_000)), // sensible 30s initial estimate
            completed_builds: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn available(&self) -> usize {
        self.inner.available_permits()
    }

    pub fn queue_depth(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    pub fn avg_build_ms(&self) -> u64 {
        self.avg_build_ms.load(Ordering::Relaxed)
    }

    /// Estimated wait time in seconds for a newly queued build.
    pub fn estimated_wait_secs(&self) -> u64 {
        if self.available() > 0 && self.queue_depth() == 0 {
            return 0;
        }
        let pos = self.queue_depth() + 1;
        let waves = (pos + self.capacity - 1) / self.capacity;
        ((waves as u64) * self.avg_build_ms() + 999) / 1000
    }

    /// Updates rolling EMA of build durations so queue ETA adapts to workload.
    pub fn record_build_duration_ms(&self, ms: u64) {
        let count = self.completed_builds.fetch_add(1, Ordering::Relaxed);
        if count == 0 {
            self.avg_build_ms.store(ms.max(100), Ordering::Relaxed);
        } else {
            let prev = self.avg_build_ms.load(Ordering::Relaxed);
            let next = (prev * 3 + ms.max(100)) / 4;
            self.avg_build_ms.store(next, Ordering::Relaxed);
        }
    }

    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let permit = self
            .inner
            .clone()
            .acquire_owned()
            .await
            .expect("build semaphore is never closed");
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        permit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_five_minute_cooldown() {
        let p = SchedulerPolicy::default();
        assert_eq!(p.stopped_ttl_mode, "off");
        assert_eq!(p.stopped_ttl_secs, 0);
        assert!(p.ttl_grace_cutoff.is_none());
        let now = Utc::now();
        assert!(!p.can_evict_lru(now - ChronoDuration::seconds(120), now));
        assert_eq!(p.remaining_cooldown_secs(now - ChronoDuration::seconds(120), now), 180);
        assert!(p.can_evict_lru(now - ChronoDuration::seconds(301), now));
        assert_eq!(p.remaining_cooldown_secs(now - ChronoDuration::seconds(301), now), 0);
    }
}
