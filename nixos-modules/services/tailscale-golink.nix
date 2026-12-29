{ constants, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.tailscale-golink;
  dataDir = "/var/lib/golink";
in
{
  options.sebastianrasor.tailscale-golink = {
    enable = lib.mkEnableOption "tailscale-golink";
  };

  config = lib.mkIf cfg.enable {
    users.groups.golink = { };
    users.users.golink = {
      home = dataDir;
      createHome = true;
      group = "golink";
      isSystemUser = true;
    };

    systemd.services.golink = {
      after = [
        "network-online.target"
      ]
      ++ lib.optionals config.sebastianrasor.headscale.enable [
        "headscale.service"
        "nginx.service"
      ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      unitConfig.RequiresMountsFor = [ dataDir ];
      # golink only accepts TS_AUTHKEY via environment (no --authkey-file flag).
      script = ''
        export TS_AUTHKEY="$(head -n1 "$CREDENTIALS_DIRECTORY/authKey")"
        exec ${lib.getExe pkgs.golink} \
          --sqlitedb ${dataDir}/golink.db \
          --control-url https://headscale.${constants.domain}
      '';
      serviceConfig = {
        User = "golink";
        Group = "golink";
        StateDirectory = "golink";
        StateDirectoryMode = "0750";
        LoadCredential = [
          "authKey:${config.sops.secrets."tailscale/authKey".path}"
        ];
        Restart = "always";
        RestartSec = "15";
        WorkingDirectory = dataDir;
        NoNewPrivileges = true;
        CapabilityBoundingSet = "";
        AmbientCapabilities = "";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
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
        UMask = "0077";
      };
    };

    sebastianrasor = {
      deploy.rollback.statefulUnits = [ { unit = "golink.service"; } ];

      persistence.directories = [
        {
          directory = dataDir;
          user = "golink";
          group = "golink";
          mode = "0750";
        }
      ];
    };

    sops.secrets."tailscale/authKey" = { };
  };
}
