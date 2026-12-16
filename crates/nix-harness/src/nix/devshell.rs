use crate::policy::filter_guest_env;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const DEVSHELL_EVAL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevShellEnv {
    pub flake_path: String,
    pub store_path_entries: Vec<String>,
    pub guest_env: BTreeMap<String, String>,
}

/// Safe build/toolchain environment variables extracted from a workspace's `flake.nix` devShell
/// and forwarded into the isolated guest sandbox.
const ALLOWED_DEVSHELL_VARS: &[&str] = &[
    "CC",
    "CXX",
    "AR",
    "LD",
    "NM",
    "RANLIB",
    "STRIP",
    "PKG_CONFIG",
    "PKG_CONFIG_PATH",
    "NIX_CFLAGS_COMPILE",
    "NIX_LDFLAGS",
    "NIX_CC",
    "NIX_BINTOOLS",
    "CMAKE_PREFIX_PATH",
    "CMAKE_INCLUDE_PATH",
    "CMAKE_LIBRARY_PATH",
    "RUST_SRC_PATH",
    "LIBCLANG_PATH",
    "BINDGEN_EXTRA_CLANG_ARGS",
    "PYTHONPATH",
    "NODE_PATH",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "NIX_HARDENING_ENABLE",
];

pub async fn load_workspace_devshell(workspace: &Path) -> Result<Option<DevShellEnv>> {
    let flake_file = workspace.join("flake.nix");
    if !flake_file.is_file() {
        return Ok(None);
    }

    let flake_ref = format!("path:{}", workspace.display());
    let output = match tokio::time::timeout(
        DEVSHELL_EVAL_TIMEOUT,
        Command::new("nix")
            .args([
                "print-dev-env",
                "--no-accept-flake-config",
                "--option",
                "allow-import-from-derivation",
                "false",
                "--json",
                &flake_ref,
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
        Ok(res) => res.with_context(|| format!("running nix print-dev-env for {flake_ref}"))?,
        Err(_) => {
            tracing::warn!(flake = %flake_ref, "timed out evaluating workspace devShell; continuing without it");
            return Ok(None);
        }
    };

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(flake = %flake_ref, error = %err.trim(), "failed to evaluate workspace devShell; continuing without it");
        return Ok(None);
    }

    let json: Value = serde_json::from_slice(&output.stdout)
        .context("parsing nix print-dev-env --json output")?;

    let mut store_path_entries = Vec::new();
    let mut raw_env = BTreeMap::new();

    if let Some(vars) = json.get("variables").and_then(Value::as_object) {
        if let Some(path_val) = vars
            .get("PATH")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
        {
            for entry in path_val.split(':') {
                if entry.starts_with("/nix/store/") && !store_path_entries.contains(&entry.to_string()) {
                    store_path_entries.push(entry.to_string());
                }
            }
        }

        for &var_name in ALLOWED_DEVSHELL_VARS {
            if let Some(var_obj) = vars.get(var_name) {
                if var_obj.get("type").and_then(Value::as_str) == Some("exported") {
                    if let Some(val) = var_obj.get("value").and_then(Value::as_str) {
                        if !val.is_empty() {
                            raw_env.insert(var_name.to_string(), val.to_string());
                        }
                    }
                }
            }
        }
    }

    let guest_env = filter_guest_env(&raw_env);
    Ok(Some(DevShellEnv {
        flake_path: flake_file.display().to_string(),
        store_path_entries,
        guest_env,
    }))
}
