{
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
  cfg = config.sebastianrasor.sozu;
  tomlFormat = pkgs.formats.toml { };

  allHosts = if self != null then builtins.attrValues self.nixosConfigurations else [ ];
  wgPeers = lib.filter (
    host:
    host.config.networking.hostName != config.networking.hostName
    && (host.config.sebastianrasor.wireguard.enable or false)
  ) allHosts;

  peerPublicDomains =
    host:
    lib.pipe (host.config.sebastianrasor.reverse-proxy.proxies or { }) [
      builtins.attrValues
      (lib.filter (p: p.public))
      (lib.concatMap (p: [ p.domain ] ++ p.aliases))
      lib.unique
    ];

  originPeers = lib.filter (
    host: (host.config.sebastianrasor.reverse-proxy.enable or false) && (peerPublicDomains host) != [ ]
  ) wgPeers;

  allPublicDomains = lib.concatMap peerPublicDomains originPeers;
  peerHasHeadscale = builtins.any (
    host: host.config.sebastianrasor.headscale.enable or false
  ) wgPeers;

  httpListenAddrs = [
    "0.0.0.0:80"
    "[::]:80"
  ];
  tlsListenAddrs = [
    "0.0.0.0:443"
    "[::]:443"
  ];

  sozuSettings = {
    command_socket = "/run/sozu/command.sock";
    command_socket_mode = "0600";
    log_level = "info";
    log_target = "stdout";
    worker_count = cfg.workerCount;
    max_connections = cfg.maxConnections;
    max_buffers = 1024;
    buffer_size = 16393;
    activate_listeners = true;

    listeners =
      map (address: {
        protocol = "http";
        inherit address;
      }) httpListenAddrs
      ++ map (address: {
        protocol = "tcp";
        inherit address;
        sni_preread_timeout = 5;
        sni_preread_max_bytes = 16384;
      }) tlsListenAddrs;

    clusters = {
      http_redirect = {
        protocol = "http";
        frontends =
          lib.concatMap (
            domain:
            map (address: {
              inherit address;
              hostname = domain;
              redirect = "permanent";
              redirect_scheme = "use-https";
            }) httpListenAddrs
          ) allPublicDomains
          ++ map (address: {
            inherit address;
            hostname = "*";
            position = "POST";
            redirect = "silent_close";
          }) httpListenAddrs;
        backends = [ ];
      };
    }
    // builtins.listToAttrs (
      map (
        peer:
        let
          peerName = peer.config.networking.hostName;
          peerWg = peer.config.sebastianrasor.wireguard;
          peerIp = lib.head (lib.splitString "/" peerWg.address);
          peerIp6 = lib.head (lib.splitString "/" peerWg.ipv6Address);
          peerPort = toString peer.config.sebastianrasor.reverse-proxy.proxyProtocolPort;
          domains = peerPublicDomains peer;
        in
        lib.nameValuePair "${peerName}_tls" {
          protocol = "tcp";
          send_proxy = true;
          frontends = lib.concatMap (
            domain:
            map (address: {
              inherit address;
              hostname = domain;
            }) tlsListenAddrs
          ) domains;
          backends = [
            { address = "${peerIp}:${peerPort}"; }
            {
              address = "[${peerIp6}]:${peerPort}";
              backup = true;
            }
          ];
          health_check = {
            mode = "TCP";
            interval = 10;
            timeout = 3;
            healthy_threshold = 1;
            unhealthy_threshold = 3;
          };
        }
      ) originPeers
    );
  };

  rawConfigFile = tomlFormat.generate "sozu-raw.toml" sozuSettings;
  checkedConfigFile = pkgs.runCommand "sozu.toml" { } ''
    ${lib.getExe cfg.package} config check --config ${rawConfigFile}
    cp ${rawConfigFile} "$out"
  '';
in
{
  options.sebastianrasor.sozu = {
    enable = lib.mkEnableOption "Sōzu L4/L7 edge reverse proxy";

    package = lib.mkPackageOption pkgs "sozu" { };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to open HTTP/HTTPS (and peer STUN) ports in the firewall.";
    };

    workerCount = lib.mkOption {
      type = lib.types.ints.positive;
      default = 1;
      description = "Number of Sōzu worker processes.";
    };

    maxConnections = lib.mkOption {
      type = lib.types.ints.positive;
      default = 4096;
      description = "Maximum simultaneous connections handled by Sōzu.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.sebastianrasor.wireguard.enable;
        message = "sebastianrasor.sozu requires sebastianrasor.wireguard.enable = true.";
      }
      {
        assertion = originPeers != [ ];
        message = "sebastianrasor.sozu requires at least one WireGuard peer with public reverse-proxy entries.";
      }
      {
        assertion = builtins.length allPublicDomains == builtins.length (lib.unique allPublicDomains);
        message = "Duplicate public reverse-proxy domains across WireGuard peers: ${lib.concatStringsSep ", " allPublicDomains}";
      }
    ];

    users = {
      users.sozu = {
        description = "Sōzu reverse proxy service user";
        group = "sozu";
        isSystemUser = true;
      };
      groups.sozu = { };
    };

    environment.etc."sozu/config.toml".source = checkedConfigFile;

    networking.firewall = lib.mkIf cfg.openFirewall {
      allowedTCPPorts = [
        80
        443
      ];
      allowedUDPPorts = lib.mkIf peerHasHeadscale [ 3478 ];
    };

    systemd.services = {
      sozu = {
        description = "Sōzu L4/L7 edge reverse proxy";
        after = [ "network-online.target" ];
        wants = [ "network-online.target" ];
        wantedBy = [ "multi-user.target" ];
        reloadTriggers = [ checkedConfigFile ];
        serviceConfig = {
          Type = "notify";
          NotifyAccess = "main";
          User = "sozu";
          Group = "sozu";
          RuntimeDirectory = "sozu";
          RuntimeDirectoryMode = "0700";
          ExecStartPre = "${lib.getExe cfg.package} config check --config /etc/sozu/config.toml";
          ExecStart = "${lib.getExe cfg.package} start --config /etc/sozu/config.toml";
          ExecReload = "${lib.getExe cfg.package} --config /etc/sozu/config.toml reload --file /etc/sozu/config.toml";
          Restart = "on-failure";
          RestartSec = "2s";
          LimitNOFILE = 65536;
          AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
          CapabilityBoundingSet = [ "CAP_NET_BIND_SERVICE" ];
          LockPersonality = true;
          MemoryDenyWriteExecute = true;
          NoNewPrivileges = true;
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
          RestrictAddressFamilies = [
            "AF_INET"
            "AF_INET6"
            "AF_UNIX"
          ];
          RestrictNamespaces = true;
          RestrictRealtime = true;
          RestrictSUIDSGID = true;
          SystemCallArchitectures = "native";
          UMask = "0077";
        };
      };

      tailscale-stun = lib.mkIf peerHasHeadscale {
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
  };
}
