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
  localIp = lib.head (lib.splitString "/" cfg.address);
  localIp6 = lib.head (lib.splitString "/" cfg.ipv6Address);
  peers = lib.pipe self.nixosConfigurations [
    builtins.attrValues
    (lib.filter (
      host:
      host.config.networking.hostName != config.networking.hostName
      && host.config.sebastianrasor.wireguard.enable
    ))
  ];
  endpointPeers = builtins.filter (
    peer: peer.config.sebastianrasor.wireguard.listenPort != null
  ) peers;
  hasEndpointPeers = endpointPeers != [ ];
  natEnabled = cfg.listenPort != null && (forwardedPorts != [ ] || hasPeerOutboundPorts);
  hasPeerOutboundPorts = builtins.any (
    peer: peer.config.sebastianrasor.wireguard.outboundPorts != [ ]
  ) peers;
  forwardedPorts = lib.concatMap (
    peer:
    let
      peerIp = lib.head (lib.splitString "/" peer.config.sebastianrasor.wireguard.address);
      peerIp6 = lib.head (lib.splitString "/" peer.config.sebastianrasor.wireguard.ipv6Address);
    in
    lib.concatMap (
      fwd:
      let
        destPort = toString (if fwd.destinationPort != null then fwd.destinationPort else fwd.port);
      in
      [
        {
          sourcePort = fwd.port;
          destination = "${peerIp}:${destPort}";
          inherit (fwd) proto;
        }
        {
          sourcePort = fwd.port;
          destination = "[${peerIp6}]:${destPort}";
          inherit (fwd) proto;
        }
      ]
    ) peer.config.sebastianrasor.wireguard.forwardPorts
  ) peers;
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

    domains = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
    };

    forwardPorts = lib.mkOption {
      type = lib.types.listOf (
        lib.types.submodule {
          options = {
            port = lib.mkOption {
              type = lib.types.port;
            };

            destinationPort = lib.mkOption {
              type = lib.types.nullOr lib.types.port;
              default = null;
            };

            proto = lib.mkOption {
              type = lib.types.enum [
                "tcp"
                "udp"
              ];
              default = "tcp";
            };
          };
        }
      );
      default = [ ];
    };

    listenPort = lib.mkOption {
      type = lib.types.nullOr lib.types.port;
      default = null;
    };

    outboundPorts = lib.mkOption {
      type = lib.types.listOf (
        lib.types.submodule {
          options = {
            port = lib.mkOption {
              type = lib.types.port;
            };

            proto = lib.mkOption {
              type = lib.types.enum [
                "tcp"
                "udp"
              ];
              default = "tcp";
            };
          };
        }
      );
      default = [ ];
    };

    externalInterface = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default =
        let
          interfaces = builtins.attrNames config.sebastianrasor.systemd-networkd.interfacesRequiredForOnline;
        in
        if interfaces != [ ] then lib.head interfaces else null;
      description = "External interface for WireGuard NAT forwarding (defaults to the first systemd-networkd interface required for online).";
    };

    routeTable = lib.mkOption {
      type = lib.types.ints.positive;
      default = 1000;
      description = "Policy routing table number used for endpoint peer traffic.";
    };

    publicKey = lib.mkOption {
      type = lib.types.str;
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !natEnabled || cfg.externalInterface != null;
        message = "sebastianrasor.wireguard.externalInterface must be set (or systemd-networkd.interfacesRequiredForOnline non-empty) when WireGuard NAT forwarding is enabled on ${config.networking.hostName}.";
      }
      {
        assertion = builtins.length endpointPeers <= 1;
        message = "sebastianrasor.wireguard supports at most one endpoint peer sharing routeTable (${toString cfg.routeTable}); found ${toString (builtins.length endpointPeers)} on ${config.networking.hostName}.";
      }
    ];
    boot = {
      # WireGuard peers multiplex forwarded WAN ingress over a single outer UDP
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

    networking = {
      firewall = {
        allowedUDPPorts = lib.mkIf (cfg.listenPort != null) [ cfg.listenPort ];
        trustedInterfaces = [ "wg0" ];
      };

      hosts =
        lib.optionalAttrs (cfg.domains != [ ]) {
          "127.0.0.1" = cfg.domains;
          "::1" = cfg.domains;
        }
        // builtins.listToAttrs (
          lib.concatMap (
            peer:
            let
              peerCfg = peer.config.sebastianrasor.wireguard;
              peerIp = lib.head (lib.splitString "/" peerCfg.address);
              peerIp6 = lib.head (lib.splitString "/" peerCfg.ipv6Address);
            in
            lib.optionals (peerCfg.domains != [ ]) [
              (lib.nameValuePair peerIp peerCfg.domains)
              (lib.nameValuePair peerIp6 peerCfg.domains)
            ]
          ) peers
        );

      nat = lib.mkIf (natEnabled && cfg.externalInterface != null) {
        enable = true;
        enableIPv6 = true;
        inherit (cfg) externalInterface;
        internalInterfaces = lib.optional hasPeerOutboundPorts "wg0";
        forwardPorts = forwardedPorts;
        extraCommands = lib.concatMapStrings (
          peer:
          let
            peerIp = lib.head (lib.splitString "/" peer.config.sebastianrasor.wireguard.address);
            peerIp6 = lib.head (lib.splitString "/" peer.config.sebastianrasor.wireguard.ipv6Address);
          in
          lib.concatMapStrings (
            fwd:
            lib.optionalString (fwd.destinationPort != null && fwd.destinationPort != fwd.port) ''
              iptables -w -t filter -A nixos-filter-forward \
                -i ${cfg.externalInterface} -o wg0 -d ${peerIp}/32 -p ${fwd.proto} \
                --dport ${toString fwd.destinationPort} -j ACCEPT
              ip6tables -w -t filter -A nixos-filter-forward \
                -i ${cfg.externalInterface} -o wg0 -d ${peerIp6}/128 -p ${fwd.proto} \
                --dport ${toString fwd.destinationPort} -j ACCEPT
            ''
          ) peer.config.sebastianrasor.wireguard.forwardPorts
        ) peers;
      };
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
            AllowedIPs =
              if peerCfg.listenPort != null then
                [
                  "0.0.0.0/0"
                  "::/0"
                ]
              else
                [
                  "${peerIp}/32"
                  "${peerIp6}/128"
                ];
          }
          // lib.optionalAttrs (peerCfg.listenPort != null) {
            Endpoint = "${peer.config.networking.hostName}.${constants.domain}:${toString peerCfg.listenPort}";
            PersistentKeepalive = 25;
            RouteTable = cfg.routeTable;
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
        routingPolicyRules = lib.optionals hasEndpointPeers (
          [
            {
              From = localIp;
              Table = cfg.routeTable;
            }
            {
              From = localIp6;
              Table = cfg.routeTable;
            }
          ]
          ++ map (out: {
            DestinationPort = out.port;
            Family = "both";
            IPProtocol = out.proto;
            Table = cfg.routeTable;
          }) cfg.outboundPorts
        );
      };
    };
  };
}
