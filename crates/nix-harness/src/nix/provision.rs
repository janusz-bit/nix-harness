use crate::config::NixPolicyConfig;
use crate::policy::validate_nix_package;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const NIX_PROVISION_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionedPackage {
    pub attr: String,
    pub installable: String,
    pub store_paths: Vec<String>,
    pub bin_dirs: Vec<String>,
    pub fetched_count: usize,
    pub built_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunCost {
    pub will_be_built: usize,
    pub will_be_fetched: usize,
    pub build_derivations: Vec<String>,
}

/// Parse `nix build --dry-run` stderr to determine how many derivations would compile locally
/// versus how many prebuilt paths will be fetched from binary caches.
pub fn parse_dry_run_output(stderr: &str) -> DryRunCost {
    let re_built_many = Regex::new(r"these (\d+) derivations will be built:").unwrap();
    let re_built_one = Regex::new(r"this derivation will be built:").unwrap();
    let re_fetched_many = Regex::new(r"these (\d+) paths will be fetched").unwrap();
    let re_fetched_one = Regex::new(r"this path will be fetched").unwrap();

    let mut will_be_built = 0usize;
    let mut will_be_fetched = 0usize;
    let mut build_derivations = Vec::new();
    let mut in_built_section = false;

    for line in stderr.lines() {
        let trimmed = line.trim();
        if let Some(cap) = re_built_many.captures(trimmed) {
            will_be_built = cap[1].parse().unwrap_or(0);
            in_built_section = true;
            continue;
        }
        if re_built_one.is_match(trimmed) {
            will_be_built = 1;
            in_built_section = true;
            continue;
        }
        if let Some(cap) = re_fetched_many.captures(trimmed) {
            will_be_fetched = cap[1].parse().unwrap_or(0);
            in_built_section = false;
            continue;
        }
        if re_fetched_one.is_match(trimmed) {
            will_be_fetched = 1;
            in_built_section = false;
            continue;
        }
        if in_built_section && trimmed.starts_with("/nix/store/") {
            build_derivations.push(trimmed.to_string());
        } else if !trimmed.starts_with("/nix/store/") && !trimmed.is_empty() {
            in_built_section = false;
        }
    }

    DryRunCost {
        will_be_built,
        will_be_fetched,
        build_derivations,
    }
}

pub async fn provision_single_package(
    attr: &str,
    policy: &NixPolicyConfig,
) -> Result<ProvisionedPackage> {
    validate_nix_package(attr, policy)?;
    let installable = format!("{}#{}", policy.nixpkgs_ref, attr.trim());

    // Step 1: Dry-run build cost check to prevent accidental multi-hour local compilations
    let dry = tokio::time::timeout(
        NIX_PROVISION_TIMEOUT,
        Command::new("nix")
            .args([
                "build",
                "--no-accept-flake-config",
                "--option",
                "allow-import-from-derivation",
                "false",
                "--dry-run",
                "--no-link",
                &installable,
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("nix build --dry-run timed out for {installable}"))?
    .with_context(|| format!("running nix build --dry-run for {installable}"))?;

    let dry_stderr = String::from_utf8_lossy(&dry.stderr);
    if !dry.status.success() {
        bail!("nix build --dry-run failed for '{installable}':\n{dry_stderr}");
    }

    let cost = parse_dry_run_output(&dry_stderr);
    if cost.will_be_built > policy.max_local_builds {
        let sample: Vec<&str> = cost
            .build_derivations
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        bail!(
            "Refusing to provision '{installable}': requires {} local derivation build(s) (policy max_local_builds = {}). Sample derivations: {:?}",
            cost.will_be_built,
            policy.max_local_builds,
            sample
        );
    }

    // Step 2: Realize package(s) into host /nix/store (immediately visible RO inside guest!).
    // When max_local_builds == 0, also pass `--max-jobs 0 --builders ''` so the Nix daemon itself
    // refuses any local compilation (eliminating dry-run/build TOCTOU).
    let mut build_cmd = Command::new("nix");
    build_cmd.args([
        "build",
        "--no-accept-flake-config",
        "--option",
        "allow-import-from-derivation",
        "false",
        "--no-link",
        "--print-out-paths",
    ]);
    if policy.max_local_builds == 0 {
        build_cmd.args(["--max-jobs", "0", "--builders", ""]);
    }
    build_cmd
        .arg(&installable)
        .stdin(Stdio::null())
        .kill_on_drop(true);

    let build = tokio::time::timeout(NIX_PROVISION_TIMEOUT, build_cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("nix build timed out for {installable}"))?
        .with_context(|| format!("running nix build for {installable}"))?;

    if !build.status.success() {
        let err = String::from_utf8_lossy(&build.stderr);
        bail!("nix build failed for '{installable}':\n{err}");
    }

    let stdout = String::from_utf8_lossy(&build.stdout);
    let store_paths: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("/nix/store/"))
        .map(ToString::to_string)
        .collect();

    if store_paths.is_empty() {
        bail!("nix build for '{installable}' returned no /nix/store output paths");
    }

    let mut bin_dirs = Vec::new();
    for sp in &store_paths {
        let bin = Path::new(sp).join("bin");
        if bin.is_dir() {
            bin_dirs.push(bin.display().to_string());
        }
    }

    Ok(ProvisionedPackage {
        attr: attr.trim().to_string(),
        installable,
        store_paths,
        bin_dirs,
        fetched_count: cost.will_be_fetched,
        built_count: cost.will_be_built,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dry_run_build_and_fetch_counts() {
        let stderr = r#"
these 2 derivations will be built:
  /nix/store/aaa-foo.drv
  /nix/store/bbb-bar.drv
these 5 paths will be fetched (12.4 MiB download, 40.0 MiB unpacked):
  /nix/store/ccc-baz
"#;
        let cost = parse_dry_run_output(stderr);
        assert_eq!(cost.will_be_built, 2);
        assert_eq!(cost.will_be_fetched, 5);
        assert_eq!(cost.build_derivations.len(), 2);

        let single = "this derivation will be built:\n  /nix/store/zzz-one.drv\nthis path will be fetched (1.0 MiB):\n  /nix/store/yyy-lib\n";
        let cost2 = parse_dry_run_output(single);
        assert_eq!(cost2.will_be_built, 1);
        assert_eq!(cost2.will_be_fetched, 1);
    }
}
