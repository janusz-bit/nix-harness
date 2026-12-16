use crate::config::{NetworkMode, SandboxConfig};
use crate::sandbox::{find_in_path, SandboxExecOptions, SandboxInfo};
use anyhow::{anyhow, bail, Context, Result};
use nix_harness_protocol::{
    decode_line, encode_line, ExecRequest, ExecResult, GuestInfo, GuestMessage, GuestResponse,
    HostMessage, HostOp,
};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

/// Maximum NDJSON response line size accepted from the guest over virtio-serial (2 MiB).
/// Prevents a compromised guest from exhausting host memory by sending an unbounded line.
const MAX_GUEST_FRAME_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicroVmManifest {
    pub kernel_version: String,
    pub mod_dir_version: String,
    pub kernel: String,
    pub initrd: String,
    pub base_path: String,
    pub bash: String,
    #[serde(default)]
    pub env: Option<String>,
    pub ca_bundle: String,
    pub default_guest_bin: Option<String>,
}

pub fn resolve_microvm_image(cfg: &SandboxConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.microvm_image {
        if p.join("manifest.json").is_file() {
            return Some(p.clone());
        }
    }
    if let Ok(env_p) = std::env::var("NIX_HARNESS_MICROVM_IMAGE") {
        let p = PathBuf::from(env_p);
        if p.join("manifest.json").is_file() {
            return Some(p);
        }
    }
    // Intentionally do NOT auto-load `./result` or `./result-microvm` from an untrusted workspace.
    None
}

