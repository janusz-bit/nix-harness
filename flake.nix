{
  description = "nix-harness: Nix-native AI agent harness in Rust with KVM microVM and NixOS container isolation";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      supportedSystems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };

          workspaceSrc = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let
                base = baseNameOf (toString path);
              in
              base != "target" && base != ".nix-harness" && base != ".git" && base != "result";
          };

          # Build the lightweight guest daemon binary
          guest = pkgs.rustPlatform.buildRustPackage {
            pname = "nix-harness-guest";
            version = "0.1.0";
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "-p" "nix-harness-guest" ];
            cargoTestFlags = [ "-p" "nix-harness-protocol" "-p" "nix-harness-guest" ];
          };

          # Build the reproducible Linux kernel + minimal busybox/virtiofs initrd microVM image
          microvm-image = import ./nix/microvm.nix {
            inherit pkgs;
            guestPackage = guest;
          };

          # Build the declarative NixOS container system toplevel
          nixos-container = import ./nix/container.nix {
            inherit nixpkgs system;
            guestPackage = guest;
          };

          # Build the host AI agent harness binary and wrap it with runtime paths
          nix-harness-unwrapped = pkgs.rustPlatform.buildRustPackage {
            pname = "nix-harness";
            version = "0.1.0";
            src = workspaceSrc;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "-p" "nix-harness" ];
            cargoTestFlags = [ "-p" "nix-harness-protocol" "-p" "nix-harness" "--lib" ];
          };

          nix-harness = pkgs.symlinkJoin {
            name = "nix-harness-0.1.0";
            paths = [ nix-harness-unwrapped guest ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram "$out/bin/nix-harness" \
                --prefix PATH : ${pkgs.lib.makeBinPath [
                  pkgs.qemu_kvm
                  pkgs.virtiofsd
                  pkgs.bubblewrap
                  pkgs.passt
                  pkgs.git
                ]} \
                --set-default NIX_HARNESS_MICROVM_IMAGE "${microvm-image}" \
                --set-default NIX_HARNESS_GUEST_BIN "${guest}/bin/nix-harness-guest" \
                --set-default NIX_HARNESS_CONTAINER_TOPLEVEL "${nixos-container}" \
                --set-default NIX_HARNESS_BASE_PATH "${microvm-image.basePath}" \
                --set-default NIX_HARNESS_BASH_BIN "${microvm-image.bashBin}" \
                --set-default NIX_HARNESS_ENV_BIN "${microvm-image.envBin}" \
                --set-default NIX_HARNESS_CA_BUNDLE "${microvm-image.caBundle}"
            '';
          };
        in
        {
          default = nix-harness;
          inherit nix-harness guest microvm-image nixos-container;
        }
      );

      devShells = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          devMicrovmImage = import ./nix/microvm.nix {
            inherit pkgs;
            guestPackage = null;
          };
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.pkg-config
              pkgs.qemu_kvm
              pkgs.virtiofsd
              pkgs.bubblewrap
              pkgs.passt
              pkgs.git
              pkgs.jq
            ];

            NIX_HARNESS_MICROVM_IMAGE = "${devMicrovmImage}";
            NIX_HARNESS_BASE_PATH = "${devMicrovmImage.basePath}";
            NIX_HARNESS_BASH_BIN = "${devMicrovmImage.bashBin}";
            NIX_HARNESS_ENV_BIN = "${devMicrovmImage.envBin}";
            NIX_HARNESS_CA_BUNDLE = "${devMicrovmImage.caBundle}";

            shellHook = ''
              echo "nix-harness devShell ready"
              echo "  microVM image: $NIX_HARNESS_MICROVM_IMAGE"
              echo "  rustc: $(rustc --version)"
            '';
          };
        }
      );

      nixosModules.default = import ./nix/module.nix { inherit self; };

      checks = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          pkgsOut = self.packages.${system};
        in
        {
          inherit (pkgsOut) guest microvm-image;
          nix-harness-build = pkgsOut.default;
          nixos-module-eval =
            let
              eval = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "nodev";
                      fsType = "ext4";
                    };
                    system.stateVersion = "25.11";
                    programs.nix-harness = {
                      enable = true;
                      defaultBackend = "microvm";
                      defaultProvider = "openai";
                      defaultModel = "mimo-v2.6:latest";
                      baseUrl = "http://127.0.0.1:11434/v1";
                    };
                  }
                ];
              };
            in
            pkgs.runCommand "check-nixos-module-eval" { } ''
              test -f ${eval.config.environment.etc."nix-harness/config.toml".source}
              cp ${eval.config.environment.etc."nix-harness/config.toml".source} "$out"
            '';
        }
      );
    };
}
