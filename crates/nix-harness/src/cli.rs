use crate::config::{NetworkMode, ProviderKind, SandboxBackendKind};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "nix-harness",
    version,
    about = "Nix-native AI agent harness with KVM microVM / NixOS container isolation and multi-provider LLM support"
)]
pub struct Cli {
    /// Workspace directory mounted at /workspace inside the sandbox (defaults to current directory)
    #[arg(long, short = 'w', global = true, default_value = ".")]
    pub workspace: PathBuf,

    /// Explicit path to nix-harness.toml config file
    #[arg(long, short = 'c', global = true)]
    pub config: Option<PathBuf>,

    /// Enable verbose turn/tool tracing on stderr
    #[arg(long, short = 'v', global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run a single autonomous AI agent task inside an isolated Nix sandbox
    Run(RunArgs),
    /// Start an interactive REPL sharing a persistent MicroVM / NixOS container session
    Repl(ReplArgs),
    /// Execute a command directly inside the Nix sandbox without invoking an LLM
    Exec(ExecArgs),
    /// Inspect and diagnose isolation backends (KVM MicroVM, NixOS container, Bubblewrap)
    Sandbox {
        #[command(subcommand)]
        action: SandboxCommands,
    },
    /// Host-side Nix environment commands (policy-guarded provisioning & devShell inspection)
    Nix {
        #[command(subcommand)]
        action: NixCommands,
    },
    /// List and inspect recorded JSONL session transcripts
    Session {
        #[command(subcommand)]
        action: SessionCommands,
    },
    /// Generate a documented nix-harness.toml configuration file in the workspace
    Init {
        /// Overwrite existing nix-harness.toml if present
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Args, Clone)]
pub struct CommonRuntimeArgs {
    /// Isolation backend: auto, microvm, nixos-container, or bwrap
    #[arg(long, value_enum)]
    pub backend: Option<SandboxBackendKind>,

    /// Guest networking mode: none (air-gapped), slirp, or passt
    #[arg(long, value_enum)]
    pub network: Option<NetworkMode>,

    /// MicroVM RAM in MiB
    #[arg(long)]
    pub memory_mb: Option<u32>,

    /// MicroVM vCPU count
    #[arg(long)]
    pub vcpus: Option<u32>,

    /// Nix packages to pre-provision before starting (comma-separated or repeated)
    #[arg(long = "pkg", value_delimiter = ',')]
    pub packages: Vec<String>,

    /// Disable automatic flake.nix devShell loading
    #[arg(long)]
    pub no_devshell: bool,
}

#[derive(Debug, Args, Clone)]
pub struct CommonProviderArgs {
    /// LLM API provider: openai (OpenAI-compatible / Ollama / OpenRouter), anthropic, or gemini
    #[arg(long, value_enum)]
    pub provider: Option<ProviderKind>,

    /// Model identifier (e.g. mimo-v2.6:latest, claude-sonnet-4-20250514, gemini-2.5-pro)
    #[arg(long, short = 'm')]
    pub model: Option<String>,

    /// Custom API base URL (e.g. http://127.0.0.1:11434/v1 for Ollama)
    #[arg(long)]
    pub base_url: Option<String>,

    /// Custom environment variable name holding the provider API key
    #[arg(long)]
    pub api_key_env: Option<String>,

    /// Maximum reasoning turns
    #[arg(long)]
    pub max_turns: Option<usize>,

    /// Verification command to run via nix_verify or the completion gate
    #[arg(long)]
    pub verify_cmd: Option<String>,

    /// Require verify_cmd to pass before allowing the agent to finish
    #[arg(long)]
    pub require_verify: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Task prompt for the AI agent
    pub prompt: String,

    #[command(flatten)]
    pub runtime: CommonRuntimeArgs,

    #[command(flatten)]
    pub llm: CommonProviderArgs,

    /// Emit full run summary as JSON to stdout
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ReplArgs {
    #[command(flatten)]
    pub runtime: CommonRuntimeArgs,

    #[command(flatten)]
    pub llm: CommonProviderArgs,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[command(flatten)]
    pub runtime: CommonRuntimeArgs,

    /// Command timeout in seconds
    #[arg(long, default_value_t = 120)]
    pub timeout_secs: u64,

    /// Print sandbox info banner to stderr before executing
    #[arg(long)]
    pub info: bool,

    /// Command and arguments to execute inside the sandbox
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum SandboxCommands {
    /// Check host support for KVM MicroVM, NixOS container, and Bubblewrap backends
    Doctor {
        /// Output diagnostics as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum NixCommands {
    /// Provision nixpkgs attributes using host policy + binary-cache guard
    Provision {
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Inspect the workspace flake.nix devShell environment that would be injected into the guest
    Devshell,
}

#[derive(Debug, Subcommand)]
pub enum SessionCommands {
    /// List recorded session transcripts in this workspace
    List,
    /// Inspect a session transcript by file path or session ID
    Inspect {
        target: String,
    },
}
