_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.rtl-tcp;
in
{
  options.sebastianrasor.rtl-tcp = {
    enable = lib.mkEnableOption "rtl_tcp";

    host = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = "IP address on which rtl_tcp listens.";
    };
  };

  config = lib.mkIf cfg.enable {
    hardware.rtl-sdr.enable = true;
    systemd.services.rtl-tcp = {
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      description = "rtl_tcp service (for rtlamr)";
      serviceConfig = {
        DynamicUser = true;
        SupplementaryGroups = [ "plugdev" ];
        ExecStart = lib.escapeShellArgs [
          (lib.getExe' pkgs.rtl-sdr "rtl_tcp")
          "-a"
          cfg.host
        ];
        Restart = "on-failure";
        KillMode = "control-group";
        DevicePolicy = "closed";
        DeviceAllow = [ "char-usb_device rw" ];
        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        AmbientCapabilities = "";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_NETLINK"
          "AF_UNIX"
        ];
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" ];
      };
    };
  };
}
