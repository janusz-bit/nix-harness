pub mod bwrap;
pub mod microvm;
pub mod nixos_container;

use crate::config::{NetworkMode, SandboxBackendKind, SandboxConfig};
use anyhow::{bail, Result};
use nix_harness_protocol::{ExecResult, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxInfo {
    pub backend: String,
    pub isolation: String,
    pub kernel_release: String,
    pub hostname: String,
    pub nix_store_ro: bool,
    pub network: NetworkMode,
    pub workspace_guest_path: String,
}

#[derive(Debug, Clone)]
pub struct SandboxExecOptions {
    pub command: String,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub path_prepend: Vec<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
}

impl SandboxExecOptions {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            cwd: Some("/workspace".to_string()),
            env: BTreeMap::new(),
            path_prepend: Vec::new(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

pub enum ActiveSandbox {
    MicroVm(Box<microvm::MicroVmSandbox>),
    NixosContainer(nixos_container::NixosContainerSandbox),
    Bwrap(bwrap::BwrapSandbox),
}

impl ActiveSandbox {
    pub async fn start(workspace: &Path, cfg: &SandboxConfig) -> Result<Self> {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        match cfg.backend {
            SandboxBackendKind::MicroVm => {
                let vm = microvm::MicroVmSandbox::start(&workspace, cfg).await?;
                Ok(Self::MicroVm(Box::new(vm)))
            }
            SandboxBackendKind::NixosContainer => {
                let c = nixos_container::NixosContainerSandbox::start(&workspace, cfg).await?;
                Ok(Self::NixosContainer(c))
            }
            SandboxBackendKind::Bwrap => {
                let b = bwrap::BwrapSandbox::start(&workspace, cfg).await?;
                Ok(Self::Bwrap(b))
            }
            SandboxBackendKind::Auto => {
                let report = diagnose_host(cfg);
                if report.microvm_ready {
                    tracing::info!("auto-selected KVM MicroVM sandbox backend");
                    let vm = microvm::MicroVmSandbox::start(&workspace, cfg).await?;
                    Ok(Self::MicroVm(Box::new(vm)))
                } else if report.nixos_container_ready {
                    tracing::info!("auto-selected NixOS Container sandbox backend");
                    let c = nixos_container::NixosContainerSandbox::start(&workspace, cfg).await?;
                    Ok(Self::NixosContainer(c))
                } else if report.bwrap_ready {
                    tracing::info!("auto-selected Bubblewrap rootless namespace sandbox backend");
                    let b = bwrap::BwrapSandbox::start(&workspace, cfg).await?;
                    Ok(Self::Bwrap(b))
                } else {
                    bail!(
                        "No isolation backend is available on this host. Run `nix-harness sandbox doctor` for details."
                    );
                }
            }
        }
    }

    pub fn info(&self) -> &SandboxInfo {
        match self {
            Self::MicroVm(v) => v.info(),
            Self::NixosContainer(c) => c.info(),
            Self::Bwrap(b) => b.info(),
        }
    }

    pub async fn exec(&self, opts: SandboxExecOptions) -> Result<ExecResult> {
        match self {
            Self::MicroVm(v) => v.exec(opts).await,
            Self::NixosContainer(c) => c.exec(opts).await,
            Self::Bwrap(b) => b.exec(opts).await,
        }
    }

    pub async fn shutdown(self) -> Result<()> {
        match self {
            Self::MicroVm(v) => v.shutdown().await,
            Self::NixosContainer(c) => c.shutdown().await,
            Self::Bwrap(b) => b.shutdown().await,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub kvm_accessible: bool,
    pub vhost_vsock_accessible: bool,
    pub qemu_path: Option<String>,
    pub virtiofsd_path: Option<String>,
    pub passt_path: Option<String>,
    pub systemd_nspawn_path: Option<String>,
    pub nixos_container_path: Option<String>,
    pub bwrap_path: Option<String>,
    pub microvm_image: Option<String>,
    pub guest_bin: Option<String>,
    pub container_toplevel: Option<String>,
    pub nix_base_runtime_ready: bool,
    pub is_root: bool,
    pub microvm_ready: bool,
    pub nixos_container_ready: bool,
    pub bwrap_ready: bool,
}

/// Distro-independent `/nix/store` base runtime tools (`bash`, `env`, coreutils `PATH`, CA bundle)
/// used by `bwrap` and `nixos-container` so they work identically on Ubuntu/Fedora/Arch + Nix
/// without touching host `/usr/bin` or `/run/current-system`.
#[derive(Debug, Clone)]
pub struct NixBaseRuntime {
    pub sh_bin: PathBuf,
    pub env_bin: PathBuf,
    pub base_path: String,
    pub ca_bundle: Option<PathBuf>,
}

fn is_nix_store_file(p: &Path) -> bool {
    p.starts_with("/nix/store/") && p.is_file()
}

fn store_path_from_env(var: &str) -> Option<PathBuf> {
    let val = std::env::var(var).ok()?;
    let p = PathBuf::from(val.trim());
    if is_nix_store_file(&p) {
        Some(p)
    } else {
        None
    }
}

fn store_path_entries_from_colon_list(raw: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    for entry in raw.split(':') {
        let trimmed = entry.trim();
        if trimmed.starts_with("/nix/store/") && Path::new(trimmed).is_dir() {
            let s = trimmed.to_string();
            if !dirs.contains(&s) {
                dirs.push(s);
            }
        }
    }
    dirs
}

fn resolve_real_store_bin_in_dirs(name: &str, dirs: &[String]) -> Option<PathBuf> {
    for d in dirs {
        let candidate = Path::new(d).join(name);
        if candidate.is_file() {
            let real = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            if is_nix_store_file(&real) {
                return Some(real);
            }
        }
    }
    None
}

fn resolve_real_store_bin_from_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            if let Ok(real) = std::fs::canonicalize(&candidate) {
                if is_nix_store_file(&real) {
                    return Some(real);
                }
            }
        }
    }
    None
}

pub fn resolve_nix_base_runtime(cfg: &SandboxConfig) -> Result<NixBaseRuntime> {
    let manifest = microvm::resolve_microvm_image(cfg)
        .and_then(|img| std::fs::read_to_string(img.join("manifest.json")).ok())
        .and_then(|raw| serde_json::from_str::<microvm::MicroVmManifest>(&raw).ok());

    let toplevel = nixos_container::resolve_container_toplevel(cfg);

    // 1. Collect `/nix/store/.../bin` base PATH entries (env -> manifest -> container toplevel -> host PATH)
    let mut base_dirs: Vec<String> = Vec::new();
    if let Ok(env_base) = std::env::var("NIX_HARNESS_BASE_PATH") {
        for d in store_path_entries_from_colon_list(&env_base) {
            if !base_dirs.contains(&d) {
                base_dirs.push(d);
            }
        }
    }
    if base_dirs.is_empty() {
        if let Some(ref m) = manifest {
            for d in store_path_entries_from_colon_list(&m.base_path) {
                if !base_dirs.contains(&d) {
                    base_dirs.push(d);
                }
            }
        }
    }
    if base_dirs.is_empty() {
        if let Some(ref top) = toplevel {
            let sw_bin = top.join("sw/bin");
            if sw_bin.starts_with("/nix/store/") && sw_bin.is_dir() {
                base_dirs.push(sw_bin.display().to_string());
            }
        }
    }
    if base_dirs.is_empty() {
        for tool in ["bash", "env", "ls", "grep", "sed", "find", "git", "awk", "diff"] {
            if let Some(real) = resolve_real_store_bin_from_path(tool) {
                if let Some(parent) = real.parent() {
                    let s = parent.display().to_string();
                    if s.starts_with("/nix/store/") && !base_dirs.contains(&s) {
                        base_dirs.push(s);
                    }
                }
            }
        }
    }

    // 2. Resolve `/bin/sh` (`bash`) strictly inside `/nix/store/`
    let sh_bin = store_path_from_env("NIX_HARNESS_BASH_BIN")
        .or_else(|| {
            manifest
                .as_ref()
                .map(|m| PathBuf::from(&m.bash))
                .filter(|p| is_nix_store_file(p))
        })
        .or_else(|| resolve_real_store_bin_in_dirs("bash", &base_dirs))
        .or_else(|| resolve_real_store_bin_in_dirs("sh", &base_dirs))
        .or_else(|| resolve_real_store_bin_from_path("bash"))
        .or_else(|| resolve_real_store_bin_from_path("sh"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No /nix/store shell (bash/sh) found for sandbox. Run via `nix run .#default` or `nix develop`, or set NIX_HARNESS_BASH_BIN and NIX_HARNESS_BASE_PATH."
            )
        })?;

    // 3. Resolve `/usr/bin/env` strictly inside `/nix/store/`
    let env_bin = store_path_from_env("NIX_HARNESS_ENV_BIN")
        .or_else(|| {
            manifest
                .as_ref()
                .and_then(|m| m.env.as_deref())
                .map(PathBuf::from)
                .filter(|p| is_nix_store_file(p))
        })
        .or_else(|| resolve_real_store_bin_in_dirs("env", &base_dirs))
        .or_else(|| resolve_real_store_bin_from_path("env"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "No /nix/store `env` binary found for sandbox. Run via `nix run .#default` or `nix develop`, or set NIX_HARNESS_ENV_BIN."
            )
        })?;

    // Ensure parent directories of sh_bin and env_bin are present on base_path
    for bin in [&sh_bin, &env_bin] {
        if let Some(parent) = bin.parent() {
            let s = parent.display().to_string();
            if s.starts_with("/nix/store/") && !base_dirs.contains(&s) {
                base_dirs.push(s);
            }
        }
    }

    // 4. Resolve CA certificate bundle strictly inside `/nix/store/`
    let ca_bundle = store_path_from_env("NIX_HARNESS_CA_BUNDLE")
        .or_else(|| {
            manifest
                .as_ref()
                .map(|m| PathBuf::from(&m.ca_bundle))
                .filter(|p| is_nix_store_file(p))
        })
        .or_else(|| {
            [
                "/etc/ssl/certs/ca-bundle.crt",
                "/etc/ssl/certs/ca-certificates.crt",
            ]
            .iter()
            .find_map(|p| std::fs::canonicalize(p).ok())
            .filter(|p| is_nix_store_file(p))
        });

    Ok(NixBaseRuntime {
        sh_bin,
        env_bin,
        base_path: base_dirs.join(":"),
        ca_bundle,
    })
}

pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn diagnose_host(cfg: &SandboxConfig) -> DoctorReport {
    let kvm_accessible = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    let vhost_vsock_accessible = Path::new("/dev/vhost-vsock").exists();

    let qemu_bin_name = if cfg!(target_arch = "aarch64") {
        "qemu-system-aarch64"
    } else {
        "qemu-system-x86_64"
    };
    let qemu_path = find_in_path(qemu_bin_name);
    let virtiofsd_path = find_in_path("virtiofsd");
    let passt_path = find_in_path("passt");
    let systemd_nspawn_path = find_in_path("systemd-nspawn");
    let nixos_container_path = find_in_path("nixos-container");
    let bwrap_path = find_in_path("bwrap");

    let microvm_image = microvm::resolve_microvm_image(cfg);
    let guest_bin = microvm::resolve_guest_bin(cfg, microvm_image.as_deref());
    let container_toplevel = nixos_container::resolve_container_toplevel(cfg);
    let nix_base_runtime_ready = resolve_nix_base_runtime(cfg).is_ok();
    let is_root = unsafe { libc::geteuid() == 0 };

    let microvm_ready = kvm_accessible
        && qemu_path.is_some()
        && virtiofsd_path.is_some()
        && microvm_image.is_some()
        && guest_bin.is_some();

    let nixos_container_ready = is_root
        && (systemd_nspawn_path.is_some() || nixos_container_path.is_some())
        && (container_toplevel.is_some() || nix_base_runtime_ready);

    let bwrap_ready = bwrap_path.is_some() && nix_base_runtime_ready;

    DoctorReport {
        kvm_accessible,
        vhost_vsock_accessible,
        qemu_path: qemu_path.map(|p| p.display().to_string()),
        virtiofsd_path: virtiofsd_path.map(|p| p.display().to_string()),
        passt_path: passt_path.map(|p| p.display().to_string()),
        systemd_nspawn_path: systemd_nspawn_path.map(|p| p.display().to_string()),
        nixos_container_path: nixos_container_path.map(|p| p.display().to_string()),
        bwrap_path: bwrap_path.map(|p| p.display().to_string()),
        microvm_image: microvm_image.map(|p| p.display().to_string()),
        guest_bin: guest_bin.map(|p| p.display().to_string()),
        container_toplevel: container_toplevel.map(|p| p.display().to_string()),
        nix_base_runtime_ready,
        is_root,
        microvm_ready,
        nixos_container_ready,
        bwrap_ready,
    }
}