pub fn resolve_guest_bin(cfg: &SandboxConfig, image_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = &cfg.guest_bin {
        if p.is_file() {
            return Some(p.clone());
        }
    }
    if let Ok(env_p) = std::env::var("NIX_HARNESS_GUEST_BIN") {
        let p = PathBuf::from(env_p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(img) = image_dir {
        if let Ok(raw) = std::fs::read_to_string(img.join("manifest.json")) {
            if let Ok(manifest) = serde_json::from_str::<MicroVmManifest>(&raw) {
                if let Some(gb) = manifest.default_guest_bin {
                    let p = PathBuf::from(gb);
                    if p.starts_with("/nix/store/") && p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("nix-harness-guest");
            if sibling.is_file() {
                return Some(sibling);
            }
            // During `cargo test`, test binary sits in target/debug/deps/
            if let Some(parent_dir) = dir.parent() {
                let candidate = parent_dir.join("nix-harness-guest");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    find_in_path("nix-harness-guest")
}

struct AgentChannel {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

pub struct MicroVmSandbox {
    info: SandboxInfo,
    channel: Mutex<AgentChannel>,
    next_id: AtomicU64,
    qemu: Mutex<Option<Child>>,
    helpers: Mutex<Vec<Child>>,
    console_log: PathBuf,
    _runtime_dir: TempDir,
}

impl MicroVmSandbox {
    pub async fn start(workspace: &Path, cfg: &SandboxConfig) -> Result<Self> {
        let image_dir = resolve_microvm_image(cfg).ok_or_else(|| {
            anyhow!(
                "MicroVM image not found. Build it with `nix build .#microvm-image -o result-microvm` or enter `nix develop`."
            )
        })?;
        let manifest_raw = std::fs::read_to_string(image_dir.join("manifest.json"))
            .with_context(|| format!("reading {}/manifest.json", image_dir.display()))?;
        let manifest: MicroVmManifest = serde_json::from_str(&manifest_raw)
            .context("parsing microVM manifest.json")?;
        if !Path::new(&manifest.kernel).starts_with("/nix/store/")
            || !Path::new(&manifest.initrd).starts_with("/nix/store/")
        {
            bail!(
                "Security invariant violated: microVM kernel and initrd in manifest.json must reside inside /nix/store/"
            );
        }

        let guest_bin = resolve_guest_bin(cfg, Some(&image_dir)).ok_or_else(|| {
            anyhow!(
                "nix-harness-guest binary not found. Build with `cargo build -p nix-harness-guest` or set NIX_HARNESS_GUEST_BIN."
            )
        })?;
        let guest_bin = std::fs::canonicalize(&guest_bin).unwrap_or(guest_bin);

        let qemu_bin_name = if cfg!(target_arch = "aarch64") {
            "qemu-system-aarch64"
        } else {
            "qemu-system-x86_64"
        };
        let qemu_bin = find_in_path(qemu_bin_name)
            .ok_or_else(|| anyhow!("{qemu_bin_name} not found in PATH"))?;
        let virtiofsd_bin =
            find_in_path("virtiofsd").ok_or_else(|| anyhow!("virtiofsd not found in PATH"))?;

        let runtime_dir = tempfile::Builder::new()
            .prefix("nix-harness-vm-")
            .tempdir()
            .context("creating microVM runtime tempdir")?;
        std::fs::set_permissions(runtime_dir.path(), std::fs::Permissions::from_mode(0o700))
            .context("setting 0700 permissions on microVM runtime tempdir")?;

        let nixstore_sock = runtime_dir.path().join("nixstore.sock");
        let workspace_sock = runtime_dir.path().join("workspace.sock");
        let runtime_sock = runtime_dir.path().join("runtime.sock");
        let agent_sock = runtime_dir.path().join("agent.sock");
        let console_log = runtime_dir.path().join("console.log");

        let mut helpers: Vec<Child> = Vec::new();

        // 1. virtiofsd for /nix/store (read-only)
        let nixstore_daemon = spawn_virtiofsd(
            &virtiofsd_bin,
            &nixstore_sock,
            Path::new("/nix/store"),
            true,
            &runtime_dir.path().join("virtiofsd-nixstore.log"),
        )
        .await?;
        helpers.push(nixstore_daemon);

        // 2. virtiofsd for /workspace (read-write)
        let workspace_daemon = spawn_virtiofsd(
            &virtiofsd_bin,
            &workspace_sock,
            workspace,
            false,
            &runtime_dir.path().join("virtiofsd-workspace.log"),
        )
        .await?;
        helpers.push(workspace_daemon);

        // 3. Optional RO virtiofsd mount if guest binary is outside /nix/store (dev / cargo test)
        let (guest_cmdline_path, mount_runtime) = if guest_bin.starts_with("/nix/store/") {
            (guest_bin.display().to_string(), false)
        } else {
            let parent = guest_bin
                .parent()
                .ok_or_else(|| anyhow!("invalid guest_bin path"))?;
            let fname = guest_bin
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("invalid guest_bin filename"))?;
            let rt_daemon = spawn_virtiofsd(
                &virtiofsd_bin,
                &runtime_sock,
                parent,
                true,
                &runtime_dir.path().join("virtiofsd-runtime.log"),
            )
            .await?;
            helpers.push(rt_daemon);
            (format!("/run/nix-harness-bin/{fname}"), true)
        };

        // 4. Optional passt network helper
        let passt_sock = runtime_dir.path().join("passt.sock");
        if cfg.network == NetworkMode::Passt {
            let passt_bin =
                find_in_path("passt").ok_or_else(|| anyhow!("passt not found in PATH"))?;
            let passt_log = std::fs::File::create(runtime_dir.path().join("passt.log"))?;
            let passt_err = passt_log.try_clone()?;
            let child = Command::new(&passt_bin)
                .arg("--foreground")
                .arg("--socket")
                .arg(&passt_sock)
                .stdin(Stdio::null())
                .stdout(Stdio::from(passt_log))
                .stderr(Stdio::from(passt_err))
                .kill_on_drop(true)
                .spawn()
                .context("spawning passt network backend")?;
            helpers.push(child);
            wait_for_socket(&passt_sock, Duration::from_secs(3)).await?;
        }

        // 5. Build QEMU KVM microVM invocation
        let kvm_available = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();

        let mut qemu_cmd = Command::new(&qemu_bin);
        if cfg!(target_arch = "aarch64") {
            qemu_cmd.args(["-machine", if kvm_available { "virt,accel=kvm" } else { "virt" }]);
            qemu_cmd.args(["-cpu", if kvm_available { "host" } else { "cortex-a57" }]);
        } else {
            qemu_cmd.args(["-machine", if kvm_available { "q35,accel=kvm" } else { "q35" }]);
            if kvm_available {
                qemu_cmd.args(["-cpu", "host"]);
            }
        }

        let mem_arg = format!("{}M", cfg.memory_mb);
        let memdev_arg = format!("memory-backend-memfd,id=mem,size={}M,share=on", cfg.memory_mb);

        qemu_cmd
            .args(["-smp", &cfg.vcpus.to_string()])
            .args(["-m", &mem_arg])
            .args(["-object", &memdev_arg])
            .args(["-numa", "node,memdev=mem"])
            .args(["-nodefaults", "-nographic", "-no-reboot", "-monitor", "none"])
            .args(["-serial", &format!("file:{}", console_log.display())])
            // virtiofs: /nix/store (RO)
            .args([
                "-chardev",
                &format!("socket,id=char-nixstore,path={}", nixstore_sock.display()),
            ])
            .args([
                "-device",
                "vhost-user-fs-pci,chardev=char-nixstore,tag=nixstore",
            ])
            // virtiofs: /workspace (RW)
            .args([
                "-chardev",
                &format!("socket,id=char-workspace,path={}", workspace_sock.display()),
            ])
            .args([
                "-device",
                "vhost-user-fs-pci,chardev=char-workspace,tag=workspace",
            ]);

        if mount_runtime {
            qemu_cmd
                .args([
                    "-chardev",
                    &format!("socket,id=char-runtime,path={}", runtime_sock.display()),
                ])
                .args([
                    "-device",
                    "vhost-user-fs-pci,chardev=char-runtime,tag=runtime",
                ]);
        }

        // virtio-serial control channel for zero-network host<->guest RPC
        qemu_cmd
            .args(["-device", "virtio-serial-pci"])
            .args([
                "-chardev",
                &format!(
                    "socket,id=char-agent,path={},server=on,wait=off",
                    agent_sock.display()
                ),
            ])
            .args([
                "-device",
                "virtserialport,chardev=char-agent,name=org.nixharness.agent",
            ]);

        let net_cmdline = match cfg.network {
            NetworkMode::None => {
                qemu_cmd.args(["-net", "none"]);
                "none"
            }
            NetworkMode::Slirp => {
                qemu_cmd
                    .args(["-netdev", "user,id=net0"])
                    .args(["-device", "virtio-net-pci,netdev=net0"]);
                "slirp"
            }
            NetworkMode::Passt => {
                qemu_cmd
                    .args([
                        "-netdev",
                        &format!(
                            "stream,id=net0,server=off,addr.type=unix,addr.path={}",
                            passt_sock.display()
                        ),
                    ])
                    .args(["-device", "virtio-net-pci,netdev=net0"]);
                "dhcp"
            }
        };

        let console_dev = if cfg!(target_arch = "aarch64") {
            "ttyAMA0"
        } else {
            "ttyS0"
        };
        let mut append = format!(
            "console={console_dev} panic=1 quiet loglevel=3 nixharness.guest={guest_cmdline_path} nixharness.net={net_cmdline}"
        );
        if mount_runtime {
            append.push_str(" nixharness.runtime=1");
        }

        let qemu_stderr_log = std::fs::File::create(runtime_dir.path().join("qemu-stderr.log"))?;
        qemu_cmd
            .args(["-kernel", &manifest.kernel])
            .args(["-initrd", &manifest.initrd])
            .args(["-append", &append])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(qemu_stderr_log))
            .kill_on_drop(true);

        tracing::debug!(
            kernel = %manifest.kernel,
            guest_bin = %guest_cmdline_path,
            memory_mb = cfg.memory_mb,
            vcpus = cfg.vcpus,
            network = ?cfg.network,
            "booting KVM microVM"
        );

        let mut qemu_child = qemu_cmd.spawn().context("spawning qemu microVM")?;

        // 6. Connect to virtio-serial control socket and handshake with nix-harness-guest
        let boot_deadline = Instant::now() + Duration::from_secs(cfg.boot_timeout_secs.max(5));
        let (channel, guest_info) = match connect_and_handshake(
            &agent_sock,
            &mut qemu_child,
            boot_deadline,
        )
        .await
        {
            Ok(res) => res,
            Err(e) => {
                let console_tail = read_log_tail(&console_log, 40);
                let qemu_err = read_log_tail(&runtime_dir.path().join("qemu-stderr.log"), 30);
                let _ = qemu_child.kill().await;
                for h in &mut helpers {
                    let _ = h.kill().await;
                }
                return Err(anyhow!(
                    "MicroVM failed to boot/handshake: {e}\n--- qemu stderr ---\n{qemu_err}\n--- guest console ---\n{console_tail}"
                ));
            }
        };

        if !guest_info.nix_store_ro {
            let _ = qemu_child.kill().await;
            for h in &mut helpers {
                let _ = h.kill().await;
            }
            bail!("Security invariant violated: /nix/store is NOT mounted read-only inside microVM!");
        }

        let info = SandboxInfo {
            backend: "microvm".to_string(),
            isolation: format!(
                "Hardware {} microVM (virtiofs /nix/store RO + /workspace RW, virtio-serial RPC)",
                if kvm_available { "KVM" } else { "TCG" }
            ),
            kernel_release: guest_info.kernel_release,
            hostname: guest_info.hostname,
            nix_store_ro: guest_info.nix_store_ro,
            network: cfg.network.clone(),
            workspace_guest_path: guest_info.workspace,
        };

        Ok(Self {
            info,
            channel: Mutex::new(channel),
            next_id: AtomicU64::new(10),
            qemu: Mutex::new(Some(qemu_child)),
            helpers: Mutex::new(helpers),
            console_log,
            _runtime_dir: runtime_dir,
        })
    }

    pub fn info(&self) -> &SandboxInfo {
        &self.info
    }

    pub fn console_log_path(&self) -> &Path {
        &self.console_log
    }

    pub async fn exec(&self, opts: SandboxExecOptions) -> Result<ExecResult> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = HostMessage {
            id: req_id,
            op: HostOp::Exec(ExecRequest {
                command: opts.command,
                cwd: opts.cwd,
                env: opts.env,
                path_prepend: opts.path_prepend,
                timeout_ms: opts.timeout_ms,
                max_output_bytes: opts.max_output_bytes,
            }),
        };
        let encoded = encode_line(&msg)?;

        let mut chan = self.channel.lock().await;
        chan.writer
            .write_all(encoded.as_bytes())
            .await
            .context("writing exec request to microVM virtio-serial")?;
        chan.writer.flush().await?;

        // Host-side safety deadline slightly beyond the guest's own process-group timeout
        let host_deadline = Duration::from_millis(opts.timeout_ms.saturating_add(10_000));
        loop {
            let read_res = tokio::time::timeout(
                host_deadline,
                read_line_bounded(&mut chan.reader, MAX_GUEST_FRAME_BYTES),
            )
            .await;
            match read_res {
                Ok(Ok(None)) => {
                    bail!(
                        "microVM control channel closed unexpectedly. Console tail:\n{}",
                        read_log_tail(&self.console_log, 30)
                    );
                }
                Ok(Ok(Some(line))) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let resp: GuestMessage = decode_line(trimmed)
                        .with_context(|| format!("decoding guest response: {trimmed}"))?;
                    // Ignore unsolicited Ready banners
                    if resp.id == 0 && matches!(resp.response, GuestResponse::Ready(_)) {
                        continue;
                    }
                    if resp.id != req_id {
                        continue;
                    }
                    return match resp.response {
                        GuestResponse::ExecResult(res) => Ok(res),
                        GuestResponse::Error { message } => {
                            bail!("guest returned protocol error: {message}")
                        }
                        other => bail!("unexpected guest response for exec {req_id}: {other:?}"),
                    };
                }
                Ok(Err(e)) => return Err(e).context("reading exec response from microVM"),
                Err(_) => {
                    bail!(
                        "host timed out waiting for microVM exec response after {}ms",
                        host_deadline.as_millis()
                    );
                }
            }
        }
    }

    pub async fn shutdown(self) -> Result<()> {
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = HostMessage {
            id: req_id,
            op: HostOp::Shutdown,
        };
        if let Ok(encoded) = encode_line(&msg) {
            let mut chan = self.channel.lock().await;
            let _ = chan.writer.write_all(encoded.as_bytes()).await;
            let _ = chan.writer.flush().await;
            let mut line = String::new();
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                chan.reader.read_line(&mut line),
            )
            .await;
        }

        if let Some(mut qemu) = self.qemu.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), qemu.wait()).await;
            let _ = qemu.kill().await;
        }
        let mut helpers = self.helpers.lock().await;
        for h in helpers.iter_mut() {
            let _ = h.kill().await;
        }
        Ok(())
    }
}

