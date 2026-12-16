pub mod exec;
pub mod fs;
pub mod nix_tools;

use crate::config::HarnessConfig;
use crate::llm::ToolDef;
use crate::nix::NixRuntime;
use crate::sandbox::ActiveSandbox;
use crate::session::SessionRecorder;
use serde_json::Value;
use std::path::PathBuf;

pub struct ToolContext<'a> {
    pub workspace: &'a PathBuf,
    pub config: &'a HarnessConfig,
    pub sandbox: &'a ActiveSandbox,
    pub nix: &'a NixRuntime,
    pub recorder: &'a SessionRecorder,
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

pub fn all_tool_definitions() -> Vec<ToolDef> {
    let mut defs = Vec::new();
    defs.extend(exec::definitions());
    defs.extend(nix_tools::definitions());
    defs.extend(fs::definitions());
    defs
}

pub async fn dispatch_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolOutput {
    match name {
        "exec" => exec::run_exec(ctx, args).await,
        "nix_provision" => nix_tools::run_nix_provision(ctx, args).await,
        "nix_eval" => nix_tools::run_nix_eval(ctx, args).await,
        "nix_verify" => nix_tools::run_nix_verify(ctx, args).await,
        "nix_env_info" => nix_tools::run_nix_env_info(ctx).await,
        "read_file" => fs::run_read_file(ctx, args),
        "write_file" => fs::run_write_file(ctx, args),
        "edit_file" => fs::run_edit_file(ctx, args),
        "list_files" => fs::run_list_files(ctx, args),
        "search_files" => fs::run_search_files(ctx, args),
        "workspace_diff" => fs::run_workspace_diff(ctx).await,
        other => ToolOutput::err(format!("Unknown tool '{other}'")),
    }
}
