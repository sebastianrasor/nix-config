{ constants, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.tailscale;
in
{
  options.sebastianrasor.tailscale = {
    enable = lib.mkEnableOption "Tailscale";

    exitNode = lib.mkEnableOption "Tailscale exit node";

    loginServer = lib.mkOption {
      type = lib.types.str;
      default = "https://headscale.${constants.domain}";
    };

    operator = lib.mkOption {
      type = lib.types.str;
      default = "sebastian";
    };
  };

  config = lib.mkIf cfg.enable {
    sops.secrets."tailscale/authKey" = { };
    networking.firewall.trustedInterfaces = [ config.services.tailscale.interfaceName ];
    services.tailscale = {
      enable = true;
      authKeyFile = config.sops.secrets."tailscale/authKey".path;
      extraDaemonFlags = [ "--encrypt-state=false" ];
      extraUpFlags = [ "--login-server=${cfg.loginServer}" ];
      extraSetFlags = [
        "--operator=${cfg.operator}"
      ]
      ++ lib.optionals cfg.exitNode [ "--advertise-exit-node" ];
      useRoutingFeatures = if cfg.exitNode then "both" else "client";
    };
    sebastianrasor.persistence.files = [ "/var/lib/tailscale/tailscaled.state" ];

    # nixpkgs only emits 50-tailscale when networking.useNetworkd = true, whereas
    # sebastianrasor.systemd-networkd enables systemd.network directly.
    systemd.network.networks."50-tailscale" =
      lib.mkIf (config.systemd.network.enable && !config.networking.useNetworkd)
        {
          matchConfig.Name = config.services.tailscale.interfaceName;
          linkConfig = {
            Unmanaged = true;
            ActivationPolicy = "manual";
          };
        };

    # Self-heal Tailscale's table-52 policy routing rules if a prior networkd
    # reload wiped foreign rules while tailscaled remained active.
    systemd.services.tailscaled-policy-rules = lib.mkIf config.systemd.network.enable {
      description = "Ensure Tailscale policy routing rules remain installed";
      after = [
        "systemd-networkd.service"
        "tailscaled.service"
        "headscale.service"
      ];
      wantedBy = [
        "multi-user.target"
        "systemd-networkd.service"
      ];
      serviceConfig = {
        Type = "oneshot";
      };
      script = ''
        if ${lib.getExe' config.systemd.package "systemctl"} is-active --quiet tailscaled.service \
          && ! ${lib.getExe' pkgs.iproute2 "ip"} -4 rule show | ${lib.getExe pkgs.gnugrep} -qE '(^52[0-9]{2}:|lookup 52)'; then
          echo "Tailscale IPv4 policy routing rules missing; restarting tailscaled.service"
          ${lib.getExe' config.systemd.package "systemctl"} try-restart --no-block tailscaled.service
        fi
      '';
    };
  };
}