async fn spawn_virtiofsd(
    virtiofsd_bin: &Path,
    socket_path: &Path,
    shared_dir: &Path,
    readonly: bool,
    log_path: &Path,
) -> Result<Child> {
    let log_file = std::fs::File::create(log_path)?;
    let err_file = log_file.try_clone()?;

    let mut cmd = Command::new(virtiofsd_bin);
    cmd.arg("--socket-path")
        .arg(socket_path)
        .arg("--shared-dir")
        .arg(shared_dir)
        .arg("--sandbox")
        .arg("none")
        .arg("--seccomp")
        .arg("kill")
        .arg("--cache")
        .arg("auto")
        .arg("--inode-file-handles=never");

    if readonly {
        cmd.arg("--readonly");
    }

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file))
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning virtiofsd for {}", shared_dir.display()))?;

    // Wait for socket to be created; if virtiofsd exits early, surface its log!
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if socket_path.exists() {
            return Ok(child);
        }
        if let Ok(Some(status)) = child.try_wait() {
            let log = read_log_tail(log_path, 30);
            bail!(
                "virtiofsd for {} exited early ({status}):\n{log}",
                shared_dir.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill().await;
            let log = read_log_tail(log_path, 30);
            bail!(
                "timed out waiting for virtiofsd socket {}:\n{log}",
                socket_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_socket(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            bail!("timed out waiting for socket {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn connect_and_handshake(
    agent_sock: &Path,
    qemu: &mut Child,
    deadline: Instant,
) -> Result<(AgentChannel, GuestInfo)> {
    // Wait until QEMU binds the agent socket and accepts our connection.
    let stream = loop {
        if let Ok(Some(status)) = qemu.try_wait() {
            bail!("QEMU exited during boot with status {status}");
        }
        match UnixStream::connect(agent_sock).await {
            Ok(s) => break s,
            Err(_) => {
                if Instant::now() >= deadline {
                    bail!("timed out connecting to QEMU virtio-serial socket");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Send periodic Ping until the guest daemon boots and responds with Ready or Pong.
    let mut ping_id: u64 = 1;
    loop {
        if let Ok(Some(status)) = qemu.try_wait() {
            bail!("QEMU exited before guest became ready (status {status})");
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for guest Ready/Pong handshake");
        }

        let ping = encode_line(&HostMessage {
            id: ping_id,
            op: HostOp::Ping,
        })?;
        ping_id += 1;
        let _ = write_half.write_all(ping.as_bytes()).await;
        let _ = write_half.flush().await;

        match tokio::time::timeout(
            Duration::from_millis(250),
            read_line_bounded(&mut reader, 64 * 1024),
        )
        .await
        {
            Ok(Ok(None)) => {
                bail!("virtio-serial EOF during boot handshake");
            }
            Ok(Ok(Some(line))) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(msg) = decode_line::<GuestMessage>(trimmed) {
                    match msg.response {
                        GuestResponse::Ready(info) | GuestResponse::Pong(info) => {
                            return Ok((
                                AgentChannel {
                                    reader,
                                    writer: write_half,
                                },
                                info,
                            ));
                        }
                        _ => {}
                    }
                }
            }
            Ok(Err(e)) => return Err(e).context("reading virtio-serial handshake"),
            Err(_) => {
                // Still booting kernel/initrd, retry ping
            }
        }
    }
}

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        bail!("guest frame exceeded maximum allowed size ({max_bytes} bytes)");
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn read_log_tail(path: &Path, lines: usize) -> String {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let all: Vec<&str> = content.lines().collect();
            let start = all.len().saturating_sub(lines);
            all[start..].join("\n")
        }
        Err(_) => "<no log output>".to_string(),
    }
}
