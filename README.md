# nix-harness

A **Nix-native AI agent harness** written in **Rust**, featuring hardware **KVM microVM** and declarative **NixOS container** isolation, **on-demand host-side Nix store provisioning** (with zero VM reboots and binary-cache cost guards), automatic **`flake.nix` devShell injection**, and native **multi-provider LLM** support (**OpenAI-compatible / Ollama / OpenRouter**, **Anthropic Messages**, and **Google Gemini**).

## Architecture

```
Host (Trusted Control Plane)                    Isolated Guest (MicroVM / NixOS Container / bwrap)
─────────────────────────────────────────────   ──────────────────────────────────────────────────
┌───────────────────────────────────────────┐
│ nix-harness (Rust CLI + Agent Loop)       │
│  • Multi-provider LLM client              │
│    (OpenAI / Anthropic / Gemini)          │
│    API keys stay strictly on host!        │
│  • Policy gate (path confinement,         │
│    package allow/deny, dry-run build cap, │
│    secret env scrubbing)                  │
│  • NixRuntime:                            │
│    - auto `nix print-dev-env` devShell    │
│    - on-demand `nix_provision`            │
│    - `nix_eval` / `nix_verify`            │
│  • JSONL transcript + store provenance    │
└──────────────┬───────────────┬────────────┘
               │ virtio-serial │ virtiofsd
               │ JSON-RPC      │  • /nix/store (RO)
               │ (air-gapped!) │  • /workspace (RW)
               ▼               ▼
        ┌───────────────────────────────────┐
        │ KVM MicroVM (nix/microvm.nix)     │
        │  • Stock NixOS Linux kernel       │
        │  • Minimal static busybox initrd  │
        │  • nix-harness-guest Rust daemon  │
        │  • Process-group timeout & caps   │
        │  • Zero host secrets / -net none  │
        └───────────────────────────────────┘
```

### Why Nix-Native?

1. **Instant Zero-Reboot Tool Provisioning:** When the agent needs a missing binary (`jq`, `ripgrep`, `python3`, `rustc`, …), it calls `nix_provision`. The **host** checks policy and runs `nix build --dry-run` (refusing unexpected local compilations when `max_local_builds = 0`), then realizes the package into `/nix/store`. Because `/nix/store` is shared read-only into the guest via `virtiofs`, the binary is immediately runnable inside the running microVM without rebuilding images or rebooting!
2. **Automatic Project `flake.nix` DevShell Injection:** If `/workspace/flake.nix` exists, the host evaluates `nix print-dev-env --json` and injects the `/nix/store/.../bin` `PATH` and safe compiler variables (`CC`, `PKG_CONFIG_PATH`, `NIX_CFLAGS_COMPILE`, …) into the sandbox while scrubbing any host secrets.
3. **Full Isolation Backends:**
   - **`microvm`** (default when `/dev/kvm` is accessible): Unprivileged hardware KVM microVM built declaratively by [nix/microvm.nix](nix/microvm.nix) (`qemu-system-x86_64` + `virtiofsd` + `nix-harness-guest` over `virtio-serial` JSON-RPC, air-gapped `-net none` by default, optional `slirp` or `passt` networking).
   - **`nixos-container`**: Declarative NixOS container system built by [nix/container.nix](nix/container.nix) (`lib.nixosSystem` with `boot.isContainer = true`), launched via `systemd-nspawn` (`--bind-ro=/nix/store`, `--bind=<workspace>:/workspace`, `--private-network`).
   - **`bwrap`**: Rootless Linux namespace isolation (`bubblewrap` with `--unshare-all --clearenv --ro-bind /nix/store /nix/store`) for CI or non-KVM hosts.
4. **Native Multi-Provider LLM Engine:**
   - **OpenAI-compatible** (`--provider openai`): OpenAI, local Ollama (`http://127.0.0.1:11434/v1`), OpenRouter, vLLM, llama.cpp.
   - **Anthropic Messages API** (`--provider anthropic`): Native `x-api-key`, `tool_use` / `tool_result` blocks.
   - **Google Gemini API** (`--provider gemini`): Native `x-goog-api-key`, `functionDeclarations` / `functionCall` / `functionResponse` with automatic schema sanitization.
