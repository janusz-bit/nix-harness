use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    #[value(name = "openai")]
    #[serde(rename = "openai")]
    OpenAi,
    #[value(name = "anthropic")]
    #[serde(rename = "anthropic")]
    Anthropic,
    #[value(name = "gemini")]
    #[serde(rename = "gemini")]
    Gemini,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxBackendKind {
    #[default]
    Auto,
    #[value(name = "microvm")]
    #[serde(rename = "microvm")]
    MicroVm,
    #[value(name = "nixos-container")]
    #[serde(rename = "nixos-container")]
    NixosContainer,
    Bwrap,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    #[default]
    None,
    Slirp,
    Passt,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessConfig {
    pub provider: ProviderConfig,
    pub sandbox: SandboxConfig,
    pub nix: NixPolicyConfig,
    pub agent: AgentConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub timeout_secs: u64,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::OpenAi,
            model: "gpt-4.1".to_string(),
            base_url: None,
            api_key_env: None,
            max_tokens: 4096,
            temperature: Some(0.1),
            timeout_secs: 180,
        }
    }
}

impl ProviderConfig {
    pub fn resolve_api_key(&self) -> Option<String> {
        if let Some(ref custom_env) = self.api_key_env {
            if let Ok(v) = std::env::var(custom_env) {
                if !v.trim().is_empty() {
                    return Some(v);
                }
            }
        }
        let default_env = match self.kind {
            ProviderKind::OpenAi => "OPENAI_API_KEY",
            ProviderKind::Anthropic => "ANTHROPIC_API_KEY",
            ProviderKind::Gemini => "GEMINI_API_KEY",
        };
        std::env::var(default_env)
            .ok()
            .filter(|v| !v.trim().is_empty())
    }

    pub fn effective_base_url(&self) -> String {
        if let Some(ref url) = self.base_url {
            return url.trim_end_matches('/').to_string();
        }
        match self.kind {
            ProviderKind::OpenAi => std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string())
                .trim_end_matches('/')
                .to_string(),
            ProviderKind::Anthropic => std::env::var("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|_| "https://api.anthropic.com".to_string())
                .trim_end_matches('/')
                .to_string(),
            ProviderKind::Gemini => std::env::var("GEMINI_BASE_URL")
                .unwrap_or_else(|_| "https://generativelanguage.googleapis.com".to_string())
                .trim_end_matches('/')
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    pub backend: SandboxBackendKind,
    pub memory_mb: u32,
    pub vcpus: u32,
    pub network: NetworkMode,
    pub microvm_image: Option<PathBuf>,
    pub guest_bin: Option<PathBuf>,
    pub container_toplevel: Option<PathBuf>,
    pub boot_timeout_secs: u64,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            backend: SandboxBackendKind::Auto,
            memory_mb: 1024,
            vcpus: 2,
            network: NetworkMode::None,
            microvm_image: None,
            guest_bin: None,
            container_toplevel: None,
            boot_timeout_secs: 20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NixPolicyConfig {
    pub nixpkgs_ref: String,
    pub max_local_builds: usize,
    pub allowed_packages: Vec<String>,
    pub blocked_packages: Vec<String>,
    pub auto_load_flake_devshell: bool,
    pub initial_packages: Vec<String>,
    pub allow_impure_eval: bool,
    /// Allow the agent to trigger `nix flake check` on the host against `/workspace/flake.nix`.
    /// Disabled by default so a prompt-injected agent cannot cause host-side Nix evaluation/fetches
    /// of untrusted modifications to `flake.nix`.
    pub allow_host_flake_check: bool,
}

impl Default for NixPolicyConfig {
    fn default() -> Self {
        Self {
            nixpkgs_ref: "nixpkgs".to_string(),
            max_local_builds: 0,
            allowed_packages: Vec::new(),
            blocked_packages: vec![
                "sudo".to_string(),
                "su".to_string(),
                "doas".to_string(),
            ],
            auto_load_flake_devshell: true,
            initial_packages: Vec::new(),
            allow_impure_eval: false,
            allow_host_flake_check: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub max_turns: usize,
    pub max_tool_calls_per_turn: usize,
    pub command_timeout_secs: u64,
    pub max_output_bytes: usize,
    pub verify_cmd: Option<String>,
    pub require_verify_before_finish: bool,
    pub system_prompt_extra: Option<String>,
    pub sessions_dir: PathBuf,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: 24,
            max_tool_calls_per_turn: 12,
            command_timeout_secs: 120,
            max_output_bytes: 64 * 1024,
            verify_cmd: None,
            require_verify_before_finish: false,
            system_prompt_extra: None,
            sessions_dir: PathBuf::from(".nix-harness/sessions"),
        }
    }
}

impl HarnessConfig {
    /// Load configuration strictly from trusted host paths:
    /// 1. Built-in defaults
    /// 2. System NixOS module config (`/etc/nix-harness/config.toml`) if present
    /// 3. User XDG config (`$XDG_CONFIG_HOME/nix-harness/config.toml` or `~/.config/nix-harness/config.toml`)
    /// 4. Explicit `--config <path>` if provided
    ///
    /// Untrusted workspace `./nix-harness.toml` files are intentionally NOT auto-loaded so
    /// cloning an untrusted repository cannot hijack `provider.base_url` (API key exfiltration),
    /// weaken Nix policy, or override `guest_bin` / network isolation.
    pub fn load(_workspace: &Path, explicit: Option<&Path>) -> Result<Self> {
        let candidates: Vec<PathBuf> = if let Some(p) = explicit {
            vec![p.to_path_buf()]
        } else {
            let mut list = Vec::new();
            let sys = PathBuf::from("/etc/nix-harness/config.toml");
            if sys.is_file() {
                list.push(sys);
            }
            let user_cfg = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
                .map(|d| d.join("nix-harness/config.toml"));
            if let Some(uc) = user_cfg {
                if uc.is_file() {
                    list.push(uc);
                }
            }
            list
        };

        let mut cfg = Self::default();
        for path in candidates {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config file {}", path.display()))?;
            cfg = toml::from_str(&raw)
                .with_context(|| format!("parsing TOML config {}", path.display()))?;
        }
        Ok(cfg)
    }

    pub fn example_toml() -> String {
        toml::to_string_pretty(&Self::default()).unwrap_or_default()
    }
}
