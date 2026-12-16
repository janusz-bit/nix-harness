use anyhow::{bail, Result};
use clap::Parser;
use nix_harness::agent::AgentSession;
use nix_harness::cli::{
    Cli, Commands, CommonProviderArgs, CommonRuntimeArgs, NixCommands, SandboxCommands,
    SessionCommands,
};
use nix_harness::config::HarnessConfig;
use nix_harness::nix::NixRuntime;
use nix_harness::sandbox::{diagnose_host, ActiveSandbox, SandboxExecOptions};
use nix_harness::session::{list_sessions, load_session};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

fn apply_runtime_overrides(cfg: &mut HarnessConfig, rt: &CommonRuntimeArgs) {
    if let Some(ref b) = rt.backend {
        cfg.sandbox.backend = b.clone();
    }
    if let Some(ref n) = rt.network {
        cfg.sandbox.network = n.clone();
    }
    if let Some(m) = rt.memory_mb {
        cfg.sandbox.memory_mb = m;
    }
    if let Some(v) = rt.vcpus {
        cfg.sandbox.vcpus = v;
    }
    if rt.no_devshell {
        cfg.nix.auto_load_flake_devshell = false;
    }
    for pkg in &rt.packages {
        if !pkg.trim().is_empty() && !cfg.nix.initial_packages.contains(pkg) {
            cfg.nix.initial_packages.push(pkg.trim().to_string());
        }
    }
}

