# Optional sign-in settings in generated TOML and consuming units.
args: let
  m = import ./lib/module.nix args;
  inherit (m) lib evaluate failed;
  inherit (m.variants) authBase;
  default = evaluate m.default authBase;
  enabled = evaluate m.default (lib.recursiveUpdate authBase {
    auth.testOnlyBypassInvalidationGuard = true;
  });
  inherit (m.variants) signedIn;
  path = "/run/keys/stockhouse-machine";
  withSecret = file:
    m.evaluate m.default (signedIn
      // {
        auth = (removeAttrs signedIn.auth ["scopes"]) // {clientSecretFile = file;};
        lease.enable = true;
      });
  machine = withSecret path;
  checks = name: let
    unit = machine.systemd.services."stockhouse-${name}".unitConfig;
  in
    unit.AssertPathExists == path && unit.RequiresMountsFor == [path];
in {
  module-auth-invalidation =
    assert failed enabled == [];
    assert !default.services.stockhouse.auth.testOnlyBypassInvalidationGuard;
      m.check "module-auth-invalidation" {
        passthru.bloomery = ["CLIENT-INTEGRATION-MODULE-030"];
        script = ''
          ${args.pkgs.python3}/bin/python3 - ${default.services.stockhouse.auth.configFile} ${enabled.services.stockhouse.auth.configFile} <<'PY'
          import sys, tomllib
          default, enabled = (tomllib.load(open(p, "rb")) for p in sys.argv[1:])
          assert default["test_only_bypass_invalidation_guard"] is False
          assert enabled["test_only_bypass_invalidation_guard"] is True
          PY
        '';
      };
  module-auth-machine =
    assert m.failed machine == [];
    assert default.services.stockhouse.auth.clientSecretFile == null;
    assert m.lib.all checks ["proxy" "uploader" "lease"];
    assert m.lib.all (file: m.hasFailure (withSecret file) "clientSecretFile") ["relative" "/nix/store/key" "/nix//store/key" "/run/../key"];
      m.check "module-auth-machine" {
        passthru.bloomery = [
          "CLIENT-CREDS-MACHINE-014"
          "CLIENT-CREDS-MACHINE-015"
          "CLIENT-CREDS-MACHINE-016"
          "CLIENT-CREDS-MACHINE-017"
        ];
        script = ''
          ${args.pkgs.python3}/bin/python3 - ${default.services.stockhouse.auth.configFile} ${machine.services.stockhouse.auth.configFile} <<'PY'
          import sys, tomllib
          default, machine = (tomllib.load(open(p, "rb")) for p in sys.argv[1:])
          assert "client_secret_file" not in default
          assert machine["client_secret_file"] == "${path}"
          assert machine["scopes"] == ["cache:read", "cache:write"]
          PY
        '';
      };
}
