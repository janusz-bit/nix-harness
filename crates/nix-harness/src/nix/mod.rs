pub mod devshell;
pub mod provision;
pub mod verify;

pub use devshell::DevShellEnv;
pub use provision::ProvisionedPackage;

use crate::config::NixPolicyConfig;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::RwLock;

/// Host-side Nix runtime controller.
/// Manages declarative devShell loading, on-demand package provisioning (with dry-run build cost
/// guards), store-path provenance tracking, and Nix evaluation/verification — while keeping all
/// Nix daemon access strictly on the host (the guest only sees RO `/nix/store`!).
pub struct NixRuntime {
    policy: NixPolicyConfig,
    state: RwLock<NixRuntimeState>,
}

#[derive(Debug, Default, Clone)]
pub struct NixRuntimeState {
    pub devshell: Option<DevShellEnv>,
    pub provisioned: Vec<ProvisionedPackage>,
    pub path_prepend: Vec<String>,
    pub guest_env: BTreeMap<String, String>,
}

impl NixRuntime {
    pub fn new(policy: NixPolicyConfig) -> Self {
        Self {
            policy,
            state: RwLock::new(NixRuntimeState::default()),
        }
    }

    pub fn policy(&self) -> &NixPolicyConfig {
        &self.policy
    }

    /// Detect and load a workspace `flake.nix` devShell environment if enabled.
    pub async fn try_load_devshell(&self, workspace: &Path) -> Result<Option<DevShellEnv>> {
        if !self.policy.auto_load_flake_devshell {
            return Ok(None);
        }
        let Some(ds) = devshell::load_workspace_devshell(workspace).await? else {
            return Ok(None);
        };
        let mut st = self.state.write().await;
        for dir in &ds.store_path_entries {
            if !st.path_prepend.contains(dir) {
                st.path_prepend.push(dir.clone());
            }
        }
        for (k, v) in &ds.guest_env {
            st.guest_env.insert(k.clone(), v.clone());
        }
        st.devshell = Some(ds.clone());
        Ok(Some(ds))
    }

    /// Provision one or more nixpkgs packages on the host and make their `/nix/store/.../bin`
    /// directories immediately available inside the running sandbox without rebooting.
    pub async fn provision(&self, attrs: &[String]) -> Result<Vec<ProvisionedPackage>> {
        let mut results = Vec::new();
        for attr in attrs {
            // Reuse already provisioned package in this session
            {
                let st = self.state.read().await;
                if let Some(existing) = st.provisioned.iter().find(|p| p.attr == *attr) {
                    results.push(existing.clone());
                    continue;
                }
            }

            let pkg = provision::provision_single_package(attr, &self.policy).await?;
            let mut st = self.state.write().await;
            for bin in &pkg.bin_dirs {
                if !st.path_prepend.contains(bin) {
                    st.path_prepend.insert(0, bin.clone());
                }
            }
            st.provisioned.push(pkg.clone());
            results.push(pkg);
        }
        Ok(results)
    }

    pub async fn snapshot_env(&self) -> (Vec<String>, BTreeMap<String, String>) {
        let st = self.state.read().await;
        (st.path_prepend.clone(), st.guest_env.clone())
    }

    pub async fn snapshot_state(&self) -> NixRuntimeState {
        self.state.read().await.clone()
    }
}
