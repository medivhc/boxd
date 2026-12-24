use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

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
    Archived,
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
            Self::Archived => "archived",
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
            "archived" => Self::Archived,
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
                | (Stopped, Running | Archived | Deleted)
                | (Archived, Deleted)
                | (Error, Stopped | Archived | Deleted)
        )
    }
}

impl fmt::Display for VmState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
#[error("unknown VM state: {0}")]
pub struct ParseVmStateError(pub String);

impl FromStr for VmState {
    type Err = ParseVmStateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "creating" => Ok(Self::Creating),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "stopped" => Ok(Self::Stopped),
            "archived" => Ok(Self::Archived),
            "error" => Ok(Self::Error),
            "deleted" => Ok(Self::Deleted),
            other => Err(ParseVmStateError(other.to_string())),
        }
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
    pub image: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub token_id: Option<String>,
    #[serde(default)]
    pub accumulated_runtime_secs: i64,
    #[serde(default)]
    pub stopped_ttl_secs: Option<i64>,
    #[serde(default)]
    pub archived_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ttl_protected: bool,
    pub last_active_at: DateTime<Utc>,
    pub last_started_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl VmRecord {
    /// Returns effective accumulated runtime in seconds, including any active `Running` window.
    pub fn effective_runtime_secs(&self, now: DateTime<Utc>) -> i64 {
        let live = if self.state == VmState::Running {
            now.signed_duration_since(self.last_started_at)
                .num_seconds()
                .max(0)
        } else {
            0
        };
        self.accumulated_runtime_secs.saturating_add(live)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityLease {
    pub vm_id: String,
    pub task_id: String,
    pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_state_archived_roundtrip_and_transitions() {
        assert_eq!(VmState::Archived.as_str(), "archived");
        assert_eq!(VmState::Archived.to_string(), "archived");
        assert_eq!(VmState::from_db("archived"), VmState::Archived);
        assert_eq!("archived".parse::<VmState>().unwrap(), VmState::Archived);
        assert_eq!("ARCHIVED".parse::<VmState>().unwrap(), VmState::Archived);
        assert!("bogus".parse::<VmState>().is_err());

        assert!(VmState::Stopped.can_transition_to(VmState::Archived));
        assert!(VmState::Archived.can_transition_to(VmState::Deleted));
        assert!(!VmState::Archived.can_transition_to(VmState::Running));
        assert!(!VmState::Running.can_transition_to(VmState::Archived));
    }
}
