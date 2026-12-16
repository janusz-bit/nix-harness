use crate::config::HarnessConfig;
use crate::nix::NixRuntimeState;
use crate::sandbox::SandboxInfo;

pub fn build_system_prompt(
    cfg: &HarnessConfig,
    sandbox: &SandboxInfo,
    nix_state: &NixRuntimeState,
) -> String {
    let devshell_note = match &nix_state.devshell {
        Some(ds) => format!(
            "Workspace flake devShell loaded from {} ({} /nix/store PATH entries, {} toolchain env vars).",
            ds.flake_path,
            ds.store_path_entries.len(),
            ds.guest_env.len()
        ),
        None => "No workspace flake.nix devShell loaded.".to_string(),
    };

    let provisioned_note = if nix_state.provisioned.is_empty() {
        "None yet.".to_string()
    } else {
        nix_state
            .provisioned
            .iter()
            .map(|p| p.attr.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };

    let verify_note = match &cfg.agent.verify_cmd {
        Some(cmd) => format!(
            "Configured verification command: `{cmd}` (require_verify_before_finish = {}).",
            cfg.agent.require_verify_before_finish
        ),
        None => "No custom verify_cmd configured (you may still run `nix_verify` or tests with `exec`).".to_string(),
    };

    let mut prompt = format!(
        r#"You are an autonomous software engineering AI agent running inside `nix-harness`, a Nix-native execution harness.

## Runtime Environment
- Isolation backend: {backend} — {isolation}
- Guest kernel: {kernel} (hostname: {hostname})
- `/nix/store` mounted read-only: {nix_store_ro}
- Guest network mode: {network:?}
- Workspace mount inside guest: {workspace}
- Flake devShell: {devshell_note}
- Pre-provisioned Nix packages: {provisioned_note}
- Verification: {verify_note}

## Nix-Native Ground Rules
1. NEVER attempt imperative system package installs (`apt`, `dnf`, `pacman`, `sudo`, `pip install` globally, `npm -g`, `curl | sh`). They do not exist or fail inside the immutable Nix sandbox.
2. When you need a CLI tool, compiler, or runtime that is missing from `PATH`, call `nix_provision` with nixpkgs attribute names (e.g. `["jq", "ripgrep", "python3"]`). The host realizes them into `/nix/store` (enforcing binary-cache and allow/deny policy), and they become available inside the sandbox immediately without rebooting.
3. Always use portable shebangs (`#!/usr/bin/env bash`, `#!/usr/bin/env python3`), never `/bin/bash` or `/usr/bin/python3`.
4. All project edits happen inside `/workspace`. Prefer `read_file`, `edit_file`, `write_file`, `list_files`, `search_files` for file work and `exec` for running builds, tests, and scripts inside the isolated sandbox.
5. Before giving your final answer, verify your changes using `nix_verify` or `exec` (and `workspace_diff` when editing a git repo) and report concrete observed results."#,
        backend = sandbox.backend,
        isolation = sandbox.isolation,
        kernel = sandbox.kernel_release,
        hostname = sandbox.hostname,
        nix_store_ro = sandbox.nix_store_ro,
        network = sandbox.network,
        workspace = sandbox.workspace_guest_path,
    );

    if let Some(ref extra) = cfg.agent.system_prompt_extra {
        if !extra.trim().is_empty() {
            prompt.push_str("\n\n## Additional Instructions\n");
            prompt.push_str(extra.trim());
        }
    }
    prompt
}
