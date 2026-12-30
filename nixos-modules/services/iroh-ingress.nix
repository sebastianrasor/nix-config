{
  constants,
  self ? null,
  ...
}:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.iroh-ingress;
  jsonFormat = pkgs.formats.json { };

  allHosts = if self != null then builtins.attrValues self.nixosConfigurations else [ ];

  publicDomainsOf =
    proxies:
    lib.pipe proxies [
      builtins.attrValues
      (lib.filter (p: p.public))
      (lib.concatMap (p: [ p.domain ] ++ p.aliases))
      lib.unique
    ];

  hostPublicDomains = host: publicDomainsOf (host.config.sebastianrasor.reverse-proxy.proxies or { });
  localPublicDomains = publicDomainsOf (config.sebastianrasor.reverse-proxy.proxies or { });

  edgeHosts = lib.filter (
    host: host.config.sebastianrasor.iroh-ingress.edge.enable or false
  ) allHosts;
  originHosts = lib.filter (
    host: (host.config.sebastianrasor.reverse-proxy.enable or false) && hostPublicDomains host != [ ]
  ) allHosts;

  allPublicDomains = lib.concatMap hostPublicDomains originHosts;
  originsMissingEndpointId = lib.filter (
    host: (host.config.sebastianrasor.deploy.iroh.endpointId or null) == null
  ) originHosts;
  peerHasHeadscale = builtins.any (
    host: host.config.sebastianrasor.headscale.enable or false
  ) originHosts;

  secretKeyPath =
    if cfg.secretKeyFile != null then
      "${cfg.secretKeyFile}"
    else
      config.sops.secrets."deploy/irohKeys/${config.networking.hostName}".path;

  edgeSettings = {
    http_listen = [
      "0.0.0.0:${toString cfg.edge.httpPort}"
      "[::]:${toString cfg.edge.httpPort}"
    ];
    https_listen = [
      "0.0.0.0:${toString cfg.edge.httpsPort}"
      "[::]:${toString cfg.edge.httpsPort}"
    ];
    quic_port = cfg.edge.quicPort;
    max_connections = cfg.edge.maxConnections;
    max_handshakes = cfg.edge.maxHandshakes;
    handshake_timeout_ms = cfg.edge.handshakeTimeoutMs;
    idle_timeout_secs = cfg.edge.idleTimeoutSecs;
    origins = map (host: {
      name = host.config.networking.hostName;
      endpoint_id = host.config.sebastianrasor.deploy.iroh.endpointId;
      domains = hostPublicDomains host;
    }) originHosts;
  };

  rawEdgeConfig = jsonFormat.generate "iroh-ingress-edge-raw.json" edgeSettings;
  checkedEdgeConfig = pkgs.runCommand "iroh-ingress-edge.json" { } ''
    ${lib.getExe cfg.package} check-edge --config ${rawEdgeConfig}
    cp ${rawEdgeConfig} "$out"
  '';

  edgeHost = lib.head edgeHosts;
  originSettings = {
    edge_endpoint_id = edgeHost.config.sebastianrasor.deploy.iroh.endpointId;
    edge_endpoint = "${edgeHost.config.networking.hostName}.${constants.domain}:${toString edgeHost.config.sebastianrasor.iroh-ingress.edge.quicPort}";
    backend_addr = "127.0.0.1:${toString config.sebastianrasor.reverse-proxy.proxyProtocolPort}";
    backend_connect_timeout_ms = cfg.origin.backendConnectTimeoutMs;
    max_connections = cfg.origin.maxConnections;
    idle_timeout_secs = cfg.origin.idleTimeoutSecs;
  };

  rawOriginConfig = jsonFormat.generate "iroh-ingress-origin-raw.json" originSettings;
  checkedOriginConfig = pkgs.runCommand "iroh-ingress-origin.json" { } ''
    ${lib.getExe cfg.package} check-origin --config ${rawOriginConfig}
    cp ${rawOriginConfig} "$out"
  '';

  commonHardening = {
    DynamicUser = true;
    Environment = [ "IROH_INGRESS_SECRET_KEY_FILE=%d/irohSecretKey" ];
    LimitNOFILE = 65536;
    LoadCredential = [ "irohSecretKey:${secretKeyPath}" ];
    LockPersonality = true;
    MemoryDenyWriteExecute = true;
    NoNewPrivileges = true;
    NotifyAccess = "main";
    PrivateDevices = true;
    PrivateTmp = true;
    ProtectClock = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectHostname = true;
    ProtectKernelLogs = true;
    ProtectKernelModules = true;
    ProtectKernelTunables = true;
    ProtectSystem = "strict";
    Restart = "on-failure";
    RestartSec = "2s";
    RestrictAddressFamilies = [
      "AF_INET"
      "AF_INET6"
      "AF_NETLINK"
      "AF_UNIX"
    ];
    RestrictNamespaces = true;
    RestrictRealtime = true;
    RestrictSUIDSGID = true;
    SystemCallArchitectures = "native";
    Type = "notify";
    UMask = "0077";
  };