5. **Reproducible Verification Gate & Provenance:**
   - Optional `--verify-cmd` + `--require-verify` forces tests or `nix flake check` to pass inside the sandbox before the agent can finish, feeding failures back into the reasoning loop.
   - Every session writes a JSONL transcript under `.nix-harness/sessions/` recording exact realized `/nix/store` paths, every tool call, and token usage.

## Quickstart

Run directly via Nix flakes from anywhere (no installation required):

```bash
nix run github:janusz-bit/nix-harness -- sandbox doctor
```

### Works on Any Linux Distribution (Ubuntu, Debian, Fedora, Arch, NixOS)

NixOS is **not** required on the host — only the standalone **Nix** package manager (with `flakes` and `nix-command` enabled). All runtime tools (`qemu_kvm`, `virtiofsd`, `bubblewrap`, `passt`, kernel, initrd, base GNU utilities, CA certificates, and the declarative NixOS container toplevel) are supplied hermetically from `/nix/store` via `flake.nix`.

- For `microvm` (default): ensure your user has access to `/dev/kvm` (`sudo usermod -aG kvm "$USER"`).
- For `bwrap` (rootless fallback without KVM): works on any Linux distro with unprivileged user namespaces enabled (note: Ubuntu 24.04+ AppArmor may restrict unprivileged userns; KVM `microvm` does not require userns).
- For `nixos-container`: requires `systemd-nspawn` on the host (e.g. `systemd-container`) and `sudo`.

### Enter the Nix DevShell

```bash
nix develop
```

### Build Everything with Nix

```bash
# Build the wrapped nix-harness host binary (with microVM image, guest binary, QEMU, virtiofsd, bwrap, passt)
nix build .#default

# Build standalone reproducible microVM image (kernel + initrd + manifest.json)
nix build .#microvm-image -o result-microvm

# Build declarative NixOS container system toplevel
nix build .#nixos-container -o result-container

# Run all Nix flake checks (builds, unit tests, NixOS module evaluation)
nix flake check
```

### Check Host Readiness

```bash
nix-harness sandbox doctor
```

### Run Commands Directly in the Isolated MicroVM

```bash
# Air-gapped KVM microVM with on-demand jq provisioned from nixpkgs
nix-harness exec --backend microvm --pkg jq --info -- \
  'uname -a && jq -n "{nix_isolated: true}"'
```

### Run the AI Agent

```bash
# With local Ollama (OpenAI-compatible)
nix-harness run \
  --provider openai \
  --base-url http://127.0.0.1:11434/v1 \
  --model mimo-v2.6:latest \
  --backend microvm \
  --verify-cmd "cargo test" \
  --require-verify \
  -v \
  "Inspect the project and add unit tests for parser edge cases."

# With Anthropic Claude
ANTHROPIC_API_KEY=... nix-harness run \
  --provider anthropic \
  --model claude-sonnet-4-20250514 \
  --backend microvm \
  "Fix the failing check in flake.nix"

# With Google Gemini
GEMINI_API_KEY=... nix-harness run \
  --provider gemini \
  --model gemini-2.5-pro \
  --backend microvm \
  "Refactor the CLI error handling"

# Interactive REPL sharing one persistent MicroVM session
nix-harness repl --provider openai --base-url http://127.0.0.1:11434/v1 --model mimo-v2.6:latest
```

### NixOS Module Integration

Add `nix-harness` to your NixOS flake inputs and enable `programs.nix-harness`:

```nix
{
  inputs.nix-harness.url = "github:janusz-bit/nix-harness";

  outputs = { nixpkgs, nix-harness, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        nix-harness.nixosModules.default
        {
          programs.nix-harness = {
            enable = true;
            defaultBackend = "microvm";
            defaultProvider = "openai";
            defaultModel = "mimo-v2.6:latest";
            baseUrl = "http://127.0.0.1:11434/v1";
            microvm = {
              memoryMb = 1024;
              vcpus = 2;
              network = "none";
            };
            nixPolicy = {
              maxLocalBuilds = 0;
              blockedPackages = [ "sudo" "su" "doas" ];
              autoLoadFlakeDevShell = true;
            };
          };
        }
      ];
    };
  };
}
```
