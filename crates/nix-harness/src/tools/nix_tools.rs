use crate::llm::ToolDef;
use crate::nix::verify::{nix_eval_attribute, nix_flake_check};
use crate::sandbox::SandboxExecOptions;
use crate::session::SessionEventKind;
use crate::tools::{ToolContext, ToolOutput};
use serde_json::{json, Value};

pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "nix_provision".to_string(),
            description: "Provision one or more nixpkgs packages declaratively on the host (with binary-cache dry-run cost guard and policy checks). Realized /nix/store/.../bin directories become immediately available inside the isolated sandbox without rebooting. Use this instead of apt/pip/npm -g whenever a CLI tool or runtime is missing.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "packages": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of nixpkgs attribute names to provision (e.g. ['jq', 'ripgrep', 'python3'])."
                    }
                },
                "required": ["packages"]
            }),
        },
        ToolDef {
            name: "nix_eval".to_string(),
            description: "Evaluate a read-only Nix installable attribute on the host (for example 'nixpkgs#ripgrep.version' or 'nixpkgs#python3.meta.description').".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "installable": {
                        "type": "string",
                        "description": "Nix installable attribute expression to evaluate as JSON."
                    }
                },
                "required": ["installable"]
            }),
        },
        ToolDef {
            name: "nix_verify".to_string(),
            description: "Run reproducible verification: either 'flake_check' (nix flake check on workspace) or a verification shell command inside the isolated sandbox.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["sandbox_cmd", "flake_check", "flake_check_no_build"],
                        "description": "Verification mode. Defaults to 'sandbox_cmd' if command is provided, otherwise 'flake_check'."
                    },
                    "command": {
                        "type": "string",
                        "description": "Command to execute inside the sandbox when mode is 'sandbox_cmd' (defaults to configured agent.verify_cmd)."
                    }
                }
            }),
        },
        ToolDef {
            name: "nix_env_info".to_string(),
            description: "Inspect the current Nix-native sandbox environment: isolation backend, kernel, RO /nix/store status, loaded flake devShell, and provisioned /nix/store paths.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        },
    ]
}

pub async fn run_nix_provision(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(arr) = args.get("packages").and_then(Value::as_array) else {
        return ToolOutput::err("Missing required array parameter 'packages'");
    };
    let pkgs: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect();
    if pkgs.is_empty() {
        return ToolOutput::err("'packages' array must contain at least one nixpkgs attribute");
    }

    match ctx.nix.provision(&pkgs).await {
        Ok(provisioned) => {
            for p in &provisioned {
                let _ = ctx
                    .recorder
                    .record(SessionEventKind::NixProvisioned { package: p.clone() });
            }
            let summary = serde_json::to_string_pretty(&provisioned)
                .unwrap_or_else(|_| format!("{provisioned:?}"));
            ToolOutput::ok(format!(
                "Provisioned {} Nix package(s); their /bin paths are now active on PATH inside the sandbox:\n{summary}",
                provisioned.len()
            ))
        }
        Err(e) => ToolOutput::err(format!("Nix provisioning denied/failed: {e:#}")),
    }
}

pub async fn run_nix_eval(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(installable) = args.get("installable").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'installable'");
    };
    match nix_eval_attribute(installable, ctx.nix.policy()).await {
        Ok(res) => ToolOutput::ok(
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| format!("{res:?}")),
        ),
        Err(e) => ToolOutput::err(format!("nix_eval failed: {e:#}")),
    }
}

pub async fn run_nix_verify(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let custom_cmd = args.get("command").and_then(Value::as_str);
    let mode = args.get("mode").and_then(Value::as_str).unwrap_or_else(|| {
        if custom_cmd.is_some() || ctx.config.agent.verify_cmd.is_some() {
            "sandbox_cmd"
        } else {
            "flake_check"
        }
    });

    match mode {
        "flake_check" | "flake_check_no_build" => {
            let no_build = mode == "flake_check_no_build";
            match nix_flake_check(ctx.workspace, no_build, ctx.nix.policy()).await {
                Ok(res) => {
                    let text = serde_json::to_string_pretty(&res)
                        .unwrap_or_else(|_| format!("{res:?}"));
                    ToolOutput {
                        content: text,
                        is_error: !res.passed,
                    }
                }
                Err(e) => ToolOutput::err(format!("nix flake check denied/failed: {e:#}")),
            }
        }
        "sandbox_cmd" => {
            let Some(cmd) = custom_cmd.or(ctx.config.agent.verify_cmd.as_deref()) else {
                return ToolOutput::err(
                    "No verification command provided and agent.verify_cmd is not configured.",
                );
            };
            let (path_prepend, guest_env) = ctx.nix.snapshot_env().await;
            let opts = SandboxExecOptions {
                command: cmd.to_string(),
                cwd: Some("/workspace".to_string()),
                env: guest_env,
                path_prepend,
                timeout_ms: ctx.config.agent.command_timeout_secs * 1000,
                max_output_bytes: ctx.config.agent.max_output_bytes,
            };
            match ctx.sandbox.exec(opts).await {
                Ok(res) => {
                    let passed = res.exit_code == 0 && !res.timed_out;
                    let report = json!({
                        "command": cmd,
                        "passed": passed,
                        "exit_code": res.exit_code,
                        "timed_out": res.timed_out,
                        "duration_ms": res.duration_ms,
                        "stdout": res.stdout,
                        "stderr": res.stderr,
                    });
                    ToolOutput {
                        content: serde_json::to_string_pretty(&report).unwrap_or_default(),
                        is_error: !passed,
                    }
                }
                Err(e) => ToolOutput::err(format!("Sandbox verification failed: {e:#}")),
            }
        }
        other => ToolOutput::err(format!("Unknown nix_verify mode '{other}'")),
    }
}

pub async fn run_nix_env_info(ctx: &ToolContext<'_>) -> ToolOutput {
    let nix_state = ctx.nix.snapshot_state().await;
    let payload = json!({
        "sandbox": ctx.sandbox.info(),
        "devshell": nix_state.devshell,
        "provisioned_packages": nix_state.provisioned,
        "active_path_prepend": nix_state.path_prepend,
        "nix_policy": {
            "nixpkgs_ref": ctx.nix.policy().nixpkgs_ref,
            "max_local_builds": ctx.nix.policy().max_local_builds,
            "allowed_packages": ctx.nix.policy().allowed_packages,
            "blocked_packages": ctx.nix.policy().blocked_packages,
        }
    });
    ToolOutput::ok(serde_json::to_string_pretty(&payload).unwrap_or_default())
}
