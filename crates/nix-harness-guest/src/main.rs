use nix_harness_protocol::{
    decode_line, encode_line, ExecRequest, ExecResult, GuestInfo, GuestMessage, GuestResponse,
    HostMessage, HostOp,
};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Args {
    port: Option<PathBuf>,
    stdio: bool,
    workspace: PathBuf,
}

fn parse_args() -> Args {
    let mut port = None;
    let mut stdio = false;
    let mut workspace = PathBuf::from("/workspace");
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => {
                if let Some(p) = it.next() {
                    port = Some(PathBuf::from(p));
                }
            }
            "--stdio" => stdio = true,
            "--workspace" => {
                if let Some(w) = it.next() {
                    workspace = PathBuf::from(w);
                }
            }
            _ => {}
        }
    }
    Args {
        port,
        stdio,
        workspace,
    }
}

fn collect_guest_info(workspace: &Path) -> GuestInfo {
    let kernel_release = fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_else(|_| "nix-harness-guest".to_string())
        .trim()
        .to_string();
    let uid = unsafe { libc::geteuid() };
    let nix_store_ro = check_nix_store_readonly();

    GuestInfo {
        kernel_release,
        hostname,
        uid,
        workspace: workspace.display().to_string(),
        nix_store_ro,
    }
}

fn check_nix_store_readonly() -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return false;
    };
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let _src = parts.next();
        let Some(target) = parts.next() else {
            continue;
        };
        let _fstype = parts.next();
        let Some(opts) = parts.next() else {
            continue;
        };
        if target == "/nix/store" {
            return opts.split(',').any(|o| o == "ro");
        }
    }
    false
}

fn read_capped<R: Read>(mut reader: R, max_bytes: usize) -> (String, bool) {
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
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
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

fn execute_command(req: &ExecRequest, default_workspace: &Path) -> ExecResult {
    let started = Instant::now();
    let cwd = req
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_workspace.to_path_buf());

    let effective_cwd = if cwd.exists() {
        cwd
    } else {
        default_workspace.to_path_buf()
    };

    let base_path = env::var("PATH").unwrap_or_else(|_| "/bin:/sbin".to_string());
    let mut path_parts: Vec<String> = req
        .path_prepend
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    if let Some(env_path) = req.env.get("PATH") {
        if !env_path.is_empty() {
            path_parts.push(env_path.clone());
        }
    }
    path_parts.push(base_path);
    let merged_path = path_parts.join(":");

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&req.command)
        .current_dir(&effective_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in &req.env {
        if k != "PATH" {
            cmd.env(k, v);
        }
    }
    cmd.env("PATH", merged_path);

    // Place child in its own process group so timeouts cleanly kill the entire tree.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ExecResult {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("failed to spawn shell command: {e}"),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
                truncated: false,
            };
        }
    };

    let child_pid = child.id() as libc::pid_t;
    let max_bytes = req.max_output_bytes.max(1024);
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");

    let out_thread = thread::spawn(move || read_capped(stdout_pipe, max_bytes));
    let err_thread = thread::spawn(move || read_capped(stderr_pipe, max_bytes));

    let timeout = Duration::from_millis(req.timeout_ms.max(100));
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    unsafe {
                        let _ = libc::killpg(child_pid, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };

    let (stdout, out_trunc) = out_thread.join().unwrap_or_default();
    let (stderr, err_trunc) = err_thread.join().unwrap_or_default();

    let exit_code = if timed_out {
        124
    } else if let Some(status) = exit_status {
        status
            .code()
            .unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1))
    } else {
        1
    };

    ExecResult {
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        timed_out,
        truncated: out_trunc || err_trunc,
    }
}

