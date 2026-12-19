# Module story for the uploader's protocol selection and transfer limit.
args: let
  m = import ./lib/module.nix args;
  inherit (m) lib evaluate base hasFailure;
  withUpload = uploader: evaluate m.default (lib.recursiveUpdate base {uploader = {backend = "server";} // uploader;});
  configFile = output:
    lib.last (lib.splitString " " output.systemd.services.stockhouse-uploader.serviceConfig.ExecStart);
  explicit = configFile (evaluate m.default m.variants.v2);
  v1 = configFile (evaluate m.default m.variants.v1);
  v3Output = evaluate m.default m.variants.v3;
  v3 = configFile v3Output;
  v3Lease = lib.last (lib.splitString " " v3Output.systemd.services.stockhouse-lease.serviceConfig.ExecStart);
  uploaderFile = configFile (evaluate m.default m.variants.auto);
in {
  module-upload-protocol =
    assert hasFailure (withUpload {maxInflightNars = 0;}) "maxInflightNars";
    assert hasFailure (withUpload {maxInflightNars = 17;}) "maxInflightNars";
    assert !(builtins.tryEval (withUpload {zstdLevel = 20;}).services.stockhouse.uploader.zstdLevel).success;
    assert !(builtins.tryEval (withUpload {protocol = "v4";}).services.stockhouse.uploader.protocol).success;
      m.check "module-upload-protocol" {
        passthru.bloomery = [
          "CLIENT-INTEGRATION-MODULE-027"
          "CLIENT-INTEGRATION-MODULE-028"
        ];
        script = ''
          grep -qx 'zstd_level = 3' ${uploaderFile}
          grep -qx 'zstd_level = 19' ${v3}
          grep -qx 'protocol = "auto"' ${uploaderFile}
          grep -qx 'max_inflight_nars = 4' ${uploaderFile}
          grep -qx 'protocol = "v2"' ${explicit}
          grep -qx 'max_inflight_nars = 16' ${explicit}
          grep -qx 'protocol = "v3"' ${v3}
          grep -qx 'protocol = "v3"' ${v3Lease}
          grep -qx 'protocol = "v1"' ${v1}
          grep -qx 'max_inflight_nars = 1' ${v1}
        '';
      };
}
