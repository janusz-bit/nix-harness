use crate::agent::prompt::build_system_prompt;
use crate::config::HarnessConfig;
use crate::llm::{LlmRequest, Message, ProviderClient};
use crate::nix::{NixRuntime, ProvisionedPackage};
use crate::sandbox::{ActiveSandbox, SandboxExecOptions};
use crate::session::{truncate_preview, SessionEventKind, SessionRecorder};
use crate::tools::{all_tool_definitions, dispatch_tool, ToolContext};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub session_id: String,
    pub transcript_path: String,
    pub backend: String,
    pub turns: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub final_response: String,
    pub provisioned_packages: Vec<ProvisionedPackage>,
    pub verified: Option<bool>,
}

pub struct AgentSession {
    workspace: PathBuf,
    config: HarnessConfig,
    provider: ProviderClient,
    sandbox: ActiveSandbox,
    nix: NixRuntime,
    recorder: SessionRecorder,
    messages: Vec<Message>,
    total_input_tokens: u64,
    total_output_tokens: u64,
}

impl AgentSession {
    pub async fn start(workspace: &Path, config: HarnessConfig) -> Result<Self> {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let provider = ProviderClient::from_config(&config.provider)?;
        let sessions_dir = if config.agent.sessions_dir.is_absolute() {
            config.agent.sessions_dir.clone()
        } else {
            workspace.join(&config.agent.sessions_dir)
        };
        let recorder = SessionRecorder::create(&sessions_dir)?;

        let nix = NixRuntime::new(config.nix.clone());
        let sandbox = ActiveSandbox::start(&workspace, &config.sandbox).await?;

        // Load project flake.nix devShell automatically if present
        if let Some(ds) = nix.try_load_devshell(&workspace).await? {
            let _ = recorder.record(SessionEventKind::NixDevShellLoaded {
                flake_path: ds.flake_path.clone(),
                path_entries: ds.store_path_entries.len(),
                env_vars: ds.guest_env.len(),
            });
        }

        // Pre-provision initial configured packages
        if !config.nix.initial_packages.is_empty() {
            let provisioned = nix.provision(&config.nix.initial_packages).await?;
            for pkg in provisioned {
                let _ = recorder.record(SessionEventKind::NixProvisioned { package: pkg });
            }
        }

        Ok(Self {
            workspace,
            config,
            provider,
            sandbox,
            nix,
            recorder,
            messages: Vec::new(),
            total_input_tokens: 0,
            total_output_tokens: 0,
        })
    }

    pub fn sandbox(&self) -> &ActiveSandbox {
        &self.sandbox
    }

    pub fn nix(&self) -> &NixRuntime {
        &self.nix
    }

    pub fn recorder(&self) -> &SessionRecorder {
        &self.recorder
    }