in
{
  options.sebastianrasor.iroh-ingress = {
    package = lib.mkPackageOption pkgs "iroh-ingress" { };

    secretKeyFile = lib.mkOption {
      type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
      default = null;
      description = "Optional override path for this host's hex-encoded Iroh secret key file.";
    };

    edge = {
      enable = lib.mkEnableOption "iroh-ingress public edge listener";

      quicPort = lib.mkOption {
        type = lib.types.port;
        default = 51820;
        description = "UDP port used for origin Iroh QUIC connections.";
      };

      httpPort = lib.mkOption {
        type = lib.types.port;
        default = 80;
        description = "TCP port serving HTTP-to-HTTPS redirects (silent close for unknown hosts).";
      };

      httpsPort = lib.mkOption {
        type = lib.types.port;
        default = 443;
        description = "TCP port routing TLS passthrough connections by SNI.";
      };

      maxConnections = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2048;
        description = "Maximum concurrent visitor connections on the edge.";
      };

      maxHandshakes = lib.mkOption {
        type = lib.types.ints.positive;
        default = 256;
        description = "Maximum concurrent pre-SNI TLS handshakes on the edge.";
      };

      handshakeTimeoutMs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 5000;
        description = "Timeout in milliseconds for HTTP preread, TLS SNI preread, and QUIC open_bi.";
      };

      idleTimeoutSecs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 900;
        description = "Idle timeout in seconds for relayed TCP/QUIC streams.";
      };

      openFirewall = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Whether to open HTTP, HTTPS, QUIC, and optional STUN firewall ports.";
      };

      stunEnable = lib.mkOption {
        type = lib.types.bool;
        default = peerHasHeadscale;
        description = "Whether to run a stateless Tailscale STUN responder on UDP 3478.";
      };
    };

    origin = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default =
          config.sebastianrasor.reverse-proxy.enable && localPublicDomains != [ ] && edgeHosts != [ ];
        description = "Whether to connect outbound to the iroh-ingress edge and forward streams to nginx.";
      };

      maxConnections = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2048;
        description = "Maximum concurrent proxied visitor streams accepted by the origin.";
      };

      idleTimeoutSecs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 900;
        description = "Idle timeout in seconds for relayed QUIC/TCP streams.";
      };

      backendConnectTimeoutMs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 5000;
        description = "Timeout in milliseconds when connecting to the local nginx PROXY-protocol port.";
      };
    };
  };

  config = lib.mkMerge [
    {
      assertions = [
        {
          assertion = !(cfg.edge.enable && cfg.origin.enable);
          message = "sebastianrasor.iroh-ingress.edge.enable and origin.enable cannot both be true on ${config.networking.hostName}.";
        }
      ];
    }

    (lib.mkIf cfg.edge.enable {
      assertions = [
        {
          assertion = config.sebastianrasor.deploy.iroh.endpointId != null;
          message = "sebastianrasor.iroh-ingress.edge requires sebastianrasor.deploy.iroh.endpointId on ${config.networking.hostName}.";
        }
        {
          assertion = originHosts != [ ];
          message = "sebastianrasor.iroh-ingress.edge requires at least one origin host with public reverse-proxy entries.";
        }
        {
          assertion = originsMissingEndpointId == [ ];
          message = "All iroh-ingress origin hosts must define sebastianrasor.deploy.iroh.endpointId; missing on: ${
            lib.concatMapStringsSep ", " (h: h.config.networking.hostName) originsMissingEndpointId
          }";
        }
        {
          assertion = builtins.length allPublicDomains == builtins.length (lib.unique allPublicDomains);
          message = "Duplicate public reverse-proxy domains across origin hosts: ${lib.concatStringsSep ", " allPublicDomains}";
        }
      ];

      boot = {
        kernelModules = [ "tcp_bbr" ];
        kernel.sysctl = {
          "net.core.default_qdisc" = "fq";
          "net.ipv4.tcp_congestion_control" = "bbr";
        };
      };

      environment.etc."iroh-ingress/edge.json".source = checkedEdgeConfig;

      networking.firewall = lib.mkIf cfg.edge.openFirewall {
        allowedTCPPorts = [
          cfg.edge.httpPort
          cfg.edge.httpsPort
        ];
        allowedUDPPorts = [ cfg.edge.quicPort ] ++ lib.optional cfg.edge.stunEnable 3478;
      };

      systemd.services = {
        iroh-ingress = {
          description = "Unified SNI-routing edge proxy over Iroh multipath QUIC";
          after = [ "network-online.target" ];
          wants = [ "network-online.target" ];
          wantedBy = [ "multi-user.target" ];
          reloadTriggers = [ checkedEdgeConfig ];
          serviceConfig = commonHardening // {
            AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
            CapabilityBoundingSet = [ "CAP_NET_BIND_SERVICE" ];
            ExecStart = "${lib.getExe cfg.package} edge --config /etc/iroh-ingress/edge.json";
            ExecReload = "${lib.getExe' pkgs.coreutils "kill"} -HUP $MAINPID";
          };
        };

        tailscale-stun = lib.mkIf cfg.edge.stunEnable {
          description = "Stateless Tailscale STUN responder on UDP 3478";
          after = [ "network-online.target" ];
          wants = [ "network-online.target" ];
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            Type = "simple";
            DynamicUser = true;
            RuntimeDirectory = "tailscale-stun";
            RuntimeDirectoryMode = "0700";
            # -a=:8010 uses an empty host so stunserver binds dual-stack [::]:3478;
            # TCP 8010 is unexposed in networking.firewall.allowedTCPPorts.
            ExecStart = "${lib.getExe' pkgs.tailscale.derper "derper"} -c /run/tailscale-stun/derper.key -certdir /run/tailscale-stun -derp=false -http-port=-1 -stun=true -stun-port=3478 -a=:8010";
            Restart = "on-failure";
            RestartSec = "2s";
            CapabilityBoundingSet = "";
            LockPersonality = true;
            MemoryDenyWriteExecute = true;
            NoNewPrivileges = true;
            PrivateDevices = true;
            PrivateTmp = true;
            PrivateUsers = true;
            ProtectClock = true;
            ProtectControlGroups = true;
            ProtectHome = true;
            ProtectHostname = true;
            ProtectKernelLogs = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectSystem = "strict";
            RestrictAddressFamilies = [
              "AF_INET"
              "AF_INET6"
            ];
            RestrictNamespaces = true;
            RestrictRealtime = true;
            RestrictSUIDSGID = true;
            SystemCallArchitectures = "native";
            UMask = "0077";
          };
        };
      };
    })

    (lib.mkIf cfg.origin.enable {
      assertions = [
        {
          assertion = config.sebastianrasor.deploy.iroh.endpointId != null;
          message = "sebastianrasor.iroh-ingress.origin requires sebastianrasor.deploy.iroh.endpointId on ${config.networking.hostName}.";
        }
        {
          assertion = builtins.length edgeHosts == 1;
          message = "sebastianrasor.iroh-ingress.origin requires exactly one edge host; found ${toString (builtins.length edgeHosts)}.";
        }
      ];

      environment.etc."iroh-ingress/origin.json".source = checkedOriginConfig;

      systemd.services.iroh-ingress = {
        description = "Outbound Iroh QUIC ingress origin connector";
        after = [
          "network-online.target"
          "nginx.service"
        ];
        wants = [ "network-online.target" ];
        wantedBy = [ "multi-user.target" ];
        restartTriggers = [ checkedOriginConfig ];
        serviceConfig = commonHardening // {
          CapabilityBoundingSet = "";
          PrivateUsers = true;
          ExecStart = "${lib.getExe cfg.package} origin --config /etc/iroh-ingress/origin.json";
        };
      };
    })
  ];
}
