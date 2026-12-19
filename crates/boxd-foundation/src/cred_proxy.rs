//! Lightweight host-side credential proxy (Phase 2 SOTA, modeled after `trailofbits/coop` `coop-proxy`).
//! Real GitHub PATs / API keys stay strictly inside L1 host memory and NEVER enter L2 guest memory.
//! Guests hold only an ephemeral per-VM capability token (`cap_...`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityBinding {
    pub vm_id: String,
    pub secret_name: String,
    pub real_token: String,
    pub allowed_hosts: HashSet<String>,
    /// Optional URL path prefixes (e.g. `["/medivhc/nexus-next", "/repos/medivhc/nexus-next"]`).
    /// When non-empty, requests to paths outside these prefixes are rejected with `ForbiddenPath`.
    #[serde(default)]
    pub allowed_path_prefixes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyDecision {
    Allow { injected_bearer: String },
    Unauthorized,
    ForbiddenHost(String),
    ForbiddenPath(String),
}

/// In-memory registry mapping ephemeral capability tokens to host-held secrets
/// with explicit host and optional URL path-prefix allow-listing.
#[derive(Clone, Default)]
pub struct CredentialProxy {
    bindings: Arc<RwLock<HashMap<String, CapabilityBinding>>>,
}

impl CredentialProxy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn default_github_hosts() -> HashSet<String> {
        ["github.com", "api.github.com"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    pub async fn register(
        &self,
        cap_token: impl Into<String>,
        vm_id: impl Into<String>,
        secret_name: impl Into<String>,
        real_token: impl Into<String>,
        allowed_hosts: HashSet<String>,
    ) {
        self.register_scoped(cap_token, vm_id, secret_name, real_token, allowed_hosts, Vec::new())
            .await;
    }

    pub async fn register_scoped(
        &self,
        cap_token: impl Into<String>,
        vm_id: impl Into<String>,
        secret_name: impl Into<String>,
        real_token: impl Into<String>,
        allowed_hosts: HashSet<String>,
        allowed_path_prefixes: Vec<String>,
    ) {
        let mut guard = self.bindings.write().await;
        guard.insert(
            cap_token.into(),
            CapabilityBinding {
                vm_id: vm_id.into(),
                secret_name: secret_name.into(),
                real_token: real_token.into(),
                allowed_hosts: allowed_hosts
                    .into_iter()
                    .map(|h| h.to_ascii_lowercase())
                    .collect(),
                allowed_path_prefixes,
            },
        );
    }

    pub async fn revoke_for_vm(&self, vm_id: &str) {
        let mut guard = self.bindings.write().await;
        guard.retain(|_, v| v.vm_id != vm_id);
    }

    pub async fn authorize(&self, cap_token: &str, target_host: &str) -> ProxyDecision {
        self.authorize_url(cap_token, target_host, "/").await
    }

    /// Evaluates whether a guest request carrying `cap_token` may reach `target_host` + `path`,
    /// returning the real Bearer token only when capability, host, and path-prefix all match.
    pub async fn authorize_url(
        &self,
        cap_token: &str,
        target_host: &str,
        path: &str,
    ) -> ProxyDecision {
        let guard = self.bindings.read().await;
        let Some(binding) = guard.get(cap_token) else {
            return ProxyDecision::Unauthorized;
        };
        let host_norm = target_host
            .split(':')
            .next()
            .unwrap_or(target_host)
            .to_ascii_lowercase();
        if !binding.allowed_hosts.contains(&host_norm) {
            return ProxyDecision::ForbiddenHost(host_norm);
        }
        if !binding.allowed_path_prefixes.is_empty() {
            if path.contains("..")
                || !binding
                    .allowed_path_prefixes
                    .iter()
                    .any(|p| path.starts_with(p))
            {
                return ProxyDecision::ForbiddenPath(path.to_string());
            }
        }
        ProxyDecision::Allow {
            injected_bearer: binding.real_token.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enforces_capability_and_host_allowlist() {
        let proxy = CredentialProxy::new();
        proxy
            .register(
                "cap_vm1_abc",
                "vm-1",
                "github_pat",
                "ghp_real_never_in_guest",
                CredentialProxy::default_github_hosts(),
            )
            .await;

        assert_eq!(
            proxy.authorize("cap_vm1_abc", "api.github.com:443").await,
            ProxyDecision::Allow {
                injected_bearer: "ghp_real_never_in_guest".to_string()
            }
        );
        assert_eq!(
            proxy.authorize("cap_vm1_abc", "evil.example.com").await,
            ProxyDecision::ForbiddenHost("evil.example.com".to_string())
        );
        assert_eq!(
            proxy.authorize("cap_wrong", "github.com").await,
            ProxyDecision::Unauthorized
        );

        proxy.revoke_for_vm("vm-1").await;
        assert_eq!(
            proxy.authorize("cap_vm1_abc", "github.com").await,
            ProxyDecision::Unauthorized
        );
    }

    #[tokio::test]
    async fn enforces_single_repo_path_prefix_and_blocks_traversal() {
        let proxy = CredentialProxy::new();
        proxy
            .register_scoped(
                "cap_scoped",
                "vm-2",
                "repo_pat",
                "ghp_single_repo",
                CredentialProxy::default_github_hosts(),
                vec!["/medivhc/nexus-next".into(), "/repos/medivhc/nexus-next".into()],
            )
            .await;

        assert!(matches!(
            proxy.authorize_url("cap_scoped", "github.com", "/medivhc/nexus-next.git/info/refs").await,
            ProxyDecision::Allow { .. }
        ));
        assert_eq!(
            proxy.authorize_url("cap_scoped", "api.github.com", "/repos/other/secret").await,
            ProxyDecision::ForbiddenPath("/repos/other/secret".to_string())
        );
        assert_eq!(
            proxy.authorize_url("cap_scoped", "github.com", "/medivhc/nexus-next/../other").await,
            ProxyDecision::ForbiddenPath("/medivhc/nexus-next/../other".to_string())
        );
    }
}
