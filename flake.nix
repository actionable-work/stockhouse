{
  description = "Stockhouse: the open-source Linux cache client and NixOS module";

  inputs = {
    bloomery.url = "github:actionable-work/bloomery";
    nixpkgs.follows = "bloomery/nixpkgs";
  };

  outputs = inputs @ {
    self,
    nixpkgs,
    bloomery,
    ...
  }: let
    # Only x86_64-linux NixOS is supported and VM-qualified.
    systems = ["x86_64-linux"];
    tests = (import ./tests/flake.nix).outputs {
      inherit nixpkgs;
      stockhouse = self;
    };
    module = import ./nix/module.nix {
      defaultPackage = pkgs: self.packages.${pkgs.stdenv.hostPlatform.system}.stockhouse;
    };
  in
    bloomery.mkFlake {
      inherit nixpkgs systems;
      root = ./.;
      # Configured subflakes receive the live parent without another input pin.
      self.inputs = inputs // {stockhouse = self;};
      extraOutputs = {eachSystem, ...}: {
        # Bloomery profiles project checks individually only via extraOutputs.
        checks = eachSystem (system:
          nixpkgs.lib.mapAttrs' (name: nixpkgs.lib.nameValuePair "tests:${name}")
          tests.checks.${system});
        nixosModules = {
          default = module;
          client = module;
        };
      };
    };
}
