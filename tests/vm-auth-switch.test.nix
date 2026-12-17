args: let
  inherit (args) pkgs module;
  inherit (import ./lib/vm.nix args) authSettings;
in {
  vm-auth-switch = pkgs.testers.runNixOSTest {
    name = "stockhouse-vm-auth-switch";
    nodes.machine = {
      imports = [module];
      # Reproduce a switch where the global tmpfiles pass has not run yet.
      systemd.services.systemd-tmpfiles-resetup.unitConfig.ConditionPathExists = "/run/allow-tmpfiles-resetup";
      specialisation = {
        wrapper.configuration.services.stockhouse = pkgs.lib.recursiveUpdate authSettings {
          auth.store = {
            directory = "/srv/stockhouse/auth";
            mode = "file";
          };
        };
        services.configuration.services.stockhouse = pkgs.lib.recursiveUpdate authSettings {
          proxy.enable = true;
          uploader = {
            enable = true;
            backend = "server";
            scanner = "none";
          };
          lease.enable = false;
        };
      };
    };
    passthru.bloomery = [
      "CLIENT-INTEGRATION-VM-041"
      "CLIENT-INTEGRATION-VM-042"
    ];
    testScript = ''
      import json

      machine.wait_for_unit("multi-user.target")
      base = machine.succeed("readlink -f /run/current-system").strip()
      machine.fail("command -v stockhouse-auth")

      with subtest("VM-042 wrapper is the first consumer"):
          machine.succeed(f"{base}/specialisation/wrapper/bin/switch-to-configuration test")
          machine.succeed("test ! -e /srv/stockhouse/auth")
          code, output = machine.execute("stockhouse-auth status")
          assert code == 1, output
          status = json.loads(output)
          assert status["signed_in"] is False and not status.get("error"), status
          assert machine.succeed("stat -c '%a %U:%G' /srv/stockhouse/auth").strip() == "700 stockhouse:stockhouse"
          machine.succeed(f"{base}/bin/switch-to-configuration test")

      with subtest("VM-041 live activation starts both services on the first attempt"):
          machine.succeed("test ! -e /var/lib/stockhouse/auth")
          machine.succeed(f"{base}/specialisation/services/bin/switch-to-configuration test")
          for unit in ("stockhouse-proxy.service", "stockhouse-uploader.service"):
              machine.wait_for_unit(unit)
              assert machine.succeed(f"systemctl show -p NRestarts --value {unit}").strip() == "0"
          assert machine.succeed("stat -c '%a %U:%G' /var/lib/stockhouse/auth").strip() == "700 stockhouse:stockhouse"
    '';
  };
}
