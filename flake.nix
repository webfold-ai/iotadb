# iotadb on the Tasmanian Cloud build layer (tas-nix-build). See docs/NIX.md.
#   (a library: no binary; outputs are the SBOM, the six gates and the repro-check app)
#   nix build .#iotadb-sbom                     CycloneDX 1.5 SBOM (iotadb and iotadb-log)
#   nix build .#checks.x86_64-linux.iotadb-test one gate (fmt clippy test doc deny audit)
#   nix flake check                             all gates
#   nix run .#repro-check -- .#iotadb-sbom
# Only git-tracked files are visible to Nix: `git add` before building.
{
  description = "iotadb: IotaDB storage engine crate (+ iotadb-log) on tas-nix-build";

  inputs = {
    # The build layer, pinned by revision (flake.lock carries the narHash; Nix refuses any other
    # tree). This is the head of hosting-runtime branch claude/vigilant-heisenberg-kjspke, which is
    # NOT merged: after the squash merge this rev may be unreachable. Re-pin to the merge commit
    # (docs/NIX.md, "Re-pinning"). Private repository: locked from a trusted checkout, builders get
    # the tree from the signed cache by narHash.
    tas-nix.url = "git+https://github.com/Tasmanian-Cloud/hosting-runtime?dir=nix&rev=b42be0f2381f77a09e6cc86bb42f6d398b2e7b7a&shallow=1";

    # Git dependencies named by Cargo.lock (flake = false, pinned by the same rev as the lock). One apeiron and one
    # wirefold for the whole graph.
    apeiron = {
      url = "git+https://github.com/webfold-ai/apeiron?rev=1c3d4a1da565cde409f6f3cb343086aa6853eb9c&shallow=1";
      flake = false;
    };
    wirefold = {
      url = "git+https://github.com/webfold-ai/wirefold?rev=98df8bfb8051fb24ca43ce3ddc446641684ef8f9&shallow=1";
      flake = false;
    };
    aim = {
      url = "git+https://github.com/webfold-ai/aim?rev=d84f376525fc338755eec8ea0beb4fb0c226bb42&shallow=1";
      flake = false;
    };
    relayfold = {
      url = "git+https://github.com/webfold-ai/relayfold?rev=afed0355a5b51777b085473a29720d35ecdf671d&shallow=1";
      flake = false;
    };
    servelet = {
      url = "git+https://github.com/webfold-ai/servelet?rev=fbaaaadc2d64236f8f2f3079bd9fde2dbd4a52bb&shallow=1";
      flake = false;
    };
    transport = {
      url = "git+https://github.com/webfold-ai/transport?rev=c8a6e7822ded9a24e30ffc9deac2427eac084076&shallow=1";
      flake = false;
    };
  };

  outputs =
    { self, tas-nix, ... }@inputs:
    let
      pkgs = tas-nix.inputs.nixpkgs.legacyPackages.x86_64-linux;
    in
    let
      system = "x86_64-linux";
      name = "iotadb";
      common = {
        inherit system name;
        src = ./.;
        # No rust-toolchain.toml in this repository (CI uses `stable`); an exact release keeps the
        # build reproducible without changing every developer's rustup. Same release as hosting-runtime.
        rustChannel = "1.99.0";
        # iotadb is a library: no binary. mkRustFlake would name a `default` package after the first
        # binary and fail evaluation on an empty list (tas-nix defect 01), so compose the pipeline
        # per system here and publish the same output names mkRustFlake does (minus `default`).
        bins = { };
        # The repository's deny.toml is not valid TOML; nix/deny.toml is it, repaired (see its header).
        denyConfig = ./nix/deny.toml;
        # src/lib.rs include_str!s assets/ontologies/*.json: keep them in the build input.
        extraSourceFilter = path: _type: builtins.match ".*/assets/.*" path != null;
        gitInputs = {
          "https://github.com/webfold-ai/apeiron" = inputs.apeiron;
          "https://github.com/webfold-ai/wirefold" = inputs.wirefold;
          "https://github.com/webfold-ai/aim" = inputs.aim;
          "https://github.com/webfold-ai/relayfold" = inputs.relayfold;
          "https://github.com/webfold-ai/servelet" = inputs.servelet;
          "https://github.com/webfold-ai/transport" = inputs.transport;
        };
      };
      # fmt, doc, deny, audit and the SBOM: the library's defaults.
      p = tas-nix.lib.mkRustPipeline common;
      # test and clippy: the command the repository's CI gates on (`cargo test --workspace --lib`,
      # .github/workflows/ci.yml). The default `cargo test` also builds the examples, and
      # examples/mrl_bench.rs no longer compiles (`iotadb::mrl` was replaced by `iotadb::matryoshka`
      # in PR #15): a finding, recorded in docs/NIX.md. `--workspace` here (not in `p`) because the
      # library's doc gate adds `--workspace` itself and cargo rejects it twice (tas-nix defect 06).
      pt = tas-nix.lib.mkRustPipeline (
        common
        // {
          cargoExtraArgs = "--locked --workspace --lib";
          # These tests hard-code /var/tmp ("/tmp is tmpfs here ... /var/tmp is disk", src/lib.rs
          # `tmpdir`, src/vector.rs `save_and_load_round_trips_via_file`), which does not exist in the
          # Nix build sandbox: 13 lorelake persistence tests and 1 vector test fail with ENOENT/EACCES
          # (22 tests match the prefix). They stay in cargo CI (docs/NIX.md).
          testSkip = [
            "lorelake_persist_tests::"
            "vector::tests::save_and_load_round_trips_via_file"
          ];
        }
      );
      checks = p.checks // {
        inherit (pt.checks) test clippy;
      };
    in
    {
      packages.${system} = builtins.removeAttrs p.packages [ "default" ];
      checks.${system} = pkgs.lib.mapAttrs' (g: v: pkgs.lib.nameValuePair "${name}-${g}" v) checks;
      apps.${system} = p.apps;
      devShells.${system}.default = p.devShell;
    };
}
