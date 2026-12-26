{
  description = "rig, a minimal AI coding harness";

  inputs = {
    flake-parts.url = "github:hercules-ci/flake-parts";

    nixpkgs-stable.url = "github:nixos/nixpkgs/release-26.11";
    nixpkgs-unstable.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    nixpkgs.follows = "nixpkgs-stable";

    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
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

      perSystem =
        { pkgs, self', ... }:
        let
          mkScript = pkgs.writeShellScriptBin;
          rustPkgs = pkgs.extend inputs.rust-overlay.overlays.default;
          rustToolchain = rustPkgs.pkgs.pkgsBuildHost.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchain;
            rustc = rustToolchain;
          };
          manifest = (pkgs.lib.importTOML ./Cargo.toml).package;
        in
        {
          packages.rig = rustPlatform.buildRustPackage {
            pname = manifest.name;
            inherit (manifest) version;

            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
                ./README.md # included by a test
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;

            meta = {
              description = "A minimal AI coding harness";
              mainProgram = "rig";
            };
          };
          packages.default = self'.packages.rig;

          apps.default = {
            type = "app";
            program = pkgs.lib.getExe self'.packages.rig;
            meta.description = self'.packages.rig.meta.description;
          };

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              rustToolchain
              nil

              (mkScript "build" ''cargo build "$@"'')
              (mkScript "run" ''cargo run "$@"'')
            ];
          };
        };
    };
}
