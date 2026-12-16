use crate::llm::Usage;
use crate::nix::ProvisionedPackage;
use crate::sandbox::SandboxInfo;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEvent {
    pub timestamp: DateTime<Utc>,
    #[serde(flatten)]
    pub kind: SessionEventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SessionEventKind {
    SessionStarted {
        session_id: String,
        workspace: String,
        provider: String,
        model: String,
        sandbox: SandboxInfo,
        prompt: String,
    },
    NixDevShellLoaded {
        flake_path: String,
        path_entries: usize,
        env_vars: usize,
    },
    NixProvisioned {
        package: ProvisionedPackage,
    },
    LlmTurn {
        turn: usize,
        text: Option<String>,
        tool_calls: usize,
        usage: Usage,
    },
    ToolExecution {
        turn: usize,
        tool: String,
        arguments: serde_json::Value,
        is_error: bool,
        duration_ms: u64,
        output_preview: String,
    },
    Verification {
        command: String,
        passed: bool,
        exit_code: i32,
        output_preview: String,
    },
    SessionFinished {
        turns: usize,
        total_input_tokens: u64,
        total_output_tokens: u64,
        final_response: String,
        verified: Option<bool>,
    },
}

pub struct SessionRecorder {
    id: String,
    path: PathBuf,
}

impl SessionRecorder {
    pub fn create(sessions_dir: &Path) -> Result<Self> {
        fs::create_dir_all(sessions_dir)
            .with_context(|| format!("creating sessions dir {}", sessions_dir.display()))?;
        let _ = fs::set_permissions(sessions_dir, fs::Permissions::from_mode(0o700));
        let id = format!(
            "{}-{}",
            Utc::now().format("%Y%m%d-%H%M%S"),
            &Uuid::new_v4().to_string()[..8]
        );
        let path = sessions_dir.join(format!("{id}.jsonl"));
        Ok(Self { id, path })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self, kind: SessionEventKind) -> Result<()> {
        let event = SessionEvent {
            timestamp: Utc::now(),
            kind,
        };
        let mut line = serde_json::to_string(&event)?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .with_context(|| format!("opening session transcript {}", self.path.display()))?;
        f.write_all(line.as_bytes())?;
        Ok(())
    }
}

pub fn list_sessions(sessions_dir: &Path) -> Result<Vec<PathBuf>> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(sessions_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    entries.sort();
    entries.reverse();
    Ok(entries)
}

pub fn load_session(path: &Path) -> Result<Vec<SessionEvent>> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading session transcript {}", path.display()))?;
    let mut events = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        events.push(serde_json::from_str(line)?);
    }
    Ok(events)
}

pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}
