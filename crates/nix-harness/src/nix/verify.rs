use crate::config::NixPolicyConfig;
use crate::policy::validate_nix_eval_installable;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

const NIX_EVAL_TIMEOUT: Duration = Duration::from_secs(30);
const NIX_FLAKE_CHECK_TIMEOUT: Duration = Duration::from_secs(180);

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

/// Safely evaluate a read-only Nix attribute strictly under the configured `policy.nixpkgs_ref`
/// (for example `nixpkgs#ripgrep.version` or `python3.meta.description`).
/// Arbitrary remote flake URLs, host `path:` references, IFD, and flake `nixConfig` are forbidden.
pub async fn nix_eval_attribute(
    installable: &str,
    policy: &NixPolicyConfig,
) -> Result<NixEvalResult> {
    let validated = validate_nix_eval_installable(installable, policy)?;
    let started = Instant::now();
    let mut cmd = Command::new("nix");
    cmd.args([
        "eval",
        "--no-accept-flake-config",
        "--option",
        "allow-import-from-derivation",
        "false",
        "--json",
    ]);
    if policy.allow_impure_eval {
        cmd.arg("--impure");
    }
    cmd.arg(&validated).stdin(Stdio::null()).kill_on_drop(true);

    let out = tokio::time::timeout(NIX_EVAL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("nix eval timed out for '{validated}'"))?
        .with_context(|| format!("running nix eval --json {validated}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("nix eval failed for '{validated}':\n{err}");
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)
        .context("parsing nix eval --json output")?;

    Ok(NixEvalResult {
        target: validated,
        value,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Run `nix flake check` against the workspace on the host for declarative Nix verification.
/// Requires explicit opt-in via `policy.allow_host_flake_check = true` because `/workspace/flake.nix`
/// is writable by the agent.
pub async fn nix_flake_check(
    workspace: &Path,
    no_build: bool,
    policy: &NixPolicyConfig,
) -> Result<NixVerifyResult> {
    if !policy.allow_host_flake_check {
        bail!(
            "Host-side `nix flake check` is disabled by default policy (`nix.allow_host_flake_check = false`) \
             to prevent evaluating agent-modified flake.nix on the host. Use `nix_verify` with mode='sandbox_cmd' \
             or explicitly opt in via config."
        );
    }

    let started = Instant::now();
    let flake_ref = format!("path:{}", workspace.display());
    let mut args = vec![
        "flake",
        "check",
        "--no-accept-flake-config",
        "--option",
        "allow-import-from-derivation",
        "false",
    ];
    if no_build {
        args.push("--no-build");
    } else if policy.max_local_builds == 0 {
        args.push("--max-jobs");
        args.push("0");
        args.push("--builders");
        args.push("");
    }
    args.push(&flake_ref);

    let out = tokio::time::timeout(
        NIX_FLAKE_CHECK_TIMEOUT,
        Command::new("nix")
            .args(&args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("nix flake check timed out on {flake_ref}"))?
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
