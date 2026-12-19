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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyDecision {
    Allow { injected_bearer: String },
    Unauthorized,
    ForbiddenHost(String),
}

/// In-memory registry mapping ephemeral capability tokens to host-held secrets
/// with explicit host allow-listing.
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
            },
        );
    }

    pub async fn revoke_for_vm(&self, vm_id: &str) {
        let mut guard = self.bindings.write().await;
        guard.retain(|_, v| v.vm_id != vm_id);
    }

    /// Evaluates whether a guest request carrying `cap_token` may reach `target_host`,
    /// returning the real Bearer token only when both the capability and host match.
    pub async fn authorize(&self, cap_token: &str, target_host: &str) -> ProxyDecision {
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
}
