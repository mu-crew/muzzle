{
  description = "muzzle: Per-host admission for heavy commands, with a run log that tunes itself.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      muzzle-package =
        {
          lib,
          stdenv,
          rustPlatform,
          git,
          perl,
          python3,
          procps,
          util-linux,
        }:
        rustPlatform.buildRustPackage {
          pname = "muzzle";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./src
              ./tests
              ./bench
              ./docs
              ./examples
              ./npm
              ./scripts
              ./Cargo.toml
              ./Cargo.lock
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          strictDeps = true;

          nativeCheckInputs = [
            git
            perl
            python3
          ]
          ++ lib.optionals stdenv.hostPlatform.isLinux [
            procps
            util-linux
          ];

          postPatch = ''
            patchShebangs bench/
          '';

          preCheck = ''
            export HOME="$(mktemp -d)"
            export XDG_STATE_HOME="$(mktemp -d)"
            export XDG_CONFIG_HOME="$(mktemp -d)"
          '';

          meta = {
            description = "Per-host admission for heavy commands, with a run log that tunes itself";
            homepage = "https://github.com/mu-crew/muzzle";
            license = lib.licenses.mit;
            mainProgram = "muzzle";
            platforms = lib.platforms.unix;
          };
        };

      inherit (nixpkgs) lib;
      systems = lib.systems.flakeExposed;
      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (system: nixpkgs.legacyPackages.${system});
    in
    {
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) muzzle-debug;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.git
              pkgs.perl
              pkgs.python3
              pkgs.nodejs_24
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.procps
              pkgs.util-linux
            ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt);

      packages = forAllSystems (
        system:
        let
          muzzle = nixpkgsFor.${system}.callPackage muzzle-package { };
        in
        {
          inherit muzzle;
          muzzle-debug = muzzle.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";
              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;
              dontStrip = true;
            }
          );
          default = muzzle;
        }
      );

      overlays.default = final: _: {
        muzzle = final.callPackage muzzle-package { };
      };
    };
}
