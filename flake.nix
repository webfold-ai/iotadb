# memoryfold on the Tasmanian Cloud build layer (tas-nix-build): see docs/NIX.md.
#   nix build .#memfold                          the local fused-retrieval CLI (add / retrieve / stats)
#   nix build .#memoryfold-mcp .#memorybench .#doctree_demo .#landscape_mcp
#   nix build .#memoryfold-sbom                  CycloneDX 1.5 SBOM
#   nix build .#memfold-oci-layout               OCI image layout (also .#memoryfold-mcp-oci-layout)
#   nix flake check                              all six gates (fmt clippy test doc deny audit)
#   nix run .#repro-check -- .#memfold           build twice, compare byte for byte
#   nix/memfold-smoke.sh                         run the Nix-built memfold for real
# Only git-tracked files are visible to Nix: `git add` new files first.
{
  description = "memoryfold (fold-native episodic memory retrieval) built with the tas-nix-build library";

  inputs = {
    # The build layer, pinned by revision (flake.lock carries the narHash of that tree).
    # b42be0f is the head of hosting-runtime's branch claude/vigilant-heisenberg-kjspke, which is
    # NOT merged: after it lands (squash merge) that commit can become unreachable, so re-pin to the
    # merge commit (docs/NIX.md, "Re-pinning"). Keep `shallow=1`. Private repository: locked from a
    # trusted checkout; builders get the tree from the signed cache by narHash.
    tas-nix.url = "git+https://github.com/Tasmanian-Cloud/hosting-runtime?dir=nix&rev=b42be0f2381f77a09e6cc86bb42f6d398b2e7b7a&shallow=1";

    # hashtrinity is built from this input as a path dependency (see `manifest` below), not through
    # the Cargo git source: the graph holds hashtrinity at TWO revisions (2c36b99 for modelfold,
    # guardfold, sangsec and kleis; 92a8863 for memoryfold, sangdb, transport and relayfold; the sources are identical,
    # only Cargo.toml/README/workflows differ) and the build layer takes one input per repository.
    hashtrinity = { url = "git+https://github.com/webfold-ai/hashtrinity?rev=92a88636ab0e59ffe366ace07c019cd1f35a0bfa&shallow=1"; flake = false; };

    # Git dependencies of nix/Cargo.lock, each pinned by the rev the lock names. Several are private
    # (docs/NIX.md, "Private inputs"): put in the store from a trusted checkout at the pinned rev.
    aim = { url = "git+https://github.com/webfold-ai/aim?rev=1ab27ad9bfe8b25d95beec8a11da32813e6a709f&shallow=1"; flake = false; };
    apeiron = { url = "git+https://github.com/webfold-ai/apeiron?rev=255ca3018a0f06300153d905cb19b37ea548bb56&shallow=1"; flake = false; };
    guardfold = { url = "git+https://github.com/webfold-ai/guardfold?rev=d9ef868bcc571c8518e918541c2edae41f48c71f&shallow=1"; flake = false; };
    kleis = { url = "git+https://github.com/webfold-ai/kleis?rev=a696e1df11c1a600eb5c6d291a21ddfc0995585f&shallow=1"; flake = false; };
    modelfold = { url = "git+https://github.com/webfold-ai/modelfold?rev=a546c524e0bd148d52cc50e319a33c974d756d90&shallow=1"; flake = false; };
    pii-svc = { url = "git+https://github.com/webfold-ai/pii-svc?rev=834a647fbd5d7ebac9561b65872562a011ae8a9b&shallow=1"; flake = false; };
    relayfold = { url = "git+https://github.com/webfold-ai/relayfold?rev=84169b1a5720828eb0d4925fb840c1afd88f9df8&shallow=1"; flake = false; };
    sangdb = { url = "git+https://github.com/webfold-ai/sangdb?rev=657dc93c3506ccb7f1c7d9169d4e149964857f20&shallow=1"; flake = false; };
    sangsec = { url = "git+https://github.com/webfold-ai/sangsec?rev=d2bdcb87da36a8ae296d58b37e92303a320316d4&shallow=1"; flake = false; };
    transcode = { url = "git+https://github.com/webfold-ai/transcode?rev=f855e4217105863354f58c1d1c840685fff6e44b&shallow=1"; flake = false; };
    transport = { url = "git+https://github.com/webfold-ai/transport?rev=829b91fe7295559649842dcacd6a224b69ac6999&shallow=1"; flake = false; };
    verdict = { url = "git+https://github.com/webfold-ai/verdict?rev=0317f35e171a791db3524d0d878ee484b280b9da&shallow=1"; flake = false; };
  };

  outputs =
    { self, tas-nix, hashtrinity, aim, apeiron, guardfold, kleis, modelfold, pii-svc, relayfold, sangdb, sangsec, transcode, transport, verdict, ... }:
    let
      system = "x86_64-linux";
      pkgs = tas-nix.inputs.nixpkgs.legacyPackages.${system};
      lib = pkgs.lib;

      # hashtrinity (git, two revisions in the graph) is replaced by the one pinned input through a
      # cargo `[patch]` in the tree's own `.cargo/config.toml`, as a path dependency; Cargo.toml stays
      # verbatim. The path is the input's store path, deliberately NOT a directory inside the source
      # tree: Crane's dependency build replaces every package it finds in the tree with an empty stub,
      # and third-party crates (modelfold, sangdb, kleis, ...) that depend on a stubbed hashtrinity then
      # fail to compile (build-layer defect, nixlib-defects kss-02: the layer does not expose
      # `depsExtraArgs`). It is a config file and not a Cargo.toml edit because Crane writes the
      # manifest text with `builtins.toFile`, which refuses a store path. `extraBuildInputs` below puts
      # the input into every build's closure so the sandbox can read it. The path also makes
      # hashtrinity_derive's `#[path = "../../src/proc_masq.rs"]` resolve (defect 02).
      cargoConfig = pkgs.writeText "config.toml" ''
        # tas-nix flake: the pinned hashtrinity input (flake.nix), one hashtrinity for the whole graph.
        [patch."https://github.com/webfold-ai/hashtrinity"]
        hashtrinity = { path = "${hashtrinity}" }
        hashtrinity_derive = { path = "${hashtrinity}/hashtrinity_derive" }
      '';

      sources = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./src
          ./tests
          ./examples
          ./Cargo.toml
        ];
      };
      # Everything but the lock; nix/gen-lock.sh locks exactly this.
      mkTree =
        {
          name,
          # DIAGNOSTIC ONLY (see `diag` below): module declarations to remove from src/lib.rs.
          dropModules ? [ ],
        }:
        pkgs.runCommand name { } ''
          mkdir -p $out/.cargo
          cp -r ${sources}/. $out/
          chmod -R u+w $out
          cp ${cargoConfig} $out/.cargo/config.toml
          ${lib.concatMapStrings (m: "substituteInPlace $out/src/lib.rs --replace-fail 'pub mod ${m};' ''\n") dropModules}
        '';
      # The name is load-bearing: Crane names the dependency-only source after it, so the real and the
      # diagnostic build share one dependency derivation only if their sources are named alike.
      mkSrc =
        tree:
        pkgs.runCommand "memoryfold-src" { } ''
          cp -r ${tree} $out
          chmod -R u+w $out
          cp ${./nix/Cargo.lock} $out/Cargo.lock
        '';
      tree = mkTree { name = "memoryfold-tree"; };
      src = mkSrc tree;

      # TEMPORARY workaround for tas-nix defect 03 (docs/NIX.md, "Known limits"): Crane runs
      # `cargo metadata` on the workspace of every git checkout, and verdict's workspace is not
      # standalone (its member verdict-companion has a path dependency on ../../twn-group/agent-loop),
      # so the checkout cannot be vendored. memoryfold uses verdict and verdict-derive only: the same
      # tree without verdict-companion. Same rev (the lib checks it against Cargo.lock); the pinned
      # narHash is still of the untouched input.
      verdictVendorable =
        (pkgs.runCommand "verdict-without-companion" { } ''
          cp -r ${verdict} $out
          chmod -R u+w $out
          rm -rf $out/verdict-companion
          sed -i 's/^members = \[.*$/members = ["verdict", "verdict-derive"]/' $out/Cargo.toml
          grep -q '^members = \["verdict", "verdict-derive"\]$' $out/Cargo.toml
        '')
        // {
          inherit (verdict) rev;
        };

      licence = "MIT OR Apache-2.0";

      args = {
        name = "memoryfold";
        inherit src;
        # `src` is an assembled derivation: everything that would read it at evaluation time is
        # given explicitly (no import-from-derivation): the lock, the compiler, no source cleaning.
        lockFile = ./nix/Cargo.lock;
        toolchainFile = ./nix/no-toolchain-file;
        rustChannel = "1.99.0";
        cleanSource = false;
        # hashtrinity (a path dependency by the config patch above) must be in every build's closure.
        extraBuildInputs = _: [ (pkgs.linkFarm "hashtrinity-closure" [ { name = "hashtrinity"; path = hashtrinity; } ]) ];
        # git_history's tests run `git init` / `git commit` in temporary repositories.
        crateNativeBuildInputs = pkgs: [ pkgs.git ];
        # `cargo fmt --all` would also format the path dependencies (the vendored hashtrinity).
        fmtArgs = "-p memoryfold";
        # The package has 81 binaries; the ones a deployment runs get a package and an image, the
        # rest (benchmark adapters) are compiled by the clippy, test and doc gates (`--all-targets`).
        bins = {
          memfold = { };
          memoryfold-mcp = { };
          memorybench = { };
          doctree_demo = { };
          landscape_mcp = { };
        };
        gitInputs = {
          "https://github.com/webfold-ai/aim" = aim;
          "https://github.com/webfold-ai/apeiron" = apeiron;
          "https://github.com/webfold-ai/guardfold" = guardfold;
          "https://github.com/webfold-ai/kleis" = kleis;
          "https://github.com/webfold-ai/modelfold" = modelfold;
          "https://github.com/webfold-ai/pii-svc" = pii-svc;
          "https://github.com/webfold-ai/relayfold" = relayfold;
          "https://github.com/webfold-ai/sangdb" = sangdb;
          "https://github.com/webfold-ai/sangsec" = sangsec;
          "https://github.com/webfold-ai/transcode" = transcode;
          "https://github.com/webfold-ai/transport" = transport;
          "https://github.com/webfold-ai/verdict" = verdictVendorable;
        };
        # The library's default licence label is the platform's AGPL; this package is MIT OR Apache-2.0
        # (Cargo.toml `license`).
        oci.memfold.labels."org.opencontainers.image.licenses" = licence;
        oci.memoryfold-mcp.labels."org.opencontainers.image.licenses" = licence;
      };

      base = tas-nix.lib.mkRustFlake args;

      # DIAGNOSTIC, not the product: at the pinned HEAD the library does not compile (41 errors, all in
      # src/trace_ontology.rs, which targets a hashtrinity/citation API that does not exist; docs/NIX.md
      # "Status"). The same build with that one module declaration removed, so the rest of the crate can
      # be built, tested and RUN. Never use these outputs as a release: the real build (above) is the
      # one that must go green, and nothing here is wired into `nix flake check`.
      diagTree = mkTree {
        name = "memoryfold-diag-tree";
        dropModules = [ "trace_ontology" ];
      };
      diag = tas-nix.lib.mkRustPipeline (
        args
        // {
          inherit system;
          # Same `name` on purpose: it is part of the dependency derivation's identity, which the
          # diagnostic build shares with the real one (only the crate's own code differs).
          src = mkSrc diagTree;
        }
      );
      # The test gate of the diagnostic tree, restricted to the library's unit tests: the repository's own
      # CI command (`cargo test --workspace --lib`). The full `diag-test` does not compile either: the
      # `memoryfold-mcp` binary's test module is defined twice (src/bin/memoryfold_mcp.rs), which aborts
      # `cargo test` for every target.
      diagLib = tas-nix.lib.mkRustPipeline (
        args
        // {
          inherit system;
          src = mkSrc diagTree;
          cargoExtraArgs = "--locked --lib";
        }
      );
    in
    base
    // {
      packages.${system} =
        base.packages.${system}
        // {
          # What nix/gen-lock.sh locks, so the lock is generated from the tree that is built.
          memoryfold-tree = tree;
        }
        // lib.mapAttrs' (n: v: lib.nameValuePair "diag-${n}" v) (
          builtins.removeAttrs diag.packages [ "default" ] // diag.checks // { test-lib = diagLib.checks.test; }
        );
    };
}
