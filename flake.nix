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

    # Git dependencies named by Cargo.lock (flake = false). The nix layer takes exactly ONE rev per git URL and
    # refuses an unpinned source, so Cargo.lock holds one rev of each: one apeiron and one wirefold for the whole graph.
    apeiron = {
      url = "git+https://github.com/webfold-ai/apeiron?rev=85b404b8dc89903c5c588a2cd1d10bfa5b9e64bc&shallow=1";
      flake = false;
    };
    wirefold = {
      url = "git+https://github.com/webfold-ai/wirefold?rev=28d875794d4541eb952d23984be411348dc3f1c0&shallow=1";
      flake = false;
    };
    aim = {
      url = "git+https://github.com/webfold-ai/aim?rev=03eba1cb099acf98674986cbb5f840c4dfbdbb8a&shallow=1";
      flake = false;
    };
    modelfold = {
      url = "git+https://github.com/webfold-ai/modelfold?rev=1c19cc8c98b48834e72b325c8a172543190d6ad6&shallow=1";
      flake = false;
    };
    guardfold = {
      url = "git+https://github.com/webfold-ai/guardfold?rev=1c40b98fd1cceae7b94696feb56eda70c29ee365&shallow=1";
      flake = false;
    };
    verdict = {
      url = "git+https://github.com/webfold-ai/verdict?rev=d343b2985edc5c9c0f0191c555f32fb6551f9d23&shallow=1";
      flake = false;
    };
    sangsec = {
      url = "git+https://github.com/webfold-ai/sangsec?rev=ae98bc4d9846c4c0f7c0f1fd0f1e5575c87786f8&shallow=1";
      flake = false;
    };
    terredactal = {
      url = "git+https://github.com/webfold-ai/terredactal?rev=506e619a169b16d1c404ab60cc84a95d84e66136&shallow=1";
      flake = false;
    };
    transcode = {
      url = "git+https://github.com/webfold-ai/transcode?rev=f855e4217105863354f58c1d1c840685fff6e44b&shallow=1";
      flake = false;
    };
    servelet = {
      url = "git+https://github.com/webfold-ai/servelet?rev=47cc623e1b86eb1e1c45f988dda98e81aeae86e2&shallow=1";
      flake = false;
    };
    transport = {
      url = "git+https://github.com/webfold-ai/transport?rev=b3eb34c3ea8d4eda93543ec645f86d3b275b2eb0&shallow=1";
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
        extraSourceFilter = path: _type: builtins.match ".*/(assets/.*|\\.cargo/audit\\.toml)" path != null;
        gitInputs = {
          "https://github.com/webfold-ai/apeiron" = inputs.apeiron;
          "https://github.com/webfold-ai/wirefold" = inputs.wirefold;
          "https://github.com/webfold-ai/aim" = inputs.aim;
          "https://github.com/webfold-ai/modelfold" = inputs.modelfold;
          "https://github.com/webfold-ai/guardfold" = inputs.guardfold;
          "https://github.com/webfold-ai/verdict" = inputs.verdict;
          "https://github.com/webfold-ai/sangsec" = inputs.sangsec;
          "https://github.com/webfold-ai/terredactal" = inputs.terredactal;
          "https://github.com/webfold-ai/transcode" = inputs.transcode;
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
            # The S3 client builds a TLS stack that needs system CA certificates ("No CA certificates were
            # loaded from the system"), and the sandbox has none. Stays in cargo CI.
            "s3::tests::object_store_round_trips_put_get_range_list_with_delimiter_and_multipart"
            # Runs `git init`; the sandbox has no git binary on PATH. Stays in cargo CI.
            "git_history::tests::checkpoint_round_trips_and_blame_finds_session"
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
