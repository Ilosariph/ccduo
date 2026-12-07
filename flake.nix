{
  description = "ccduo — two mice, two cursors (CharaChorder CC-Duo for Linux/Wayland)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      packages = forAll (pkgs: rec {
        ccduo = pkgs.rustPlatform.buildRustPackage {
          pname = "ccduo";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          meta = {
            description = "Two mice, two cursors on Wayland (port of CharaChorder CC-Duo)";
            # CharaChorder BY-SA-CR (see LICENSE.md). Not set here: a non-free meta.license
            # would make nix refuse to build without allowUnfree.
            platforms = pkgs.lib.platforms.linux;
            mainProgram = "ccduo";
          };
        };
        default = ccduo;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
          ];
        };
      });

      # NixOS: device access + package + user service.
      nixosModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.programs.ccduo;
        in
        {
          options.programs.ccduo = {
            enable = lib.mkEnableOption "ccduo two-mouse daemon";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            };
            users = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              description = "Users added to the `input` and `uinput` groups (needed to grab mice and inject keys).";
            };
            service = lib.mkOption {
              type = lib.types.bool;
              default = true;
              description = "Start ccduo as a systemd user service with the graphical session.";
            };
          };

          config = lib.mkIf cfg.enable {
            hardware.uinput.enable = true;
            environment.systemPackages = [ cfg.package ];
            users.users = lib.genAttrs cfg.users (_: {
              extraGroups = [
                "input"
                "uinput"
              ];
            });
            # NixOS doesn't restart user services on switch: restart ccduo when the running
            # binary isn't the configured package (runs as each user on activation).
            system.userActivationScripts.ccduo-restart = lib.mkIf cfg.service ''
              pid=$(${pkgs.systemd}/bin/systemctl --user show -p MainPID --value ccduo.service 2>/dev/null || true)
              if [ -n "$pid" ] && [ "$pid" != 0 ]; then
                running=$(${pkgs.coreutils}/bin/readlink -f /proc/$pid/exe || true)
                want=$(${pkgs.coreutils}/bin/readlink -f ${lib.getExe cfg.package})
                if [ "$running" != "$want" ]; then
                  ${pkgs.systemd}/bin/systemctl --user restart ccduo.service || true
                fi
              fi
            '';
            systemd.user.services.ccduo = lib.mkIf cfg.service {
              description = "ccduo two-mouse daemon";
              partOf = [ "graphical-session.target" ];
              after = [ "graphical-session.target" ];
              wantedBy = [ "graphical-session.target" ];
              serviceConfig = {
                ExecStart = "${lib.getExe cfg.package} run";
                Restart = "on-failure";
                RestartSec = 2;
              };
            };
          };
        };

      # Home Manager: config file + user service (device access still needs the NixOS module or groups).
      homeManagerModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.services.ccduo;
          toml = pkgs.formats.toml { };
        in
        {
          options.services.ccduo = {
            enable = lib.mkEnableOption "ccduo two-mouse daemon";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            };
            settings = lib.mkOption {
              type = toml.type;
              default = { };
              description = "Written to ~/.config/ccduo/config.toml (see config.example.toml).";
            };
          };

          config = lib.mkIf cfg.enable {
            home.packages = [ cfg.package ];
            xdg.configFile."ccduo/config.toml" = lib.mkIf (cfg.settings != { }) {
              source = toml.generate "ccduo.toml" cfg.settings;
            };
            systemd.user.services.ccduo = {
              Unit = {
                Description = "ccduo two-mouse daemon";
                PartOf = [ "graphical-session.target" ];
                After = [ "graphical-session.target" ];
              };
              Service = {
                ExecStart = "${lib.getExe cfg.package} run";
                Restart = "on-failure";
                RestartSec = 2;
              };
              Install.WantedBy = [ "graphical-session.target" ];
            };
          };
        };
    };
}
