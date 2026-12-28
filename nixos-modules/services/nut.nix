_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.nut;
in
{
  options.sebastianrasor.nut = {
    enable = lib.mkEnableOption "Network UPS Tools";

    listenAddresses = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "127.0.0.1" ];
      description = "Addresses on which upsd listens.";
    };

    upsmonPasswordFile = lib.mkOption {
      type = lib.types.str;
      description = "Path to the password file for the primary upsmon user (for example, a sops.secrets path).";
    };

    homeassistantPasswordFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional path to the password file for the secondary homeassistant upsmon user.";
    };
  };

  config = lib.mkIf cfg.enable {
    power.ups = {
      enable = true;
      openFirewall = false;
      mode = "netserver";
      ups.ups1 = {
        driver = "usbhid-ups";
        port = "auto";
      };
      upsd.listen = map (address: { inherit address; }) cfg.listenAddresses;
      users = {
        upsmon = {
          upsmon = "primary";
          passwordFile = cfg.upsmonPasswordFile;
        };
      }
      // lib.optionalAttrs (cfg.homeassistantPasswordFile != null) {
        homeassistant = {
          upsmon = "secondary";
          passwordFile = cfg.homeassistantPasswordFile;
        };
      };
      upsmon.monitor.ups1.user = "upsmon";
    };
  };
}
