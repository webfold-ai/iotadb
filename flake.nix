# sangdb on the Tasmanian Cloud build layer (tas-nix-build). See docs/NIX.md.
#   (a library: no binary; outputs are the SBOM, the six gates and the repro-check app)
#   nix build .#sangdb-sbom                     CycloneDX 1.5 SBOM (sangdb and sangdb-log)
#   nix build .#checks.x86_64-linux.sangdb-test one gate (fmt clippy test doc deny audit)
#   nix flake check                             all gates
#   nix run .#repro-check -- .#sangdb-sbom
# Only git-tracked files are visible to Nix: `git add` before building.
{
  description = "sangdb: SangDB storage engine crate (+ sangdb-log) on tas-nix-build";

  inputs = {
    # The build layer, pinned by revision (flake.lock carries the narHash; Nix refuses any other
    # tree). This is the head of hosting-runtime branch claude/vigilant-heisenberg-kjspke, which is
    # NOT merged: after the squash merge this rev may be unreachable. Re-pin to the merge commit
    # (docs/NIX.md, "Re-pinning"). Private repository: locked from a trusted checkout, builders get
    # the tree from the signed cache by narHash.
    tas-nix.url = "git+https://github.com/Tasmanian-Cloud/hosting-runtime?dir=nix&rev=b42be0f2381f77a09e6cc86bb42f6d398b2e7b7a&shallow=1";

    # Git dependencies named by Cargo.lock (flake = false, pinned by the same rev as the lock).
    apeiron = {
      url = "git+https://github.com/webfold-ai/apeiron?rev=a2b50938679888cba22e5174e8dce92dfb6414cc&shallow=1";
      flake = false;
    };
    hashtrinity = {
      url = "git+https://github.com/webfold-ai/hashtrinity?rev=8de00eff38d3ffa5393190c2358a9e54dac5bc2f&shallow=1";
      flake = false;
    };
    relayfold = {
      url = "git+https://github.com/webfold-ai/relayfold?rev=2a79c5aa9f9988d6376ec2f135ccd143ae8473b1&shallow=1";
      flake = false;
    };
    transport = {
      url = "git+https://github.com/webfold-ai/transport?rev=1f1513393e3fd870ba1d1529797ae0dd87a8f787&shallow=1";
      flake = false;
    };
  };

  outputs =
    { self, tas-nix, ... }@inputs:
    let
      pkgs = tas-nix.inputs.nixpkgs.legacyPackages.x86_64-linux;

      # TEMPORARY workaround for tas-nix defect 02 (git dependency whose crate reaches outside its own
      # directory): hashtrinity_derive does `#[path = "../../src/proc_masq.rs"]`, but Crane vendors each
      # crate of a git checkout alone, so the file is missing in the sandbox. The same tree with that one
      # file also present inside the crate and the path made local. Same rev (the lib checks it against
      # Cargo.lock); the pinned narHash is still of the untouched input. Delete this when the tas-nix pin
      # carries the fix (docs/NIX.md, "Known limits").
      hashtrinity =
        (pkgs.runCommand "hashtrinity-vendorable" { } ''
          cp -r ${inputs.hashtrinity} $out
          chmod -R u+w $out
          cp $out/src/proc_masq.rs $out/hashtrinity_derive/src/proc_masq.rs
          substituteInPlace $out/hashtrinity_derive/src/lib.rs \
            --replace-fail '#[path = "../../src/proc_masq.rs"]' '#[path = "proc_masq.rs"]'
        '')
        // {
          inherit (inputs.hashtrinity) rev;
        };
    in
    let
      system = "x86_64-linux";
      name = "sangdb";
      common = {
        inherit system name;
        src = ./.;
        # No rust-toolchain.toml in this repository (CI uses `stable`); an exact release keeps the
        # build reproducible without changing every developer's rustup. Same release as hosting-runtime.
        rustChannel = "1.99.0";
        # sangdb is a library: no binary. mkRustFlake would name a `default` package after the first
        # binary and fail evaluation on an empty list (tas-nix defect 01), so compose the pipeline
        # per system here and publish the same output names mkRustFlake does (minus `default`).
        bins = { };
        # The repository's deny.toml is not valid TOML; nix/deny.toml is it, repaired (see its header).
        denyConfig = ./nix/deny.toml;
        # src/lib.rs include_str!s assets/ontologies/*.json: keep them in the build input.
        extraSourceFilter = path: _type: builtins.match ".*/assets/.*" path != null;
        gitInputs = {
          "https://github.com/webfold-ai/apeiron" = inputs.apeiron;
          "https://github.com/webfold-ai/hashtrinity" = hashtrinity;
          "https://github.com/webfold-ai/relayfold" = inputs.relayfold;
          "https://github.com/webfold-ai/transport" = inputs.transport;
        };
      };
      # fmt, doc, deny, audit and the SBOM: the library's defaults.
      p = tas-nix.lib.mkRustPipeline common;
      # test and clippy: the command the repository's CI gates on (`cargo test --workspace --lib`,
      # .github/workflows/ci.yml). The default `cargo test` also builds the examples, and
      # examples/mrl_bench.rs no longer compiles (`sangdb::mrl` was replaced by `sangdb::matryoshka`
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
