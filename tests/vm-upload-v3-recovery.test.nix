# Recover chunk possession across dropped bodies and uploader restarts.
args:
(import ./lib/vm.nix args).story "upload-v3-recovery" {
  backend = "server";
  passthru.bloomery = [
    "CLIENT-INTEGRATION-VM-039"
    "CLIENT-INTEGRATION-VM-040"
  ];
  script =
    import ./lib/upload-v3.nix {inherit (args) pkgs;}
    + ''
      from collections import Counter

      machine.wait_for_open_port(8486)
      machine.systemctl("stop stockhouse-uploader")
      control("drop-chunks-after-8")
      first = large_path("cut-off", seed=13)
      machine.systemctl("start stockhouse-uploader")
      wait_uploaded(first)
      assert any(line == "POST v3/chunks - dropping" for line in fake_log())
      counts = Counter(row[1] for row in chunk_rows())
      assert len(counts) > 8 and max(counts.values()) <= 2, counts

      machine.systemctl("stop stockhouse-uploader")
      old = len(chunk_rows())
      before = len(fake_log())
      control("drop-chunks-after-8")
      control("hold-dropped-chunks")
      second = large_path("restart", seed=27)
      machine.systemctl("start stockhouse-uploader")
      machine.wait_until_succeeds(f"test $(wc -l < {UPLOAD_STATE}/chunks.log) -ge {old + 8}", timeout=120)
      machine.systemctl("stop stockhouse-uploader")
      prefix = chunk_rows()[old:]
      assert len(prefix) == 8, prefix
      control("hold-dropped-chunks", on=False)
      control("verifying-once")
      control("trace-complete")
      machine.systemctl("start stockhouse-uploader")
      wait_uploaded(second)
      rest = chunk_rows()[old + len(prefix):]
      assert not ({row[1] for row in prefix} & {row[1] for row in rest})
      counts = Counter(row[1] for row in prefix + rest)
      assert len(counts) > 8 and max(counts.values()) <= 2, counts
      log = fake_log()[before:]
      start = next(i for i, line in enumerate(log) if line.startswith("POST v2/status "))
      first_complete = next(i for i, line in enumerate(log) if line.startswith("POST v3/complete/"))
      assert start < first_complete, log

      attempts = [line.split() for line in machine.succeed(f"cat {UPLOAD_STATE}/complete.log").splitlines()]
      assert len(attempts) >= 2, attempts
      first, repeat = attempts[:2]
      assert all(row[0] == first[0] and row[2] == first[2] for row in attempts), attempts
      assert 0.9 <= float(repeat[1]) - float(first[1]) < 5, attempts
      assert " 202 " in log[first_complete], log
      assert not any(line.startswith("POST v3/chunks ") for line in log[first_complete:]), log
    '';
}
