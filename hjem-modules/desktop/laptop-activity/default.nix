{
  constants,
  ...
}:
{
  config,
  lib,
  osConfig ? null,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.laptop-activity;
in
{
  options.sebastianrasor.laptop-activity = {
    enable = lib.mkEnableOption "laptop activity MQTT reporter";

    hostName = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = if osConfig != null then osConfig.networking.hostName else null;
    };

    brokerHost = lib.mkOption {
      type = lib.types.str;
      default = "homeassistant.ts.${constants.domain}";
    };

    idleTimeoutSecs = lib.mkOption {
      type = lib.types.ints.between 10 86400;
      default = 180;
    };
  };

  config = lib.mkIf cfg.enable {
    sebastianrasor.secrets."mqtt/laptopActivity" = { };

    systemd.services.laptop-activity = {
      description = "Report laptop Wayland activity to Home Assistant over MQTT";
      after = [ "graphical-session.target" ];
      partOf = [ "graphical-session.target" ];
      wantedBy = [ "graphical-session.target" ];
      serviceConfig = {
        Type = "simple";
        Restart = "on-failure";
        RestartSec = "5s";
        ExecStart =
          let
            passwordFile = config.sebastianrasor.secrets."mqtt/laptopActivity".path or null;
          in
          assert lib.assertMsg (
            cfg.hostName != null
          ) "sebastianrasor.laptop-activity.hostName must be set when osConfig is unavailable";
          assert lib.assertMsg (passwordFile != null)
            "sebastianrasor.secrets.\"mqtt/laptopActivity\".path must be non-null when laptop-activity is enabled";
          lib.escapeShellArgs [
            (lib.getExe pkgs.laptop-activity)
            "--host-name"
            cfg.hostName
            "--broker-host"
            cfg.brokerHost
            "--password-file"
            passwordFile
            "--idle-timeout-secs"
            (toString cfg.idleTimeoutSecs)
          ];
      };
    };
  };
}
