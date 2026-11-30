# Canonical library gates and standalone server images on caretaker-nix.
# Git inputs are derived from Cargo.lock (the same repository wiring as the
# Webfold API), so stale hand-maintained pins cannot block the server build.
{
  description = "iotaDB library and canonical standalone server";
  inputs.tas-nix.url = "git+https://github.com/webfold-ai/caretaker?dir=nix&rev=b8cda7e4590c8aa6576d834c6363a6266ae5b9d8&shallow=1";

  outputs = { self, tas-nix, ... }:
    let
      system = "x86_64-linux";
      pkgs = tas-nix.inputs.nixpkgs.legacyPackages.${system};
      lib = pkgs.lib;
      lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
      gitSources = lib.unique (map (p: p.source)
        (builtins.filter (p: lib.hasPrefix "git+" (p.source or "")) lock.package));
      parseSource = source:
        let frag = lib.splitString "#" (lib.removePrefix "git+" source);
        in {
          url = lib.removeSuffix ".git" (lib.head (lib.splitString "?" (lib.head frag)));
          rev = lib.last frag;
        };
      gitInputs = builtins.listToAttrs (map (source:
        let g = parseSource source;
        in {
          name = "${g.url}#${g.rev}";
          value = builtins.fetchGit { inherit (g) url rev; shallow = true; };
        }) gitSources);
      common = {
        inherit system gitInputs;
        name = "iotadb";
        src = ./.;
        rustChannel = "1.99.0";
        bins = { };
        denyConfig = ./nix/deny.toml;
        extraSourceFilter = path: _type: builtins.match ".*/(assets/.*|\\.cargo/audit\\.toml)" path != null;
      };
      p = tas-nix.lib.mkRustPipeline common;
      pt = tas-nix.lib.mkRustPipeline (common // {
        cargoExtraArgs = "--locked --workspace --lib";
        # Preserve the existing recorded sandbox exclusions. These are not
        # claims of passing persistence/S3/git tests; see docs/NIX.md.
        testSkip = [
          "lorelake_persist_tests::"
          "vector::tests::save_and_load_round_trips_via_file"
          "s3::tests::object_store_round_trips_put_get_range_list_with_delimiter_and_multipart"
          "git_history::tests::checkpoint_round_trips_and_blame_finds_session"
        ];
      });
      checks = p.checks // { inherit (pt.checks) test clippy; };
      # No copied embedded store in the consumer: build this existing server.
      server = tas-nix.lib.mkRustPipeline (common // {
        name = "iotadb-server";
        bins.iotadb-server = { };
        # The key minting helper ships with the server: a consumer that runs its own store mints the key for its
        # own service identity ON the host that runs the store (the server takes an exclusive lock on it), and the
        # helper is the only way to do that. Without it in the package the key had to be built by hand.
        bins.iotadb-mint-key = { };
        cargoExtraArgs = "--locked -p iotadb-server";
      });
      serverImage = tas-nix.lib.mkOciImage {
        inherit system;
        name = "iotadb-server";
        package = server.bins.iotadb-server;
        exe = "iotadb-server";
        # The mint helper is IN the image, next to the server: `docker run --rm --entrypoint
        # /bin/iotadb-mint-key <image> <kleis-dir> <tenant> <name> <out-file>` mints a key against the store the
        # server opens, on the host that runs it, without a toolchain and without a second artifact to ship.
        extraContents = [ server.bins.iotadb-mint-key ];
        user = "10001:10001";
        dirs = [ "/data" ];
        env = { IOTADB_DATA_DIR = "/data"; };
        labels."org.opencontainers.image.source" = "https://github.com/webfold-ai/iotadb";
      };
    in {
      packages.${system} = (builtins.removeAttrs p.packages [ "default" ]) // {
        iotadb-server = server.bins.iotadb-server;
        # The mint helper on its own: the same binary the image carries, for a host that runs the store without
        # the image.
        iotadb-mint-key = server.bins.iotadb-mint-key;
        iotadb-server-oci = serverImage.archive;
        iotadb-server-oci-layout = serverImage.layout;
      };
      checks.${system} = lib.mapAttrs' (g: v: lib.nameValuePair "iotadb-${g}" v) checks;
      apps.${system} = p.apps;
      devShells.${system}.default = p.devShell;
    };
}
