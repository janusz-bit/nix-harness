use crate::llm::ToolDef;
use crate::sandbox::SandboxExecOptions;
use crate::tools::{ToolContext, ToolOutput};
use serde_json::{json, Value};

pub fn definitions() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "exec".to_string(),
        description: "Run a shell command inside the isolated Nix sandbox (MicroVM, NixOS container, or namespace sandbox) with working directory under /workspace and all active Nix packages + flake devShell on PATH.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to run via /bin/sh -c inside the isolated sandbox."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory inside the sandbox (defaults to /workspace; relative paths resolve under /workspace)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Optional command timeout in seconds."
                }
            },
            "required": ["command"]
        }),
    }]
}

pub async fn run_exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'command'");
    };

    let cwd = args.get("cwd").and_then(Value::as_str).map(|c| {
        let trimmed = c.trim();
        if trimmed.is_empty() || trimmed == "." {
            "/workspace".to_string()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/workspace/{trimmed}")
        }
    });

    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(ctx.config.agent.command_timeout_secs)
        .clamp(1, 600);

    let (path_prepend, guest_env) = ctx.nix.snapshot_env().await;
    let opts = SandboxExecOptions {
        command: command.to_string(),
        cwd: Some(cwd.unwrap_or_else(|| "/workspace".to_string())),
        env: guest_env,
        path_prepend,
        timeout_ms: timeout_secs * 1000,
        max_output_bytes: ctx.config.agent.max_output_bytes,
    };

    match ctx.sandbox.exec(opts).await {
        Ok(res) => {
            let mut formatted = format!(
                "exit_code: {}\nduration_ms: {}\ntimed_out: {}\ntruncated: {}\n",
                res.exit_code, res.duration_ms, res.timed_out, res.truncated
            );
            if !res.stdout.is_empty() {
                formatted.push_str("\n--- stdout ---\n");
                formatted.push_str(&res.stdout);
            }
            if !res.stderr.is_empty() {
                formatted.push_str("\n--- stderr ---\n");
                formatted.push_str(&res.stderr);
            }
            ToolOutput {
                content: formatted,
                is_error: res.exit_code != 0 || res.timed_out,
            }
        }
        Err(e) => ToolOutput::err(format!("Sandbox exec failed: {e:#}")),
    }
}
