use crate::config::{NetworkMode, SandboxConfig};
use crate::policy::{is_valid_env_entry, validate_guest_cwd};
use crate::sandbox::{
    find_in_path, resolve_nix_base_runtime, SandboxExecOptions, SandboxInfo,
};
use anyhow::{anyhow, bail, Context, Result};
use nix_harness_protocol::ExecResult;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub fn resolve_container_toplevel(cfg: &SandboxConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.container_toplevel {
        if p.starts_with("/nix/store/") && p.exists() {
            return Some(p.clone());
        }
    }
    if let Ok(env_p) = std::env::var("NIX_HARNESS_CONTAINER_TOPLEVEL") {
        let p = PathBuf::from(env_p);
        if p.starts_with("/nix/store/") && p.exists() {
            return Some(p);
        }
    }
    // Intentionally do NOT auto-load `./result-container` from an untrusted workspace.
    None
}

/// Declarative NixOS container sandbox backed by `systemd-nspawn` (with `/nix/store` RO and
/// `/workspace` RW, using the Nix-built NixOS container system toplevel from `nix/container.nix`).
pub struct NixosContainerSandbox {
    info: SandboxInfo,
    nspawn_bin: PathBuf,
    workspace: PathBuf,
    base_path: String,
    rootfs: TempDir,
    network: NetworkMode,
}

impl NixosContainerSandbox {
    pub async fn start(workspace: &Path, cfg: &SandboxConfig) -> Result<Self> {
        let nspawn_bin = find_in_path("systemd-nspawn")
            .ok_or_else(|| anyhow!("systemd-nspawn not found in PATH"))?;

        if unsafe { libc::geteuid() != 0 } {
            bail!(
                "systemd-nspawn NixOS container isolation requires root privileges. \
                 Use `--backend microvm` (unprivileged KVM!) or `--backend bwrap` (unprivileged namespaces), \
                 or run `nixos-container` / `nix-harness --backend nixos-container` with root."
            );
        }

        let toplevel = resolve_container_toplevel(cfg);
        let rootfs = tempfile::Builder::new()
            .prefix("nix-harness-nspawn-")
            .tempdir()
            .context("creating NixOS container rootfs directory")?;

        // Populate minimal NixOS container root layout referencing /nix/store
        let root = rootfs.path();
        for dir in [
            "bin",
            "usr/bin",
            "etc/ssl/certs",
            "nix/store",
            "workspace",
            "tmp",
            "home/agent",
            "var/tmp",
            "run",
        ] {
            std::fs::create_dir_all(root.join(dir))?;
        }

        let (base_path, bash_bin, env_bin, ca_bundle) = if let Some(ref top) = toplevel {
            let sw_bin = top.join("sw/bin");
            let fallback_rt = resolve_nix_base_runtime(cfg).ok();
            let bash = sw_bin.join("bash");
            let env = sw_bin.join("env");
            let bash_resolved = if bash.exists() {
                bash
            } else if let Some(ref rt) = fallback_rt {
                rt.sh_bin.clone()
            } else {
                PathBuf::from("/bin/sh")
            };
            let env_resolved = if env.exists() {
                env
            } else if let Some(ref rt) = fallback_rt {
                rt.env_bin.clone()
            } else {
                PathBuf::from("/usr/bin/env")
            };
            let ca = fallback_rt.and_then(|rt| rt.ca_bundle);
            (sw_bin.display().to_string(), bash_resolved, env_resolved, ca)
        } else {
            let rt = resolve_nix_base_runtime(cfg)?;
            (rt.base_path, rt.sh_bin, rt.env_bin, rt.ca_bundle)
        };

        std::os::unix::fs::symlink(&bash_bin, root.join("bin/sh"))?;
        std::os::unix::fs::symlink(&bash_bin, root.join("bin/bash"))?;
        std::os::unix::fs::symlink(&env_bin, root.join("usr/bin/env"))?;
        if let Some(ref ca) = ca_bundle {
            std::os::unix::fs::symlink(ca, root.join("etc/ssl/certs/ca-bundle.crt"))?;
            std::os::unix::fs::symlink(ca, root.join("etc/ssl/certs/ca-certificates.crt"))?;
        }

        std::fs::write(
            root.join("etc/os-release"),
            "NAME=NixOS\nID=nixos\nPRETTY_NAME=\"NixOS (nix-harness container)\"\n",
        )?;
        std::fs::write(
            root.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nagent:x:1000:1000:AI Agent:/home/agent:/bin/sh\n",
        )?;
        std::fs::write(root.join("etc/group"), "root:x:0:\nusers:x:100:agent\nagent:x:1000:\n")?;
        std::fs::write(root.join("etc/hosts"), "127.0.0.1 localhost nix-harness-container\n")?;

        let kernel_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_else(|_| "unknown".to_string())
            .trim()
            .to_string();

        let info = SandboxInfo {
            backend: "nixos-container".to_string(),
            isolation: format!(
                "NixOS systemd-nspawn container ({}; /nix/store RO + /workspace RW)",
                toplevel
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "host NixOS sw".to_string())
            ),
            kernel_release,
            hostname: "nix-harness-container".to_string(),
            nix_store_ro: true,
            network: cfg.network.clone(),
            workspace_guest_path: "/workspace".to_string(),
        };

