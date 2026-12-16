use crate::llm::ToolDef;
use crate::policy::resolve_workspace_path;
use crate::tools::{ToolContext, ToolOutput};
use regex::Regex;
use serde_json::{json, Value};
use std::fs;
use std::process::Stdio;
use tokio::process::Command;
use walkdir::WalkDir;

const IGNORED_DIRS: &[&str] = &[".git", "target", ".nix-harness", "node_modules", ".direnv"];

pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read_file".to_string(),
            description: "Read a text file inside the workspace with optional 1-based line range.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root (or /workspace/...)." },
                    "start_line": { "type": "integer", "description": "Optional 1-based inclusive start line." },
                    "end_line": { "type": "integer", "description": "Optional 1-based inclusive end line." }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "write_file".to_string(),
            description: "Create or overwrite a file inside the workspace (parent directories created automatically).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root." },
                    "content": { "type": "string", "description": "Full text content to write." }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDef {
            name: "edit_file".to_string(),
            description: "Replace an exact text snippet inside an existing workspace file.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root." },
                    "target": { "type": "string", "description": "Exact existing text to replace." },
                    "replacement": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "If true, replace all occurrences; otherwise requires unique match." }
                },
                "required": ["path", "target", "replacement"]
            }),
        },
        ToolDef {
            name: "list_files".to_string(),
            description: "List files in the workspace (skipping .git, target, node_modules, .nix-harness).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional subdirectory relative to workspace root." },
                    "max_depth": { "type": "integer", "description": "Maximum directory traversal depth (default 4)." }
                }
            }),
        },
        ToolDef {
            name: "search_files".to_string(),
            description: "Search workspace text files using a regular expression.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Rust regex pattern to search for." },
                    "path": { "type": "string", "description": "Optional subdirectory to limit search." },
                    "max_matches": { "type": "integer", "description": "Maximum matching lines to return (default 100)." }
                },
                "required": ["pattern"]
            }),
        },
        ToolDef {
            name: "workspace_diff".to_string(),
            description: "Show git status and unified diff of modifications in the workspace.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        },
    ]
}

pub fn run_read_file(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'path'");
    };
    let path = match resolve_workspace_path(ctx.workspace, raw_path) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("{e}")),
    };
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => return ToolOutput::err(format!("Failed to read '{}': {e}", raw_path)),
    };

    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|n| (n.max(1) as usize) - 1)
        .unwrap_or(0);
    let end = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(total))
        .unwrap_or(total.min(start + 400));

    if start >= total && total > 0 {
        return ToolOutput::ok(format!("File has {total} lines; start_line is beyond EOF."));
    }

    let mut out = format!("File: {raw_path} (lines {}-{} of {total})\n", start + 1, end);
    for (idx, line) in lines[start..end].iter().enumerate() {
        out.push_str(&format!("{:>5}: {line}\n", start + idx + 1));
    }
    ToolOutput::ok(out)
}

pub fn run_write_file(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'path'");
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'content'");
    };
    let path = match resolve_workspace_path(ctx.workspace, raw_path) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("{e}")),
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return ToolOutput::err(format!("Failed to create parent dirs: {e}"));
        }
    }
    match fs::write(&path, content) {
        Ok(()) => ToolOutput::ok(format!("Wrote {} bytes to {raw_path}", content.len())),
        Err(e) => ToolOutput::err(format!("Failed to write '{raw_path}': {e}")),
    }
}

pub fn run_edit_file(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'path'");
    };
    let Some(target) = args.get("target").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'target'");
    };
    let Some(replacement) = args.get("replacement").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'replacement'");
    };
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if target.is_empty() {
        return ToolOutput::err("'target' cannot be empty");
    }

    let path = match resolve_workspace_path(ctx.workspace, raw_path) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("{e}")),
    };
    let existing = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => return ToolOutput::err(format!("Failed to read '{raw_path}': {e}")),
    };

    let count = existing.matches(target).count();
    if count == 0 {
        return ToolOutput::err(format!("Target text not found in '{raw_path}'"));
    }
    if count > 1 && !replace_all {
        return ToolOutput::err(format!(
            "Target text appears {count} times in '{raw_path}'. Provide more context or set replace_all=true."
        ));
    }

    let updated = if replace_all {
        existing.replace(target, replacement)
    } else {
        existing.replacen(target, replacement, 1)
    };
    match fs::write(&path, updated) {
        Ok(()) => ToolOutput::ok(format!(
            "Applied {} replacement(s) in {raw_path}",
            if replace_all { count } else { 1 }
        )),
        Err(e) => ToolOutput::err(format!("Failed to save '{raw_path}': {e}")),
    }
}

