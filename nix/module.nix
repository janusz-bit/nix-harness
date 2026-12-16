{ self }:

{ config, lib, pkgs, ... }:

let
  cfg = config.programs.nix-harness;
  pkgSet = self.packages.${pkgs.stdenv.hostPlatform.system};
  tomlFormat = pkgs.formats.toml { };

  configFile = tomlFormat.generate "nix-harness.toml" {
    provider = {
      kind = cfg.defaultProvider;
      model = cfg.defaultModel;
    } // lib.optionalAttrs (cfg.baseUrl != null) {
      base_url = cfg.baseUrl;
    };
    sandbox = {
      backend = cfg.defaultBackend;
      memory_mb = cfg.microvm.memoryMb;
      vcpus = cfg.microvm.vcpus;
      network = cfg.microvm.network;
      microvm_image = "${pkgSet.microvm-image}";
      container_toplevel = "${pkgSet.nixos-container}";
    };
    nix = {
      nixpkgs_ref = cfg.nixPolicy.nixpkgsRef;
      max_local_builds = cfg.nixPolicy.maxLocalBuilds;
      allowed_packages = cfg.nixPolicy.allowedPackages;
      blocked_packages = cfg.nixPolicy.blockedPackages;
      auto_load_flake_devshell = cfg.nixPolicy.autoLoadFlakeDevShell;
      allow_host_flake_check = cfg.nixPolicy.allowHostFlakeCheck;
    };
    agent = {
      max_turns = cfg.agent.maxTurns;
      command_timeout_secs = cfg.agent.commandTimeoutSecs;
      require_verify_before_finish = cfg.agent.requireVerifyBeforeFinish;
    };
  };
in
{
  options.programs.nix-harness = {
    enable = lib.mkEnableOption "nix-harness, a Nix-native AI agent harness with MicroVM and NixOS container isolation";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgSet.default;
      description = "The nix-harness package to install.";
    };

    defaultBackend = lib.mkOption {
      type = lib.types.enum [ "auto" "microvm" "nixos-container" "bwrap" ];
      default = "auto";
      description = "Default isolation backend for agent command execution.";
    };

    defaultProvider = lib.mkOption {
      type = lib.types.enum [ "openai" "anthropic" "gemini" ];
      default = "openai";
      description = "Default LLM API provider.";
    };

    defaultModel = lib.mkOption {
      type = lib.types.str;
      default = "gpt-4.1";
      description = "Default model name for the selected provider.";
    };

    baseUrl = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional custom API base URL (for example http://127.0.0.1:11434/v1 for Ollama).";
    };

    microvm = {
      memoryMb = lib.mkOption {
        type = lib.types.ints.positive;
        default = 1024;
        description = "RAM allocated to the KVM microVM in MiB.";
      };
      vcpus = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2;
        description = "vCPU count for the KVM microVM.";
      };
      network = lib.mkOption {
        type = lib.types.enum [ "none" "slirp" "passt" ];
        default = "none";
        description = "Guest networking mode (air-gapped 'none' by default).";
      };
    };

    nixPolicy = {
      nixpkgsRef = lib.mkOption {
        type = lib.types.str;
        default = "nixpkgs";
        description = "Flake reference used for on-demand package provisioning.";
      };
      maxLocalBuilds = lib.mkOption {
        type = lib.types.ints.unsigned;
        default = 0;
        description = "Maximum derivations allowed to build locally when binary cache misses (0 = binary cache only).";
      };
      allowedPackages = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Optional allowlist of nixpkgs attributes (empty = allow any non-blocked attribute).";
      };
      blockedPackages = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ "sudo" "su" "doas" ];
        description = "Denylist of nixpkgs attributes the agent cannot provision.";
      };
      autoLoadFlakeDevShell = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Automatically load the workspace flake.nix devShell environment into the guest.";
      };
      allowHostFlakeCheck = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Allow the agent to run `nix flake check` on the host against /workspace/flake.nix.";
      };
    };

    agent = {
      maxTurns = lib.mkOption {
        type = lib.types.ints.positive;
        default = 24;
        description = "Maximum LLM reasoning turns per run.";
      };
      commandTimeoutSecs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 120;
        description = "Default per-command execution timeout in seconds.";
      };
      requireVerifyBeforeFinish = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Require configured verification command to pass before the agent can finish.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    environment.etc."nix-harness/config.toml".source = configFile;
  };
}
