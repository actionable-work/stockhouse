# Shared helpers for the module evaluation stories: evaluate the client module
# without a VM and expose the generated units, configuration and assertions.
{
  pkgs,
  modules,
  ...
}: let
  inherit (pkgs) lib;
  key = "stockhouse-vm-fixture-1:UpT9w0BGYiXPBfpdNiWwBf1b3LAwvtjoUHLlbFaOM3E=";
  # Exercise Stockhouse's real options and assertions without evaluating a
  # whole NixOS host for each settings variant. module-nixos checks valid variants on NixOS.
  inherit (lib) mkOption types;
  unit = types.submodule {
    freeformType = types.attrsOf types.anything;
    options = lib.genAttrs ["wantedBy" "requiredBy" "before"] (_:
      mkOption {
        type = types.listOf types.str;
        default = [];
      });
  };
  hostOptions = {
    assertions = mkOption {type = types.listOf types.attrs;};
    environment.systemPackages = mkOption {type = types.listOf types.package;};
    nix.package = mkOption {default = pkgs.nix;};
    nix.settings = mkOption {type = types.attrsOf types.anything;};
    system.activationScripts = mkOption {type = types.attrsOf types.attrs;};
    systemd = {
      package = mkOption {default = pkgs.systemd;};
      services = mkOption {type = types.attrsOf unit;};
      sockets = mkOption {type = types.attrsOf unit;};
      timers = mkOption {type = types.attrsOf unit;};
      tmpfiles.rules = mkOption {type = types.listOf types.str;};
    };
    users.groups = mkOption {type = types.attrsOf types.attrs;};
    users.users = mkOption {type = types.attrsOf types.attrs;};
  };
  evaluate = module: settings:
    (lib.evalModules {
      specialArgs = {inherit pkgs;};
      modules = [
        module
        {options = hostOptions;}
        {services.stockhouse = settings;}
      ];
    })
    .config;
  base = {
    proxy = {
      enable = true;
      private = {
        url = "https://cache.example.invalid/org/";
        trustedKeys = [key];
        credentialFile = "/run/keys/stockhouse-private";
      };
      public = {
        url = "https://cache.nixos.org/";
        trustedKeys = ["cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="];
      };
    };
    uploader.enable = true;
  };
  config = evaluate modules.default base;
  failed = cfg: map (a: a.message) (lib.filter (a: !a.assertion) cfg.assertions);
  proxy = config.systemd.services.stockhouse-proxy.serviceConfig;
in {
  inherit lib key evaluate base config failed proxy;
  variants = import ./variants.nix {inherit lib base;};
  client = evaluate modules.client base;
  default = modules.default;
  uploader = config.systemd.services.stockhouse-uploader.serviceConfig;
  configFile = lib.last (lib.splitString " " proxy.ExecStart);
  withTier = tier: lib.recursiveUpdate base {proxy.private = tier;};
  hasFailure = cfg: fragment: lib.any (lib.hasInfix fragment) (failed cfg);
  # A check derivation that exists only once the evaluation asserts held.
  check = name: {
    passthru,
    script ? "",
  }:
    pkgs.runCommand "stockhouse-${name}" {inherit passthru;} ''
      ${script}
      mkdir "$out"
    '';
}
