{pkgs}: ''
  import shlex

  def large_path(tag, seed=314159, refs=()):
      source = f"""
  import os, random
  from pathlib import Path
  out = Path(os.environ["out"])
  out.mkdir()
  source = random.Random({seed})
  for index in range(3):
      with (out / f"data-{{index}}").open("wb") as file:
          for _ in range(50):
              file.write(source.randbytes(1024 * 1024))
  (out / "variant").write_text("{tag}\\n" + os.environ["refs"])
  """
      expr = f"""
      derivation {{
        name = "vm-v3-{tag}";
        system = builtins.currentSystem;
        builder = (builtins.storePath "${pkgs.python3}") + "/bin/python3";
        refs = builtins.concatStringsSep " " (map builtins.storePath [ {' '.join(json.dumps(path) for path in refs)} ]);
        args = [ "-c" {json.dumps(source)} ];
      }}
      """
      return machine.succeed("nix-build --no-out-link -E " + shlex.quote(expr)).strip()


  def chunk_rows():
      return [line.split() for line in machine.succeed(f"cat {UPLOAD_STATE}/chunks.log 2>/dev/null || true").splitlines()]
''
