_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.systemd-networkd;
in
{
  options.sebastianrasor.systemd-networkd = {
    enable = lib.mkEnableOption "systemd-networkd";

    interfacesRequiredForOnline = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.network = {
      enable = true;
      # Preserve foreign policy routing rules and routes installed by tailscaled
      # (routing table 52) across systemd-networkd reloads and restarts.
      config.networkConfig = {
        ManageForeignRoutes = false;
        ManageForeignRoutingPolicyRules = false;
      };
      networks =
        let
          sharedConfig = {
            networkConfig.DHCP = "yes";
          };
        in
        {
          "99-ether" = sharedConfig // {
            linkConfig.RequiredForOnline = "no";
            matchConfig.Type = "ether";
          };
        }
        // lib.mapAttrs' (
          name: value:
          lib.nameValuePair "10-${name}-required-for-online" (
            sharedConfig
            // {
              linkConfig.RequiredForOnline = value;
              matchConfig.Name = name;
            }
          )
        ) cfg.interfacesRequiredForOnline;
    };
    networking.useDHCP = false;
  };
}
