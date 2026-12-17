# Every entry is a positive module story, also evaluated on a NixOS host.
{
  lib,
  base,
}: let
  inherit (lib) recursiveUpdate;
  upload = options: recursiveUpdate base {uploader = {backend = "server";} // options;};
  authBase = recursiveUpdate base {
    proxy.private = {
      url = "https://cache.example.invalid/t/1/";
      credentialFile = null;
    };
    auth = {
      enable = true;
      server = "https://example.invalid/";
      endpoints = {
        authorization = "https://example.invalid/oauth/authorize";
        token = "https://example.invalid/oauth/token";
        deviceAuthorization = "https://example.invalid/oauth/device";
        revocation = "https://example.invalid/oauth/revoke";
      };
      clientId = "stockhouse-cli";
      scopes = ["cache:read" "cache:write"];
    };
  };
  server = recursiveUpdate base {
    uploader = {
      backend = "server";
      backoffBase = 2;
      backoffMax = 30;
    };
    lease.extraSlots = [
      {
        slot = 3;
        path = "/nix/var/nix/profiles/per-user/root/profile";
      }
    ];
  };
  wrapper = recursiveUpdate base {
    proxy.private = {
      url = "https://cache.example.invalid/t/1/";
      credentialFile = null;
    };
    auth = {
      enable = true;
      server = "https://example.invalid/";
      endpoints = lib.genAttrs ["authorization" "token" "deviceAuthorization" "revocation"] (n: "https://example.invalid/oauth/${n}");
      clientId = "stockhouse-cli";
      scopes = ["cache:read"];
    };
  };
in {
  inherit base server authBase wrapper;
  ipv6 = recursiveUpdate base {proxy.address = "::1";};
  file = recursiveUpdate authBase {auth.store.mode = "file";};
  noKey = recursiveUpdate wrapper {auth.store.createKey = false;};
  localAuth = recursiveUpdate authBase {
    auth.server = "http://[::1]:8486/";
    auth.endpoints = lib.genAttrs ["authorization" "token" "deviceAuthorization" "revocation"] (n: "http://[::1]:8486/${n}");
    proxy.private.url = "http://127.0.0.1:8486/t/1/";
  };
  signedIn = recursiveUpdate server {
    inherit (authBase) auth;
    proxy.private.credentialFile = null;
  };
  localUpload = recursiveUpdate server {proxy.private.url = "http://127.0.0.1:8486/t/1/";};
  shortTtl = recursiveUpdate server {proxy.narinfoCacheNegativeTtl = 5;};
  disabled = recursiveUpdate server {uploader.enable = false;};
  copy = recursiveUpdate base {
    uploader = {
      queueDir = "/srv/stockhouse/queue";
      backend = "nix-copy";
      nixCopyDestination = "file:///srv/cache";
    };
  };
  leaseV1 = recursiveUpdate server {uploader.protocol = "v1";};
  leaseV2 = recursiveUpdate server {uploader.protocol = "v2";};
  auto = upload {};
  v1 = upload {
    protocol = "v1";
    maxInflightNars = 1;
  };
  v2 = upload {
    protocol = "v2";
    maxInflightNars = 16;
  };
  v3 = upload {
    zstdLevel = 19;
    protocol = "v3";
  };
}
