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
        cargoExtraArgs = "--locked -p iotadb-server";
      });
      serverImage = tas-nix.lib.mkOciImage {
        inherit system;
        name = "iotadb-server";
        package = server.bins.iotadb-server;
        exe = "iotadb-server";
        user = "10001:10001";
        dirs = [ "/data" ];
        env = { IOTADB_DATA_DIR = "/data"; IOTADB_BIND = "0.0.0.0"; };
        labels."org.opencontainers.image.source" = "https://github.com/webfold-ai/iotadb";
      };
    in {
      packages.${system} = (builtins.removeAttrs p.packages [ "default" ]) // {
        iotadb-server = server.bins.iotadb-server;
        iotadb-server-oci = serverImage.archive;
        iotadb-server-oci-layout = serverImage.layout;
      };
      checks.${system} = lib.mapAttrs' (g: v: lib.nameValuePair "iotadb-${g}" v) checks;
      apps.${system} = p.apps;
      devShells.${system}.default = p.devShell;
    };
}
