{
  constants,
  self,
  ...
}:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.wireguard;
  peers = lib.pipe self.nixosConfigurations [
    builtins.attrValues
    (lib.filter (
      host:
      host.config.networking.hostName != config.networking.hostName
      && host.config.sebastianrasor.wireguard.enable
    ))
  ];
in
{
  options.sebastianrasor.wireguard = {
    enable = lib.mkEnableOption "WireGuard";

    address = lib.mkOption {
      type = lib.types.str;
    };

    ipv6Address = lib.mkOption {
      type = lib.types.str;
    };

    listenPort = lib.mkOption {
      type = lib.types.nullOr lib.types.port;
      default = null;
    };

    publicKey = lib.mkOption {
      type = lib.types.str;
    };
  };

  config = lib.mkIf cfg.enable {
    boot = {
      # WireGuard peers multiplex edge-to-origin traffic over a single outer UDP
      # 5-tuple; use BBR so non-congestion transit LAG/ECMP packet loss does not
      # collapse inner TCP throughput across carbon <-> nephele.
      kernel.sysctl = {
        "net.ipv4.ip_nonlocal_bind" = true;
        "net.ipv4.tcp_congestion_control" = "bbr";
        "net.ipv6.ip_nonlocal_bind" = true;
      };
      kernelModules = [ "tcp_bbr" ];
    };

    sops.secrets."wireguard/privateKeys/${config.networking.hostName}" =
      lib.mkIf config.sebastianrasor.secrets.enable
        {
          owner = "systemd-network";
        };

    networking.firewall = {
      allowedUDPPorts = lib.mkIf (cfg.listenPort != null) [ cfg.listenPort ];
      trustedInterfaces = [ "wg0" ];
    };

    systemd.network = {
      netdevs."50-wg0" = {
        netdevConfig = {
          Kind = "wireguard";
          Name = "wg0";
        };
        wireguardConfig =
          lib.optionalAttrs (cfg.listenPort != null) {
            ListenPort = cfg.listenPort;
          }
          // lib.optionalAttrs config.sebastianrasor.secrets.enable {
            PrivateKeyFile = config.sops.secrets."wireguard/privateKeys/${config.networking.hostName}".path;
          };
        wireguardPeers = map (
          peer:
          let
            peerCfg = peer.config.sebastianrasor.wireguard;
            peerIp = lib.head (lib.splitString "/" peerCfg.address);
            peerIp6 = lib.head (lib.splitString "/" peerCfg.ipv6Address);
          in
          {
            PublicKey = peerCfg.publicKey;
            AllowedIPs = [
              "${peerIp}/32"
              "${peerIp6}/128"
            ];
          }
          // lib.optionalAttrs (peerCfg.listenPort != null) {
            Endpoint = "${peer.config.networking.hostName}.${constants.domain}:${toString peerCfg.listenPort}";
            PersistentKeepalive = 25;
          }
        ) peers;
      };

      networks."50-wg0" = {
        matchConfig.Name = "wg0";
        address = [
          cfg.address
          cfg.ipv6Address
        ];
        networkConfig.ConfigureWithoutCarrier = true;
        linkConfig.RequiredForOnline = "no";
      };
    };
  };
}
