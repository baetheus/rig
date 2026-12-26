{
  description = "rig, a minimal AI coding harness";

  inputs = {
    flake-parts.url = "github:hercules-ci/flake-parts";

    nixpkgs.url = "github:nixos/nixpkgs/release-26.11";

    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";

    advisory-db.url = "github:rustsec/advisory-db";
    advisory-db.flake = false;
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      # nixpkgs 26.11 dropped x86_64-darwin
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      # Lets other flakes use pkgs.rig
      flake.overlays.default = final: _prev: {
        rig = inputs.self.packages.${final.stdenv.hostPlatform.system}.rig;
      };

      perSystem =
        { pkgs, self', ... }:
        let
          rustPkgs = pkgs.extend inputs.rust-overlay.overlays.default;
          rustToolchain = rustPkgs.pkgs.pkgsBuildHost.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          manifest = (pkgs.lib.importTOML ./Cargo.toml).package;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./README.md # included by a test
            ];
          };
        in
        {
          packages.rig = rustPlatform.buildRustPackage {
            pname = manifest.name;
            inherit (manifest) version;
            inherit src;
            cargoLock.lockFile = ./Cargo.lock;

            meta = {
              inherit (manifest) description;
              license = pkgs.lib.licenses.mit;
              mainProgram = "rig";
            };
          };
          packages.default = self'.packages.rig;

          apps.default = {
            type = "app";
            program = pkgs.lib.getExe self'.packages.rig;
            meta.description = self'.packages.rig.meta.description;
          };

          checks = {
            # Building the package runs cargo test.
            test = self'.packages.rig;

            clippy = self'.packages.rig.overrideAttrs {
              pname = "${manifest.name}-clippy";
              buildPhase = "cargo clippy --offline --all-targets -- -D warnings";
              installPhase = "touch $out";
              doCheck = false;
            };

            fmt = pkgs.runCommand "${manifest.name}-fmt" { nativeBuildInputs = [ rustToolchain ]; } ''
              rustfmt --check --edition 2021 ${src}/src/main.rs
              touch $out
            '';

            audit = pkgs.runCommand "${manifest.name}-audit" { nativeBuildInputs = [ pkgs.cargo-audit ]; } ''
              HOME=$TMPDIR cargo-audit audit --no-fetch --ignore yanked \
                --db ${inputs.advisory-db} --file ${src}/Cargo.lock
              touch $out
            '';
          };

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              rustToolchain
              nil
              self'.packages.rig
            ];
            shellHook = ''
              if [ -f .env ]; then
                set -a
                . ./.env
                set +a
              fi
            '';
          };
        };
    };
}