pub fn run_list_files(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let sub = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(4)
        .clamp(1, 16) as usize;

    let root = match resolve_workspace_path(ctx.workspace, sub) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("{e}")),
    };
    let canonical_ws = fs::canonicalize(ctx.workspace).unwrap_or_else(|_| ctx.workspace.clone());

    let mut entries = Vec::new();
    for entry in WalkDir::new(&root)
        .max_depth(max_depth)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !(e.file_type().is_dir() && IGNORED_DIRS.contains(&name.as_ref()))
        })
        .flatten()
    {
        if entry.path() == root {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&canonical_ws)
            .unwrap_or(entry.path());
        let suffix = if entry.file_type().is_dir() { "/" } else { "" };
        entries.push(format!("{}{}", rel.display(), suffix));
        if entries.len() >= 500 {
            entries.push("...[limit 500 entries reached]".to_string());
            break;
        }
    }
    entries.sort();
    ToolOutput::ok(if entries.is_empty() {
        "(empty directory)".to_string()
    } else {
        entries.join("\n")
    })
}

pub fn run_search_files(ctx: &ToolContext<'_>, args: &Value) -> ToolOutput {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ToolOutput::err("Missing required string parameter 'pattern'");
    };
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("Invalid regex '{pattern}': {e}")),
    };
    let sub = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;

    let root = match resolve_workspace_path(ctx.workspace, sub) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("{e}")),
    };
    let canonical_ws = fs::canonicalize(ctx.workspace).unwrap_or_else(|_| ctx.workspace.clone());

    let mut hits = Vec::new();
    'walk: for entry in WalkDir::new(&root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !(e.file_type().is_dir() && IGNORED_DIRS.contains(&name.as_ref()))
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.metadata().map(|m| m.len()).unwrap_or(0) > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(content) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let rel = entry
            .path()
            .strip_prefix(&canonical_ws)
            .unwrap_or(entry.path());
        for (idx, line) in content.lines().enumerate() {
            if re.is_match(line) {
                hits.push(format!("{}:{}: {}", rel.display(), idx + 1, line));
                if hits.len() >= max_matches {
                    hits.push(format!("...[stopped at max_matches={max_matches}]"));
                    break 'walk;
                }
            }
        }
    }

    ToolOutput::ok(if hits.is_empty() {
        "No matches found.".to_string()
    } else {
        hits.join("\n")
    })
}

pub async fn run_workspace_diff(ctx: &ToolContext<'_>) -> ToolOutput {
    let status = Command::new("git")
        .args(["status", "--short"])
        .current_dir(ctx.workspace)
        .stdin(Stdio::null())
        .output()
        .await;
    let diff = Command::new("git")
        .args(["diff"])
        .current_dir(ctx.workspace)
        .stdin(Stdio::null())
        .output()
        .await;

    match (status, diff) {
        (Ok(st), Ok(df)) if st.status.success() && df.status.success() => {
            let st_txt = String::from_utf8_lossy(&st.stdout);
            let mut df_txt = String::from_utf8_lossy(&df.stdout).into_owned();
            if df_txt.len() > 32 * 1024 {
                df_txt.truncate(32 * 1024);
                df_txt.push_str("\n...[diff truncated]");
            }
            ToolOutput::ok(format!("--- git status ---\n{st_txt}\n--- git diff ---\n{df_txt}"))
        }
        (Ok(st), _) => ToolOutput::err(format!(
            "Workspace is not a git repository or git failed: {}",
            String::from_utf8_lossy(&st.stderr)
        )),
        (Err(e), _) => ToolOutput::err(format!("Failed to invoke git: {e}")),
    }
}
