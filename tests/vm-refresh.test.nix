# VM story: refresh across expiry while the proxy serves and several sign-in
# processes refresh at once, with no refresh token ever reused; a revoked
# grant is a 503, never a miss, and signing in again substitutes at once.
args:
(import ./lib/vm.nix args).story "refresh" {
  signIn = true;
  passthru.bloomery = [
    "CLIENT-INTEGRATION-VM-015"
    "CLIENT-INTEGRATION-VM-016"
    "CLIENT-INTEGRATION-MODULE-026"
  ];
  script = ''
    # The nix-copy uploader would re-substitute deleted fixture paths.
    machine.systemctl("stop stockhouse-uploader")
    machine.wait_for_unit("stockhouse-vm-fake.service")
    machine.wait_for_open_port(8486)
    fake("/__fake/config?lifetime=70")
    served = fixture("served")
    hidden = fixture("hidden")
    device_login()
    narinfo = f"/{store_hash(served)}.narinfo"
    assert http_code(narinfo) == "200"

    def advance_to(timestamp):
        # The fake and all clients share this VM clock. Cross the actual
        # token deadline without waiting through its lifetime in real time.
        machine.succeed(f"date -s @{int(timestamp) + 1}")

    with subtest("VM-015 refresh across expiry is serialized"):
        initial = fake()
        # Enter the 60-second refresh window while the token is still valid.
        advance_to(initial["access_expires"] - 60)
        assert http_code(narinfo) == "200"
        state = fake()
        assert state["refreshes"] > initial["refreshes"]
        advance_to(initial["access_expires"])
        assert http_code(narinfo) == "200"

        # Race four independent refresh processes with private lookups at
        # expiry. Join every process and check every response in each round.
        for _ in range(2):
            first = fake()
            advance_to(first["access_expires"])
            machine.succeed(
                "pids=; for i in 1 2 3 4; do "
                "stockhouse-auth refresh >/dev/null & pids=\"$pids $!\"; "
                f"( test \"$(curl -s -o /dev/null -w '%{{http_code}}' {PROXY}{narinfo})\" = 200 ) & "
                "pids=\"$pids $!\"; done; "
                "for pid in $pids; do wait $pid || exit 1; done",
                timeout=60,
            )
            state = fake()
            assert state["reuse"] == [] and state["overlaps"] == []
            assert state["refresh"] != first["refresh"]
            assert state["refreshes"] > first["refreshes"]
        assert signed_in()

    with subtest("VM-016 a revoked grant is a 503, not a miss"):
        signed_out = "journalctl -u stockhouse-proxy | grep -c 'private credential signed-out' || true"
        before = int(machine.succeed(signed_out).strip())
        fake("/__fake/revoke")
        assert http_code(narinfo) == "503"
        # The next refresh must observe the revocation even for a young token.
        advance_to(state["access_expires"])
        machine.wait_until_succeeds(
            f"curl -s -o /dev/null {PROXY}{narinfo}; test $({signed_out}) -gt {before}",
            timeout=180,
        )
        assert not signed_in()
        assert http_code(f"/{store_hash(hidden)}.narinfo") == "503"
        machine.fail(f"nix-store --check-validity {hidden}")
        code, out = machine.execute(f"nix-store -v --option download-attempts 1 --max-jobs 0 --realise {hidden} 2>&1")
        assert code != 0 and "503" in out, out
        # MODULE-026: while the proxy answers 503, a local build still succeeds.
        expr = 'derivation { name = "vm-fallback"; system = builtins.currentSystem; builder = "/bin/sh"; args = [ "-c" "echo fallback > $out" ]; }'
        machine.succeed(f"nix-build --option download-attempts 1 --no-out-link -E '{expr}'")
        device_login()
        machine.succeed(f"nix-store --max-jobs 0 --realise {hidden}")
  '';
}
