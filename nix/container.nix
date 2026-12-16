{ nixpkgs, system, guestPackage ? null }:

let
  nixos = nixpkgs.lib.nixosSystem {
    inherit system;
    modules = [
      ({ pkgs, lib, ... }: {
        boot.isContainer = true;
        system.stateVersion = "25.11";

        networking = {
          hostName = "nix-harness-container";
          useDHCP = false;
          firewall.enable = false;
        };

        # Minimal, fast-starting NixOS container runtime
        documentation.enable = false;
        documentation.nixos.enable = false;
        services.journald.settings.Journal.Storage = "volatile";

        users.users.agent = {
          isNormalUser = true;
          uid = 1000;
          home = "/home/agent";
          createHome = true;
          shell = pkgs.bashInteractive;
        };

        environment.systemPackages = with pkgs; [
          bashInteractive
          coreutils
          findutils
          gnugrep
          gnused
          diffutils
          gawk
          gnutar
          gzip
          git
          which
          cacert
        ] ++ lib.optional (guestPackage != null) guestPackage;

        systemd.tmpfiles.rules = [
          "d /workspace 0755 agent users -"
          "d /home/agent 0755 agent users -"
        ];

        nix.settings.experimental-features = [ "nix-command" "flakes" ];
      })
    ];
  };
in
nixos.config.system.build.toplevel
