use std::path::Path;

use anyhow::{Context, Result, bail};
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

[fingerprint]
lockfiles = ["Cargo.lock", "rust-toolchain.toml"]

[[warmup.steps]]
name = "clippy"
cmd = "cargo clippy --all-targets"
"#;
        let spec = ProjectSpec::from_toml_str(toml).unwrap();
        assert_eq!(spec.project.id, "medivhc-nexus-next");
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
