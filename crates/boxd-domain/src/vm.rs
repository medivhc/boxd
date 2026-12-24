use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Creating,
    Running,
    Paused,
    Stopped,
    Error,
    Deleted,
}

impl VmState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Error => "error",
            Self::Deleted => "deleted",
        }
    }

    pub fn from_db(raw: &str) -> Self {
        match raw {
            "creating" => Self::Creating,
            "running" => Self::Running,
            "paused" => Self::Paused,
            "stopped" => Self::Stopped,
            "error" => Self::Error,
            "deleted" => Self::Deleted,
            _ => Self::Error,
        }
    }

    pub fn can_transition_to(&self, next: Self) -> bool {
        use VmState::*;
        matches!(
            (*self, next),
            (Creating, Running | Error | Deleted)
                | (Running, Paused | Stopped | Error | Deleted)
                | (Paused, Running | Stopped | Error | Deleted)
                | (Stopped, Running | Deleted)
                | (Error, Stopped | Deleted)
        )
    }
}

#[derive(Debug, Error)]
pub enum VmTransitionError {
    #[error("invalid VM state transition: {from:?} -> {to:?}")]
    InvalidTransition { from: VmState, to: VmState },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmRecord {
    pub id: String,
    pub name: String,
    pub project_id: String,
    pub branch: String,
    pub state: VmState,
    pub fork_of: Option<String>,
    pub vcpus: u32,
    pub mem_mib: u32,
    pub volume_path: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub token_id: Option<String>,
    pub last_active_at: DateTime<Utc>,
    pub last_started_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityLease {
    pub vm_id: String,
    pub task_id: String,
    pub expires_at: DateTime<Utc>,
}
