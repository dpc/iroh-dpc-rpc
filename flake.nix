{
  description = "Iroh rpc library (by dpc)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.11";
    flake-utils.url = "github:numtide/flake-utils";
    flakebox.url = "github:rustshop/flakebox";
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      flakebox,
      rust-overlay,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        projectName = "iroh-dpc-rpc";

        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        flakeboxLib = flakebox.lib.mkLib pkgs {
          config = {
            github.ci.buildOutputs = [
              ".#treefmt"
              ".#ci.cargoFmt"
              ".#ci.workspace"
              ".#ci.tests"
              ".#ci.clippy"
              ".#ci.rustdoc"
              ".#ci.features"
              ".#ci.msrv"
              ".#ci.${projectName}"
            ];
            just.rules.watch.enable = false;
            toolchain.components = [
              "rustc"
              "cargo"
              "clippy"
              "rust-analyzer"
              "rust-src"
              "rustfmt"
            ];
          };
        };

        buildPaths = [
          "Cargo.toml"
          "Cargo.lock"
          "src"
          "examples"
        ];

        buildSrc = flakeboxLib.filterSubPaths {
          root = builtins.path {
            name = projectName;
            path = ./.;
          };
          paths = buildPaths;
        };

        multiBuild = (flakeboxLib.craneMultiBuild { }) (
          craneLib':
          let
            msrvCraneLib = craneLib'.overrideToolchain (p: p.rust-bin.stable."1.91.0".minimal);
            craneLib = (
              craneLib'.overrideArgs {
                pname = projectName;
                src = buildSrc;
                nativeBuildInputs = [ ];
                env.RUSTDOCFLAGS = "-D warnings";
              }
            );
          in
          rec {
            workspaceDeps = craneLib.buildWorkspaceDepsOnly { };

            workspace = craneLib.buildWorkspace {
              cargoArtifacts = workspaceDeps;
            };

            tests = craneLib.cargoNextest {
              cargoArtifacts = workspace;
              cargoNextestExtraArgs = "--workspace";
              doInstallCargoArtifacts = false;
            };

            clippy = craneLib.cargoClippy {
              cargoArtifacts = workspaceDeps;
              cargoClippyExtraArgs = "--workspace --all-targets --all-features";
              doInstallCargoArtifacts = false;
            };

            cargoFmt = craneLib.cargoFmt {
              doInstallCargoArtifacts = false;
            };

            rustdoc = craneLib.mkCargoDerivation {
              pname = "${projectName}-rustdoc";
              cargoArtifacts = workspaceDeps;
              buildPhaseCargoCommand = "cargo doc --profile \"$CARGO_PROFILE\" --locked --workspace --all-features --no-deps";
              doInstallCargoArtifacts = false;
              installArtifacts = false;
            };

            features = craneLib.mkCargoDerivation {
              pname = "${projectName}-features";
              cargoArtifacts = workspaceDeps;
              buildPhaseCargoCommand = ''
                # Keep the individual combinations synchronized with
                # [features] in Cargo.toml.
                for combo in \
                  "--no-default-features" \
                  "--no-default-features --features bao" \
                  "--no-default-features --features bincode" \
                  "--all-features"
                do
                  echo "Checking feature combination: $combo"
                  cargo check --profile "$CARGO_PROFILE" --workspace --lib $combo
                done
                cargo check --profile "$CARGO_PROFILE" --workspace --all-targets --all-features
              '';
              doInstallCargoArtifacts = false;
              installArtifacts = false;
            };

            msrv = msrvCraneLib.mkCargoDerivation {
              pname = "${projectName}-msrv";
              src = buildSrc;
              cargoArtifacts = null;
              buildPhaseCargoCommand = ''
                for combo in \
                  "--no-default-features" \
                  "--no-default-features --features bao" \
                  "--no-default-features --features bincode" \
                  "--all-features"
                do
                  echo "Checking MSRV feature combination: $combo"
                  cargo check --locked --workspace --lib $combo
                done
              '';
              doInstallCargoArtifacts = false;
              installArtifacts = false;
            };

            ${projectName} = craneLib.buildPackage {
              cargoArtifacts = workspaceDeps;
            };
          }
        );

        treefmt =
          pkgs.runCommand "treefmt-check"
            {
              nativeBuildInputs = [
                pkgs.treefmt
                pkgs.nixfmt-rfc-style
                pkgs.rustfmt
                pkgs.taplo
              ];
              src = self;
            }
            ''
              cp -r "$src" work
              chmod -R u+w work
              cd work
              treefmt --ci
              touch "$out"
            '';
      in
      {
        packages = {
          inherit treefmt;
          default = multiBuild.${projectName};
        };

        legacyPackages = multiBuild;

        devShells = flakeboxLib.mkShells {
          packages = [ pkgs.taplo ];
        };
      }
    );
}
