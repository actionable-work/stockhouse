{
  description = "Stockhouse NixOS module evaluation and VM qualification";

  inputs = {
    stockhouse.url = "path:..";
    nixpkgs.follows = "stockhouse/nixpkgs";
  };

  outputs = {
    stockhouse,
    nixpkgs,
    ...
  }: let
    system = "x86_64-linux";
    pkgs = nixpkgs.legacyPackages.${system};
    modules = stockhouse.nixosModules;
    moduleArgs = {inherit pkgs nixpkgs modules;};
    vmArgs = {
      inherit pkgs;
      module = modules.default;
      uploadFake = stockhouse.packages.${system}.stockhouse-upload-fake;
    };
  in {
    checks.${system} =
      # Keep assertions lazy so profiling a check only evaluates its own cases.
      nixpkgs.lib.genAttrs [
        "module-nixos"
        "module-proxy"
        "module-ingest"
        "module-push"
        "module-auth"
        "module-auth-wrapper"
        "module-upload"
        "module-upload-protocol"
        "module-lease"
      ] (name: (import ./${name}.test.nix moduleArgs).${name})
      // import ./module-auth-invalidation.test.nix moduleArgs
      // import ./vm-proxy.test.nix vmArgs
      // import ./vm-substitution.test.nix vmArgs
      // import ./vm-durability.test.nix vmArgs
      // import ./vm-push.test.nix vmArgs
      // import ./vm-lifecycle.test.nix vmArgs
      // import ./vm-upload.test.nix vmArgs
      // import ./vm-upload-recovery.test.nix vmArgs
      // import ./vm-lease.test.nix vmArgs
      // import ./vm-upload-v2.test.nix vmArgs
      // import ./vm-upload-v2-recovery.test.nix vmArgs
      // import ./vm-upload-v3.test.nix vmArgs
      // import ./vm-upload-v3-recovery.test.nix vmArgs
      // import ./vm-auth-switch.test.nix vmArgs
      // import ./vm-signin.test.nix vmArgs
      // import ./vm-refresh.test.nix vmArgs;
  };
}