        Ok(Self {
            info,
            nspawn_bin,
            workspace: workspace.to_path_buf(),
            base_path,
            rootfs,
            network: cfg.network.clone(),
        })
    }

    pub fn info(&self) -> &SandboxInfo {
        &self.info
    }

    pub async fn exec(&self, opts: SandboxExecOptions) -> Result<ExecResult> {
        let started = Instant::now();
        let mut path_parts = opts.path_prepend.clone();
        if let Some(p) = opts.env.get("PATH") {
            if !p.is_empty() {
                path_parts.push(p.clone());
            }
        }
        path_parts.push(self.base_path.clone());
        path_parts.push("/bin".to_string());
        let merged_path = path_parts.join(":");

        let cwd = validate_guest_cwd(opts.cwd.as_deref())?;

        let mut cmd = Command::new(&self.nspawn_bin);
        cmd.arg("--quiet")
            .arg("--as-pid2")
            .arg("--register=no")
            .arg("--keep-unit")
            .arg("--directory")
            .arg(self.rootfs.path())
            .arg("--hostname=nix-harness-container")
            .arg("--bind-ro=/nix/store:/nix/store")
            .arg(format!("--bind={}:/workspace", self.workspace.display()))
            .arg(format!("--chdir={cwd}"))
            .arg("--setenv=HOME=/home/agent")
            .arg("--setenv=TMPDIR=/tmp")
            .arg("--setenv=LANG=C.UTF-8")
            .arg(format!("--setenv=PATH={merged_path}"));

        if self.network == NetworkMode::None {
            cmd.arg("--private-network");
        }

        for (k, v) in &opts.env {
            if k != "PATH" && is_valid_env_entry(k, v) {
                cmd.arg(format!("--setenv={k}={v}"));
            }
        }

        cmd.arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg(&opts.command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        run_bounded_command(cmd, opts.timeout_ms, opts.max_output_bytes, started).await
    }

    pub async fn shutdown(self) -> Result<()> {
        Ok(())
    }
}

pub(crate) async fn run_bounded_command(
    mut cmd: Command,
    timeout_ms: u64,
    max_output_bytes: usize,
    started: Instant,
) -> Result<ExecResult> {
    let mut child = cmd.spawn().context("spawning sandboxed command")?;
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");

    let max_bytes = max_output_bytes.max(1024);
    let out_task = tokio::spawn(async move { read_capped_async(&mut stdout_pipe, max_bytes).await });
    let err_task = tokio::spawn(async move { read_capped_async(&mut stderr_pipe, max_bytes).await });

    let timeout = Duration::from_millis(timeout_ms.max(100));
    let (timed_out, status) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => (false, Some(status)),
        Ok(Err(e)) => return Err(e).context("waiting for sandboxed command"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (true, None)
        }
    };

    let (stdout, out_trunc) = out_task.await.unwrap_or_default();
    let (stderr, err_trunc) = err_task.await.unwrap_or_default();

    let exit_code = if timed_out {
        124
    } else {
        status.and_then(|s| s.code()).unwrap_or(1)
    };

    Ok(ExecResult {
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        timed_out,
        truncated: out_trunc || err_trunc,
    })
}

async fn read_capped_async<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> (String, bool) {
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < max_bytes {
                    let take = (max_bytes - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}
