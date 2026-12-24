use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSpec {
    pub project: ProjectMeta,
    #[serde(default)]
    pub runtime: RuntimeSpec,
    #[serde(default)]
    pub fingerprint: FingerprintSpec,
    #[serde(default)]
    pub cache: CacheSpec,
    #[serde(default)]
    pub warmup: WarmupSpec,
    #[serde(default)]
    pub verify: VerifySpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub id: String,
    pub repo_url: String,
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default = "default_workdir")]
    pub workdir: String,
}

fn default_branch() -> String {
    "main".to_string()
}

fn default_workdir() -> String {
    "/data/workspace".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSpec {
    #[serde(default = "default_vcpus")]
    pub default_vcpus: u32,
    #[serde(default = "default_mem_mib")]
    pub default_mem_mib: u32,
    #[serde(default = "default_true")]
    pub isolated_network_namespace: bool,
    #[serde(default)]
    pub image: Option<String>,
}

fn default_vcpus() -> u32 {
    4
}

fn default_mem_mib() -> u32 {
    2048
}

fn default_true() -> bool {
    true
}

impl Default for RuntimeSpec {
    fn default() -> Self {
        Self {
            default_vcpus: default_vcpus(),
            default_mem_mib: default_mem_mib(),
            isolated_network_namespace: true,
            image: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FingerprintSpec {
    #[serde(default)]
    pub lockfiles: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheSpec {
    pub sccache_namespace: Option<String>,
    #[serde(default)]
    pub shared_artifact_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WarmupSpec {
    #[serde(default)]
    pub steps: Vec<WarmupStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WarmupStep {
    pub name: String,
    pub cmd: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifySpec {
    pub lint_cmd: Option<String>,
    pub selective_plan_cmd: Option<String>,
    pub test_cmd: Option<String>,
}

/// Scoped `sccache` namespace grant bound to a project/branch (and optionally a VM/owner/token).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheNamespaceRecord {
    pub id: String,
    pub project_id: String,
    pub branch: String,
    pub prefix: String,
    pub vm_id: Option<String>,
    pub owner: Option<String>,
    pub token_id: Option<String>,
    pub access_key: String,
    /// Server-side HMAC secret used for AWS SigV4 verification; never serialized in listings.
    #[serde(skip_serializing)]
    pub secret_key: String,
    pub writable: bool,
    pub allow_protected_write: bool,
    #[serde(default)]
    pub fallback_prefixes: Vec<String>,
    pub max_bytes: Option<u64>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Tracked S3 object metadata for LRU cache eviction & per-scope cache accounting (#9/#10).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheObjectRecord {
    pub object_key: String,
    pub bucket: String,
    pub namespace_id: Option<String>,
    pub project_id: Option<String>,
    pub branch: Option<String>,
    pub owner: Option<String>,
    pub token_id: Option<String>,
    pub size_bytes: u64,
    pub protected: bool,
    pub last_accessed_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheScopeStats {
    pub scope: String,
    pub total_bytes: u64,
    pub object_count: u64,
    pub protected_bytes: u64,
    pub evictable_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub total_bytes: u64,
    pub object_count: u64,
    pub protected_bytes: u64,
    pub evictable_bytes: u64,
    pub by_project: Vec<CacheScopeStats>,
    pub by_namespace: Vec<CacheScopeStats>,
    pub by_owner: Vec<CacheScopeStats>,
    pub by_token: Vec<CacheScopeStats>,
}

impl ProjectSpec {
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let spec: Self = toml::from_str(input).context("failed to parse boxd-project.toml")?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<()> {
        if self.project.id.trim().is_empty() {
            bail!("project.id must not be empty");
        }
        if self.project.repo_url.trim().is_empty() {
            bail!("project.repo_url must not be empty");
        }
        // Per ADR-006, fixed `/data/workspace` preserves sccache hit rates.
        if self.project.workdir != "/data/workspace" {
            bail!(
                "project.workdir must be /data/workspace for sccache cache alignment (got {})",
                self.project.workdir
            );
        }
        if self.runtime.default_vcpus == 0 || self.runtime.default_mem_mib < 256 {
            bail!("invalid runtime sizing: vcpus >= 1 and mem_mib >= 256 required");
        }
        Ok(())
    }

    /// Computes a deterministic SHA-256 fingerprint across all declared lockfiles.
    pub fn compute_fingerprint(&self, repo_root: &Path) -> Result<String> {
        let mut hasher = Sha256::new();
        let mut files = self.fingerprint.lockfiles.clone();
        files.sort();
        for rel in files {
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            let full = repo_root.join(&rel);
            if full.is_file() {
                let bytes = std::fs::read(&full)
                    .with_context(|| format!("failed to read lockfile {}", full.display()))?;
                hasher.update(&bytes);
            } else {
                hasher.update(b"<MISSING>");
            }
            hasher.update(b"\n");
        }
        Ok(hex::encode(hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nexus_next_recipe() {
        let toml = r#"
[project]
id = "medivhc-nexus-next"
repo_url = "https://github.com/medivhc/nexus-next"
default_branch = "main"
workdir = "/data/workspace"

[runtime]
image = "android-build-v1"

[fingerprint]
lockfiles = ["Cargo.lock", "rust-toolchain.toml"]

[[warmup.steps]]
name = "clippy"
cmd = "cargo clippy --all-targets"
"#;
        let spec = ProjectSpec::from_toml_str(toml).unwrap();
        assert_eq!(spec.project.id, "medivhc-nexus-next");
        assert_eq!(spec.runtime.image.as_deref(), Some("android-build-v1"));
        assert_eq!(spec.warmup.steps.len(), 1);
    }

    #[test]
    fn rejects_non_fixed_workdir() {
        let toml = r#"
[project]
id = "bad"
repo_url = "https://github.com/a/b"
workdir = "/tmp/other"
"#;
        assert!(ProjectSpec::from_toml_str(toml).is_err());
    }
}
