# The test-only bypass is a top-level boolean in the generated sign-in file.
args: let
  m = import ./lib/module.nix args;
  inherit (m) lib evaluate failed;
  inherit (m.variants) authBase;
  default = evaluate m.default authBase;
  enabled = evaluate m.default (lib.recursiveUpdate authBase {
    auth.testOnlyBypassInvalidationGuard = true;
  });
in
  assert failed enabled == [];
  assert !default.services.stockhouse.auth.testOnlyBypassInvalidationGuard; {
    module-auth-invalidation = m.check "module-auth-invalidation" {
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
  }
