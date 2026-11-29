# Protocol v3 transfer through a body cap, content reuse and v2 fallback.
args:
(import ./lib/vm.nix args).story "upload-v3" {
  backend = "server";
  passthru.bloomery = [
    "CLIENT-INTEGRATION-VM-036"
    "CLIENT-INTEGRATION-VM-037"
    "CLIENT-INTEGRATION-VM-038"
  ];
  script =
    import ./lib/upload-v3.nix {inherit (args) pkgs;}
    + ''
      machine.wait_for_open_port(8486)
      machine.systemctl("stop stockhouse-uploader")
      machine.succeed(f"echo 100000000 > {UPLOAD_STATE}/control/body-cap")
      refs = [build(f"ref-{i}") for i in range(20)]
      first = large_path("original", refs=refs)
      for path in refs:
          machine.succeed(f"rm -f {QUEUE}/pending/{store_hash(path)}.json")
      before = len(fake_log())
      machine.systemctl("start stockhouse-uploader")
      wait_uploaded(first)
      log = fake_log()[before:]
      assert sum(line == "GET protocol - 200" for line in log) == 1, log
      for route in ["v2/declare", "v2/publish", "v3/nars", "v3/chunks/missing", "v3/chunks", "v3/complete/"]:
          assert any(line.startswith("POST " + route) for line in log), (route, log)
      assert not any(" 413" in line for line in log), log
      for line in log:
          for field in line.split():
              if field.startswith("bytes="):
                  assert int(field.split("=")[1]) <= 32 * 1024 * 1024, line
      served = [line.split()[3] for line in log if line.startswith("ENTRY v2/publish ") and line.endswith(" published")]
      assert set(served) == {store_hash(path) for path in refs + [first]}, served
      assert sum(line.startswith("ENTRY v3/nars ") and line.endswith(" verified") for line in log) == len(refs)
      original = chunk_rows()
      assert sum(int(row[3]) for row in original) >= 150 * 1024 * 1024

      changed = large_path("changed", refs=refs)
      wait_uploaded(changed)
      sent = chunk_rows()[len(original):]
      assert 1 <= len(sent) <= 3, sent
      assert sum(int(row[3]) for row in sent) < 1024 * 1024, sent
      assert not ({row[1] for row in original} & {row[1] for row in sent})

      machine.systemctl("stop stockhouse-uploader")
      control("v2-only")
      before = len(fake_log())
      path = build("v2-fallback")
      machine.systemctl("start stockhouse-uploader")
      wait_uploaded(path)
      log = fake_log()[before:]
      assert "GET protocol - 200" in log, log
      assert any(line.startswith("PUT v2/nar/") for line in log), log
      assert not any(line.startswith("POST v3/") for line in log), log
    '';
}
