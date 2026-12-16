use crate::config::NixPolicyConfig;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NixEvalResult {
    pub target: String,
    pub value: serde_json::Value,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NixVerifyResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

/// Safely evaluate a read-only Nix installable attribute (e.g. `nixpkgs#ripgrep.version` or
/// `nixpkgs#python3.meta.description`) or pure expression on the host.
pub async fn nix_eval_attribute(
    installable: &str,
    policy: &NixPolicyConfig,
) -> Result<NixEvalResult> {
    let trimmed = installable.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        bail!("invalid nix eval installable '{trimmed}'");
    }
    let started = Instant::now();
    let mut cmd = Command::new("nix");
    cmd.args(["eval", "--json"]);
    if policy.allow_impure_eval {
        cmd.arg("--impure");
    }
    cmd.arg(trimmed).stdin(Stdio::null());

    let out = cmd
        .output()
        .await
        .with_context(|| format!("running nix eval --json {trimmed}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("nix eval failed for '{trimmed}':\n{err}");
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)
        .context("parsing nix eval --json output")?;

    Ok(NixEvalResult {
        target: trimmed.to_string(),
        value,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Run `nix flake check` against the workspace on the host for declarative Nix verification.
pub async fn nix_flake_check(workspace: &Path, no_build: bool) -> Result<NixVerifyResult> {
    let started = Instant::now();
    let flake_ref = format!("path:{}", workspace.display());
    let mut args = vec!["flake", "check"];
    if no_build {
        args.push("--no-build");
    }
    args.push(&flake_ref);

    let out = Command::new("nix")
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("running nix flake check on {flake_ref}"))?;

    Ok(NixVerifyResult {
        command: format!("nix {}", args.join(" ")),
        passed: out.status.success(),
        exit_code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}
