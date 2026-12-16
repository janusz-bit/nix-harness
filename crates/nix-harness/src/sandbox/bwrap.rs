use crate::config::{NetworkMode, SandboxConfig};
use crate::policy::{is_valid_env_entry, validate_guest_cwd};
use crate::sandbox::nixos_container::run_bounded_command;
use crate::sandbox::{
    find_in_path, resolve_nix_base_runtime, NixBaseRuntime, SandboxExecOptions, SandboxInfo,
};
use anyhow::{anyhow, Context, Result};
use nix_harness_protocol::ExecResult;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tempfile::TempDir;
use tokio::process::Command;

/// Rootless Linux namespace isolation using `bubblewrap` (`bwrap`):
/// mounts `/nix/store` strictly read-only, `/workspace` read-write, clears host env,
/// provides a clean distro-independent `/nix/store` base runtime + synthetic `/etc`,
/// and isolates mount/PID/IPC/UTS/user/(optionally net) namespaces without root or KVM.
pub struct BwrapSandbox {
    info: SandboxInfo,
    bwrap_bin: PathBuf,
    workspace: PathBuf,
    runtime: NixBaseRuntime,
    etc_dir: TempDir,
    network: NetworkMode,
}

impl BwrapSandbox {
    pub async fn start(workspace: &Path, cfg: &SandboxConfig) -> Result<Self> {
        let bwrap_bin = find_in_path("bwrap").ok_or_else(|| anyhow!("bwrap not found in PATH"))?;
        let runtime = resolve_nix_base_runtime(cfg)?;

        // Minimal synthetic /etc files so tools like git/python work identically on any Linux
        // distro without exposing host /etc.
        let etc_dir = tempfile::Builder::new()
            .prefix("nix-harness-bwrap-etc-")
            .tempdir()
            .context("creating synthetic /etc tempdir for bwrap sandbox")?;
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        std::fs::write(
            etc_dir.path().join("passwd"),
            format!(
                "root:x:0:0:root:/root:/bin/sh\nagent:x:{uid}:{gid}:AI Agent:/home/agent:/bin/sh\nnobody:x:65534:65534:Nobody:/nonexistent:/bin/sh\n"
            ),
        )?;
        std::fs::write(
            etc_dir.path().join("group"),
            format!("root:x:0:\nagent:x:{gid}:\nnogroup:x:65534:\n"),
        )?;
        std::fs::write(
            etc_dir.path().join("hosts"),
            "127.0.0.1 localhost nix-harness-bwrap\n::1 localhost nix-harness-bwrap\n",
        )?;
        std::fs::write(
            etc_dir.path().join("nsswitch.conf"),
            "passwd: files\ngroup: files\nhosts: files dns\n",
        )?;

        let kernel_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_else(|_| "unknown".to_string())
            .trim()
            .to_string();

        let info = SandboxInfo {
            backend: "bwrap".to_string(),
            isolation: "Rootless Linux namespaces via bubblewrap (/nix/store RO + /workspace RW, clearenv)"
                .to_string(),
            kernel_release,
            hostname: "nix-harness-bwrap".to_string(),
            nix_store_ro: true,
            network: cfg.network.clone(),
            workspace_guest_path: "/workspace".to_string(),
        };

        Ok(Self {
            info,
            bwrap_bin,
            workspace: workspace.to_path_buf(),
            runtime,
            etc_dir,
            network: cfg.network.clone(),
        })
    }

    pub fn info(&self) -> &SandboxInfo {
        &self.info
    }

    pub async fn exec(&self, opts: SandboxExecOptions) -> Result<ExecResult> {
        let started = Instant::now();
        let mut path_parts: Vec<String> = opts
            .path_prepend
            .iter()
            .filter(|p| !p.is_empty())
            .cloned()
            .collect();
        if let Some(p) = opts.env.get("PATH") {
            if !p.is_empty() {
                path_parts.push(p.clone());
            }
        }
        path_parts.push(self.runtime.base_path.clone());
        path_parts.push("/bin".to_string());
        let merged_path = path_parts.join(":");

        let cwd = validate_guest_cwd(opts.cwd.as_deref())?;

        let mut cmd = Command::new(&self.bwrap_bin);
        cmd.arg("--unshare-all")
            .arg("--cap-drop")
            .arg("ALL")
            .arg("--die-with-parent")
            .arg("--new-session")
            .arg("--clearenv")
            .arg("--hostname")
            .arg("nix-harness-bwrap")
            .arg("--proc")
            .arg("/proc")
            .arg("--dev")
            .arg("/dev")
            .arg("--tmpfs")
            .arg("/tmp")
            .arg("--tmpfs")
            .arg("/run")
            .arg("--tmpfs")
            .arg("/home/agent")
            .arg("--ro-bind")
            .arg("/nix/store")
            .arg("/nix/store")
            .arg("--bind")
            .arg(&self.workspace)
            .arg("/workspace")
            .arg("--dir")
            .arg("/bin")
            .arg("--dir")
            .arg("/usr/bin")
            .arg("--dir")
            .arg("/etc")
            .arg("--symlink")
            .arg(&self.runtime.sh_bin)
            .arg("/bin/sh")
            .arg("--symlink")
            .arg(&self.runtime.sh_bin)
            .arg("/bin/bash")
            .arg("--symlink")
            .arg(&self.runtime.env_bin)
            .arg("/usr/bin/env")
            .arg("--ro-bind")
            .arg(self.etc_dir.path().join("passwd"))
            .arg("/etc/passwd")
            .arg("--ro-bind")
            .arg(self.etc_dir.path().join("group"))
            .arg("/etc/group")
            .arg("--ro-bind")
            .arg(self.etc_dir.path().join("hosts"))
            .arg("/etc/hosts")
            .arg("--ro-bind")
            .arg(self.etc_dir.path().join("nsswitch.conf"))
            .arg("/etc/nsswitch.conf");

        if self.network != NetworkMode::None {
            cmd.arg("--share-net");
            if Path::new("/etc/resolv.conf").exists() {
                cmd.arg("--ro-bind")
                    .arg("/etc/resolv.conf")
                    .arg("/etc/resolv.conf");
            }
        }

        if let Some(ref ca) = self.runtime.ca_bundle {
            cmd.arg("--dir")
                .arg("/etc/ssl/certs")
                .arg("--symlink")
                .arg(ca)
                .arg("/etc/ssl/certs/ca-bundle.crt")
                .arg("--symlink")
                .arg(ca)
                .arg("/etc/ssl/certs/ca-certificates.crt")
                .arg("--setenv")
                .arg("SSL_CERT_FILE")
                .arg("/etc/ssl/certs/ca-bundle.crt")
                .arg("--setenv")
                .arg("NIX_SSL_CERT_FILE")
                .arg("/etc/ssl/certs/ca-bundle.crt");
        }

        cmd.arg("--chdir")
            .arg(&cwd)
            .arg("--setenv")
            .arg("HOME")
            .arg("/home/agent")
            .arg("--setenv")
            .arg("TMPDIR")
            .arg("/tmp")
            .arg("--setenv")
            .arg("LANG")
            .arg("C.UTF-8")
            .arg("--setenv")
            .arg("PATH")
            .arg(&merged_path);

        for (k, v) in &opts.env {
            if k != "PATH" && is_valid_env_entry(k, v) {
                cmd.arg("--setenv").arg(k).arg(v);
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