fn apply_provider_overrides(cfg: &mut HarnessConfig, llm: &CommonProviderArgs) {
    if let Some(ref p) = llm.provider {
        cfg.provider.kind = p.clone();
    }
    if let Some(ref m) = llm.model {
        cfg.provider.model = m.clone();
    }
    if let Some(ref u) = llm.base_url {
        cfg.provider.base_url = Some(u.clone());
    }
    if let Some(ref k) = llm.api_key_env {
        cfg.provider.api_key_env = Some(k.clone());
    }
    if let Some(t) = llm.max_turns {
        cfg.agent.max_turns = t;
    }
    if let Some(ref v) = llm.verify_cmd {
        cfg.agent.verify_cmd = Some(v.clone());
    }
    if llm.require_verify {
        cfg.agent.require_verify_before_finish = true;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let filter = if cli.verbose {
        EnvFilter::new("nix_harness=debug,info")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nix_harness=warn"))
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .init();

    let workspace = std::fs::canonicalize(&cli.workspace).unwrap_or_else(|_| cli.workspace.clone());
    let mut cfg = HarnessConfig::load(&workspace, cli.config.as_deref())?;

    match cli.command {
        Commands::Run(args) => {
            apply_runtime_overrides(&mut cfg, &args.runtime);
            apply_provider_overrides(&mut cfg, &args.llm);

            let mut session = AgentSession::start(&workspace, cfg).await?;
            let summary = session.run_prompt(&args.prompt, cli.verbose).await?;
            session.shutdown().await?;

            if args.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("{}", summary.final_response);
                eprintln!(
                    "\n[nix-harness] backend={} turns={} tokens={}/{} session={}",
                    summary.backend,
                    summary.turns,
                    summary.total_input_tokens,
                    summary.total_output_tokens,
                    summary.transcript_path
                );
            }
        }

        Commands::Repl(args) => {
            apply_runtime_overrides(&mut cfg, &args.runtime);
            apply_provider_overrides(&mut cfg, &args.llm);

            let mut session = AgentSession::start(&workspace, cfg).await?;
            let info = session.sandbox().info().clone();
            eprintln!(
                "nix-harness REPL ready — backend={} kernel={} nix_store_ro={} network={:?}",
                info.backend, info.kernel_release, info.nix_store_ro, info.network
            );
            eprintln!("Commands: /env, /provision <pkg...>, /exec <cmd>, /quit");

            let stdin = io::stdin();
            let mut stdout = io::stdout();
            for line_res in stdin.lock().lines() {
                print!("\nnix-harness> ");
                let _ = stdout.flush();
                let line = line_res?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "/quit" || trimmed == "/exit" {
                    break;
                }
                if trimmed == "/env" {
                    let st = session.nix().snapshot_state().await;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "sandbox": session.sandbox().info(),
                            "devshell": st.devshell,
                            "provisioned": st.provisioned,
                        }))?
                    );
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("/provision ") {
                    let pkgs: Vec<String> = rest.split_whitespace().map(ToString::to_string).collect();
                    match session.nix().provision(&pkgs).await {
                        Ok(p) => println!("{}", serde_json::to_string_pretty(&p)?),
                        Err(e) => eprintln!("error: {e:#}"),
                    }
                    continue;
                }
                if let Some(cmd) = trimmed.strip_prefix("/exec ") {
                    let (path_prepend, guest_env) = session.nix().snapshot_env().await;
                    let res = session
                        .sandbox()
                        .exec(SandboxExecOptions {
                            command: cmd.to_string(),
                            cwd: Some("/workspace".to_string()),
                            env: guest_env,
                            path_prepend,
                            timeout_ms: 120_000,
                            max_output_bytes: 64 * 1024,
                        })
                        .await?;
                    print!("{}", res.stdout);
                    eprint!("{}", res.stderr);
                    eprintln!("[exit {} in {}ms]", res.exit_code, res.duration_ms);
                    continue;
                }

                match session.run_prompt(trimmed, cli.verbose).await {
                    Ok(summary) => {
                        println!("\n{}", summary.final_response);
                    }
                    Err(e) => eprintln!("turn error: {e:#}"),
                }
            }
            session.shutdown().await?;
        }

        Commands::Exec(args) => {
            apply_runtime_overrides(&mut cfg, &args.runtime);

            let nix = NixRuntime::new(cfg.nix.clone());
            let _ = nix.try_load_devshell(&workspace).await?;
            if !cfg.nix.initial_packages.is_empty() {
                nix.provision(&cfg.nix.initial_packages).await?;
            }

            let sandbox = ActiveSandbox::start(&workspace, &cfg.sandbox).await?;
            if args.info || cli.verbose {
                eprintln!(
                    "[nix-harness exec] backend={} kernel={} nix_store_ro={} network={:?}",
                    sandbox.info().backend,
                    sandbox.info().kernel_release,
                    sandbox.info().nix_store_ro,
                    sandbox.info().network
                );
            }

            let command_str = if args.command.len() == 1 {
                args.command[0].clone()
            } else {
                args.command
                    .iter()
                    .map(|a| shell_escape(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            };

            let (path_prepend, guest_env) = nix.snapshot_env().await;
            let res = sandbox
                .exec(SandboxExecOptions {
                    command: command_str,
                    cwd: Some("/workspace".to_string()),
                    env: guest_env,
                    path_prepend,
                    timeout_ms: args.timeout_secs * 1000,
                    max_output_bytes: cfg.agent.max_output_bytes,
                })
                .await?;

            print!("{}", res.stdout);
            eprint!("{}", res.stderr);
            sandbox.shutdown().await?;
            if res.exit_code != 0 {
                std::process::exit(res.exit_code);
            }
        }

        Commands::Sandbox { action } => match action {
            SandboxCommands::Doctor { json } => {
                let report = diagnose_host(&cfg.sandbox);
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("nix-harness sandbox doctor");
                    println!("--------------------------");
                    println!(
                        "  KVM MicroVM       : {} (kvm={}, qemu={}, virtiofsd={}, image={}, guest={})",
                        if report.microvm_ready { "READY" } else { "NOT READY" },
                        report.kvm_accessible,
                        report.qemu_path.as_deref().unwrap_or("missing"),
                        report.virtiofsd_path.as_deref().unwrap_or("missing"),
                        report.microvm_image.as_deref().unwrap_or("missing"),
                        report.guest_bin.as_deref().unwrap_or("missing"),
                    );
                    println!(
                        "  NixOS Container   : {} (root={}, nspawn={}, nixos-container={}, toplevel={})",
                        if report.nixos_container_ready { "READY" } else { "NEEDS ROOT / TOOLS" },
                        report.is_root,
                        report.systemd_nspawn_path.as_deref().unwrap_or("missing"),
                        report.nixos_container_path.as_deref().unwrap_or("missing"),
                        report.container_toplevel.as_deref().unwrap_or("none"),
                    );
                    println!(
                        "  Bubblewrap (bwrap): {} (bwrap={}, nix_store_runtime={})",
                        if report.bwrap_ready { "READY" } else { "NOT READY" },
                        report.bwrap_path.as_deref().unwrap_or("missing"),
                        report.nix_base_runtime_ready,
                    );
                    println!(
                        "  Optional network  : passt={}, vhost-vsock={}",
                        report.passt_path.as_deref().unwrap_or("missing"),
                        report.vhost_vsock_accessible,
                    );
                }
            }
        },

        Commands::Nix { action } => match action {
            NixCommands::Provision { packages } => {
                let nix = NixRuntime::new(cfg.nix);
                let res = nix.provision(&packages).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            }
            NixCommands::Devshell => {
                let nix = NixRuntime::new(cfg.nix);
                match nix.try_load_devshell(&workspace).await? {
                    Some(ds) => println!("{}", serde_json::to_string_pretty(&ds)?),
                    None => println!("No flake.nix devShell found in {}", workspace.display()),
                }
            }
        },

        Commands::Session { action } => {
            let sessions_dir = if cfg.agent.sessions_dir.is_absolute() {
                cfg.agent.sessions_dir.clone()
            } else {
                workspace.join(&cfg.agent.sessions_dir)
            };
            match action {
                SessionCommands::List => {
                    let list = list_sessions(&sessions_dir)?;
                    if list.is_empty() {
                        println!("No sessions recorded in {}", sessions_dir.display());
                    } else {
                        for p in list {
                            println!("{}", p.display());
                        }
                    }
                }
                SessionCommands::Inspect { target } => {
                    let path = if PathBuf::from(&target).is_file() {
                        PathBuf::from(&target)
                    } else {
                        sessions_dir.join(format!("{target}.jsonl"))
                    };
                    let events = load_session(&path)?;
                    println!("{}", serde_json::to_string_pretty(&events)?);
                }
            }
        }

        Commands::Init { force } => {
            let target = workspace.join("nix-harness.toml");
            if target.exists() && !force {
                bail!(
                    "{} already exists (pass --force to overwrite)",
                    target.display()
                );
            }
            std::fs::write(&target, HarnessConfig::example_toml())?;
            println!("Wrote {}", target.display());
        }
    }

    Ok(())
}

fn shell_escape(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '+'))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}
