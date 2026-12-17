args:
(import ./lib/vm.nix args).story "push" {
  passthru.bloomery = [
    "CLIENT-INTEGRATION-VM-043"
    "CLIENT-INTEGRATION-VM-044"
    "CLIENT-INGEST-PUSH-001"
    "CLIENT-INGEST-PUSH-009"
    "CLIENT-INTEGRATION-MODULE-036"
  ];
  extraModules = [
    {
      users.users.builder.isNormalUser = true;
      users.users.outsider.isNormalUser = true;
      services.stockhouse.uploader = {
        mode = "explicit";
        pushUsers = ["builder"];
        rescanInterval = 1;
      };
    }
  ];
  script = ''
    machine.wait_for_unit("stockhouse-push.socket")
    receiver = "stockhouse-push@probe.service"
    assert machine.succeed(f"systemctl show {receiver} -p MemoryMax --value").strip() == str(32 * 1024 * 1024)
    assert machine.succeed(f"systemctl show {receiver} -p TasksMax --value").strip() == "4"
    machine.fail("grep -E '^[[:space:]]*post-build-hook[[:space:]]*=' /etc/nix/nix.conf")
    selected = build("selected")
    ignored = build("ignored")
    machine.succeed(f"touch {QUEUE}/overflow")
    machine.systemctl("restart stockhouse-uploader")
    machine.fail("su - builder -c 'stockhouse push /tmp/result'")
    machine.fail(f"su - outsider -c 'stockhouse push {ignored}'")
    machine.fail(f"su - builder -c 'touch {QUEUE}/pending/forged'")
    machine.fail(f"su - builder -c 'echo broken > {QUEUE}/LIMITS'")
    machine.succeed(f"su - builder -c 'echo {selected} | stockhouse push {selected} --stdin'")
    wait_uploaded(selected)
    machine.succeed(f"su - builder -c 'stockhouse push {selected}'")
    machine.fail("su - builder -c 'stockhouse push /nix/store/00000000000000000000000000000000-missing'")
    uid = machine.succeed("id -u builder").strip()
    machine.succeed("journalctl --sync")
    audit = machine.succeed("journalctl -b -o cat --no-pager -u 'stockhouse-push@*.service' | grep '^push uid='")
    assert sorted(audit.splitlines()) == [
        f"push uid={uid} entries=1 outcome=accepted",
        f"push uid={uid} entries=1 outcome=rejected",
        f"push uid={uid} entries=2 outcome=accepted",
    ], audit
    machine.succeed(f"test -f {QUEUE}/overflow")
    for subdir in ["pending", "done", "failed"]:
        machine.fail(f"test -e {QUEUE}/{subdir}/{store_hash(ignored)}.json")
  '';
}
