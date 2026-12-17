args: let
  m = import ./lib/module.nix args;
  explicit = m.evaluate m.default {
    uploader = {
      enable = true;
      mode = "explicit";
      pushUsers = ["builder"];
      configureHook = true;
      scanner = "nix-path-info";
      rescanInterval = 1;
    };
  };
  socket = explicit.systemd.sockets.stockhouse-push.socketConfig;
  receiver = explicit.systemd.services."stockhouse-push@".serviceConfig;
  file = cfg: m.lib.last (m.lib.splitString " " cfg.systemd.services.stockhouse-uploader.serviceConfig.ExecStart);
in
  assert m.config.services.stockhouse.uploader.mode == "all";
  assert m.config.nix.settings ? post-build-hook;
  assert !(explicit.nix.settings ? post-build-hook);
  assert explicit.users.groups.stockhouse-push.members == ["builder"];
  assert m.lib.elem explicit.services.stockhouse.package explicit.environment.systemPackages;
  assert socket.SocketUser == "root" && socket.SocketGroup == "stockhouse-push" && socket.SocketMode == "0660";
  assert socket.Accept && socket.MaxConnections == 8 && socket.Backlog == 16;
  assert receiver.User == "stockhouse" && receiver.RuntimeMaxSec == 30;
  assert receiver.PrivateNetwork && receiver.RestrictAddressFamilies == ["AF_UNIX"];
  assert receiver.StandardError == "journal";
  assert receiver.ProtectSystem == "strict" && receiver.ReadWritePaths == [explicit.services.stockhouse.uploader.queueDir]; {
    module-push = m.check "module-push" {
      passthru.bloomery = [
        "CLIENT-INTEGRATION-MODULE-031"
        "CLIENT-INTEGRATION-MODULE-032"
        "CLIENT-INTEGRATION-MODULE-033"
        "CLIENT-INTEGRATION-MODULE-034"
        "CLIENT-INTEGRATION-MODULE-035"
      ];
      script = ''
        grep -qx 'kind = "nix-path-info"' ${file m.config}
        grep -qx 'rescan_interval_secs = 3600' ${file m.config}
        grep -qx 'kind = "none"' ${file explicit}
        grep -qx 'rescan_interval_secs = 0' ${file explicit}
      '';
    };
  }