fn serve_loop<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    workspace: &Path,
    retry_on_eof: bool,
) -> io::Result<()> {
    // Best-effort Ready announcement (host may connect before or after boot completes).
    let ready = GuestMessage {
        id: 0,
        response: GuestResponse::Ready(collect_guest_info(workspace)),
    };
    if let Ok(line) = encode_line(&ready) {
        let _ = writer.write_all(line.as_bytes());
        let _ = writer.flush();
    }

    let mut line_buf = String::new();
    loop {
        line_buf.clear();
        match reader.read_line(&mut line_buf) {
            Ok(0) => {
                if retry_on_eof {
                    // On virtio-serial devices, read returns EOF until host connects to the socket.
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                break;
            }
            Ok(_) => {
                let trimmed = line_buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let reply = match decode_line::<HostMessage>(trimmed) {
                    Ok(msg) => match msg.op {
                        HostOp::Ping => GuestMessage {
                            id: msg.id,
                            response: GuestResponse::Pong(collect_guest_info(workspace)),
                        },
                        HostOp::Exec(req) => {
                            let res = execute_command(&req, workspace);
                            GuestMessage {
                                id: msg.id,
                                response: GuestResponse::ExecResult(res),
                            }
                        }
                        HostOp::Shutdown => {
                            let ack = GuestMessage {
                                id: msg.id,
                                response: GuestResponse::ShuttingDown,
                            };
                            if let Ok(out) = encode_line(&ack) {
                                let _ = writer.write_all(out.as_bytes());
                                let _ = writer.flush();
                            }
                            break;
                        }
                    },
                    Err(e) => GuestMessage {
                        id: 0,
                        response: GuestResponse::Error {
                            message: format!("invalid host message: {e}"),
                        },
                    },
                };

                if let Ok(out) = encode_line(&reply) {
                    writer.write_all(out.as_bytes())?;
                    writer.flush()?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if retry_on_eof && e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => {
                if retry_on_eof {
                    eprintln!("[nix-harness-guest] port read error (retrying): {e}");
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(e);
            }
        }
    }
    Ok(())
}

fn main() {
    let args = parse_args();
    let res = if args.stdio {
        let stdin = io::stdin();
        let stdout = io::stdout();
        serve_loop(stdin.lock(), stdout.lock(), &args.workspace, false)
    } else {
        let port_path = args.port.unwrap_or_else(|| PathBuf::from("/dev/vport0p1"));
        let file = match OpenOptions::new().read(true).write(true).open(&port_path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "[nix-harness-guest] failed to open control port {}: {e}",
                    port_path.display()
                );
                std::process::exit(1);
            }
        };
        let writer = match file.try_clone() {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[nix-harness-guest] failed to clone control port fd: {e}");
                std::process::exit(1);
            }
        };
        serve_loop(BufReader::new(file), writer, &args.workspace, true)
    };

    if let Err(e) = res {
        eprintln!("[nix-harness-guest] fatal error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Cursor;

    #[test]
    fn guest_executes_command_and_enforces_timeout() {
        let req = ExecRequest {
            command: "printf 'hi-from-guest'; echo err-line >&2".to_string(),
            cwd: None,
            env: BTreeMap::new(),
            path_prepend: vec![],
            timeout_ms: 5_000,
            max_output_bytes: 4096,
        };
        let res = execute_command(&req, Path::new("/tmp"));
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "hi-from-guest");
        assert!(res.stderr.contains("err-line"));
        assert!(!res.timed_out);
        assert!(!res.truncated);

        // Verify timeout kills lingering child process group
        let slow = ExecRequest {
            command: "sleep 10".to_string(),
            cwd: None,
            env: BTreeMap::new(),
            path_prepend: vec![],
            timeout_ms: 200,
            max_output_bytes: 4096,
        };
        let slow_res = execute_command(&slow, Path::new("/tmp"));
        assert!(slow_res.timed_out);
        assert_eq!(slow_res.exit_code, 124);
    }

    #[test]
    fn serve_loop_handles_ping_exec_shutdown() {
        let input = format!(
            "{}{}{}",
            encode_line(&HostMessage {
                id: 1,
                op: HostOp::Ping,
            })
            .unwrap(),
            encode_line(&HostMessage {
                id: 2,
                op: HostOp::Exec(ExecRequest {
                    command: "echo ok".to_string(),
                    cwd: None,
                    env: BTreeMap::new(),
                    path_prepend: vec![],
                    timeout_ms: 5_000,
                    max_output_bytes: 1024,
                }),
            })
            .unwrap(),
            encode_line(&HostMessage {
                id: 3,
                op: HostOp::Shutdown,
            })
            .unwrap(),
        );

        let mut output = Vec::new();
        serve_loop(Cursor::new(input), &mut output, Path::new("/tmp"), false).unwrap();
        let text = String::from_utf8(output).unwrap();
        let msgs: Vec<GuestMessage> = text
            .lines()
            .map(|l| decode_line::<GuestMessage>(l).unwrap())
            .collect();

        assert_eq!(msgs.len(), 4); // Ready, Pong, ExecResult, ShuttingDown
        assert!(matches!(msgs[0].response, GuestResponse::Ready(_)));
        assert!(matches!(msgs[1].response, GuestResponse::Pong(_)));
        match &msgs[2].response {
            GuestResponse::ExecResult(r) => {
                assert_eq!(r.exit_code, 0);
                assert_eq!(r.stdout.trim(), "ok");
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(matches!(msgs[3].response, GuestResponse::ShuttingDown));
    }
}