    pub async fn run_prompt(&mut self, user_prompt: &str, verbose: bool) -> Result<RunSummary> {
        let _ = self.recorder.record(SessionEventKind::SessionStarted {
            session_id: self.recorder.id().to_string(),
            workspace: self.workspace.display().to_string(),
            provider: self.provider.provider_name().to_string(),
            model: self.config.provider.model.clone(),
            sandbox: self.sandbox.info().clone(),
            prompt: user_prompt.to_string(),
        });

        self.messages.push(Message::User(user_prompt.to_string()));
        let tools = all_tool_definitions();
        let mut turns = 0usize;
        let mut final_response = String::new();
        let mut verified: Option<bool> = None;

        while turns < self.config.agent.max_turns {
            turns += 1;
            let nix_state = self.nix.snapshot_state().await;
            let system = build_system_prompt(&self.config, self.sandbox.info(), &nix_state);

            let req = LlmRequest {
                model: self.config.provider.model.clone(),
                system,
                messages: self.messages.clone(),
                tools: tools.clone(),
                max_tokens: self.config.provider.max_tokens,
                temperature: self.config.provider.temperature,
            };

            let resp = self.provider.complete(&req).await?;
            self.total_input_tokens += resp.usage.input_tokens;
            self.total_output_tokens += resp.usage.output_tokens;

            let _ = self.recorder.record(SessionEventKind::LlmTurn {
                turn: turns,
                text: resp.text.clone(),
                tool_calls: resp.tool_calls.len(),
                usage: resp.usage.clone(),
            });

            if verbose {
                if let Some(ref txt) = resp.text {
                    eprintln!("[turn {turns}] assistant: {}", truncate_preview(txt, 240));
                }
            }

            self.messages.push(Message::Assistant {
                text: resp.text.clone(),
                tool_calls: resp.tool_calls.clone(),
            });

            if resp.tool_calls.is_empty() {
                // Optional verification gate before allowing the agent to conclude
                if self.config.agent.require_verify_before_finish {
                    if let Some(ref vcmd) = self.config.agent.verify_cmd {
                        let (path_prepend, guest_env) = self.nix.snapshot_env().await;
                        let vres = self
                            .sandbox
                            .exec(SandboxExecOptions {
                                command: vcmd.clone(),
                                cwd: Some("/workspace".to_string()),
                                env: guest_env,
                                path_prepend,
                                timeout_ms: self.config.agent.command_timeout_secs * 1000,
                                max_output_bytes: self.config.agent.max_output_bytes,
                            })
                            .await?;
                        let passed = vres.exit_code == 0 && !vres.timed_out;
                        verified = Some(passed);
                        let preview = truncate_preview(
                            &format!("{}\n{}", vres.stdout, vres.stderr),
                            1000,
                        );
                        let _ = self.recorder.record(SessionEventKind::Verification {
                            command: vcmd.clone(),
                            passed,
                            exit_code: vres.exit_code,
                            output_preview: preview.clone(),
                        });

                        if !passed && turns < self.config.agent.max_turns {
                            if verbose {
                                eprintln!(
                                    "[verify gate] FAILED (exit {}): feeding error back to agent",
                                    vres.exit_code
                                );
                            }
                            self.messages.push(Message::User(format!(
                                "Automatic verification gate (`{vcmd}`) FAILED with exit code {}.\nOutput:\n{preview}\nPlease diagnose and fix the failure before concluding.",
                                vres.exit_code
                            )));
                            continue;
                        }
                    }
                }

                final_response = resp.text.unwrap_or_default();
                break;
            }

            let limit = self.config.agent.max_tool_calls_per_turn.max(1);
            for tc in resp.tool_calls.into_iter().take(limit) {
                if verbose {
                    eprintln!("[turn {turns}] tool `{}` args={}", tc.name, tc.arguments);
                }
                let started = Instant::now();
                let ctx = ToolContext {
                    workspace: &self.workspace,
                    config: &self.config,
                    sandbox: &self.sandbox,
                    nix: &self.nix,
                    recorder: &self.recorder,
                };
                let out = dispatch_tool(&ctx, &tc.name, &tc.arguments).await;
                let duration_ms = started.elapsed().as_millis() as u64;

                if verbose {
                    eprintln!(
                        "[turn {turns}] tool `{}` -> {} ({duration_ms}ms): {}",
                        tc.name,
                        if out.is_error { "ERR" } else { "OK" },
                        truncate_preview(&out.content, 200)
                    );
                }

                let _ = self.recorder.record(SessionEventKind::ToolExecution {
                    turn: turns,
                    tool: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                    is_error: out.is_error,
                    duration_ms,
                    output_preview: truncate_preview(&out.content, 1000),
                });

                self.messages.push(Message::ToolResult {
                    tool_call_id: tc.id,
                    name: tc.name,
                    content: out.content,
                    is_error: out.is_error,
                });
            }
        }

        if final_response.is_empty() && turns >= self.config.agent.max_turns {
            final_response = format!(
                "[Reached max_turns={}; inspect session transcript {}]",
                self.config.agent.max_turns,
                self.recorder.path().display()
            );
        }

        let nix_state = self.nix.snapshot_state().await;
        let _ = self.recorder.record(SessionEventKind::SessionFinished {
            turns,
            total_input_tokens: self.total_input_tokens,
            total_output_tokens: self.total_output_tokens,
            final_response: final_response.clone(),
            verified,
        });

        Ok(RunSummary {
            session_id: self.recorder.id().to_string(),
            transcript_path: self.recorder.path().display().to_string(),
            backend: self.sandbox.info().backend.clone(),
            turns,
            total_input_tokens: self.total_input_tokens,
            total_output_tokens: self.total_output_tokens,
            final_response,
            provisioned_packages: nix_state.provisioned,
            verified,
        })
    }

    pub async fn shutdown(self) -> Result<()> {
        self.sandbox.shutdown().await
    }
}
