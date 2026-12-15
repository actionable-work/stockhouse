args: let
  m = import ./lib/module.nix args;
  inherit (args.nixpkgs) lib;
  validate = name: settings:
    builtins.addErrorContext "evaluating Stockhouse variant ${name}" (let
      cfg =
        (lib.nixosSystem {
          modules = [
            m.default
            # Share one package set across all container evaluations.
            args.nixpkgs.nixosModules.readOnlyPkgs
            {
              nixpkgs.pkgs = args.pkgs;
              boot.isContainer = true;
              system.stateVersion = "25.11";
              services.stockhouse = settings;
            }
          ];
        }).config;
      failures = m.failed cfg;
      units = lib.filterAttrs (unit: _: lib.hasPrefix "stockhouse-" unit) cfg.systemd.units;
    in
      assert lib.assertMsg (failures == []) (lib.concatStringsSep "\n" failures);
      assert units ? "stockhouse-proxy.service";
        builtins.deepSeq cfg.warnings (builtins.deepSeq (lib.mapAttrsToList (_: unit: unit.text) units) true));
in {
  module-nixos = assert lib.all (name: validate name m.variants.${name}) (builtins.attrNames m.variants);
    m.check "module-nixos" {
      passthru.bloomery = ["CLIENT-INTEGRATION-MODULE-029"];
    };
}
