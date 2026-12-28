{ self, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.deploy;
  inherit (config.networking) hostName;

  serverEndpointEntries = lib.filter (entry: entry.id != null) (
    lib.mapAttrsToList (attrName: hostCfg: {
      name = attrName;
      inherit (hostCfg.config.networking) hostName;
      id = hostCfg.config.sebastianrasor.deploy.iroh.serverEndpointId;
    }) self.nixosConfigurations
  );
  distinctServerHosts = lib.unique (map (entry: entry.hostName) serverEndpointEntries);
  distinctServerEndpointIds = lib.unique (map (entry: entry.id) serverEndpointEntries);

  resolvedServerEndpointId =
    if cfg.iroh.serverEndpointId != null then
      cfg.iroh.serverEndpointId
    else if distinctServerEndpointIds != [ ] then
      lib.head distinctServerEndpointIds
    else
      null;

  irohServerActive = cfg.server.enable && cfg.iroh.serverEndpointId != null;
  irohClientActive =
    cfg.client.enable && cfg.iroh.endpointId != null && resolvedServerEndpointId != null;

  defaultCriticalUnits =
    lib.optionals (cfg.server.enable && irohServerActive) [ "deploy-server.service" ]
    ++ lib.optionals config.sebastianrasor.hydra.enable [ "hydra-server.service" ]
    ++ lib.optionals config.sebastianrasor.harmonia.enable [ "harmonia.socket" ]
    ++ lib.optionals config.services.nginx.enable [ "nginx.service" ]
    ++ lib.optionals config.services.openssh.enable [ "sshd.service" ]
    ++ lib.optionals config.services.postgresql.enable [ "postgresql.service" ]
    ++ lib.optionals config.sebastianrasor.headscale.enable [ "headscale.service" ]
    ++ lib.optionals config.sebastianrasor.systemd-networkd.enable [ "systemd-networkd.service" ]
    ++ lib.optionals config.sebastianrasor.networkmanager.enable [ "NetworkManager.service" ];

  agentSecretKeyPath =
    if cfg.iroh.secretKeyFile != null then
      "${cfg.iroh.secretKeyFile}"
    else
      config.sops.secrets."deploy/irohKeys/${hostName}".path;
in
{
  options.sebastianrasor.deploy = {
    server.enable = lib.mkEnableOption "NixOS deployment server";
    client.enable = lib.mkEnableOption "pull-based NixOS deployment agent";

    iroh = {
      endpointId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "This host's Ed25519 Iroh EndpointId.";
      };

      serverEndpointId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Deployment server's Ed25519 Iroh EndpointId (set on the server host).";
      };

      secretKeyFile = lib.mkOption {
        type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
        default = null;
        description = "Optional override path for this host's hex-encoded Iroh secret key file.";
      };

      serverSecretKeyFile = lib.mkOption {
        type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
        default = null;
        description = "Optional override path for the deploy-server hex-encoded Iroh secret key file.";
      };

      mdns.enable = lib.mkOption {
        type = lib.types.bool;
        default = config.sebastianrasor.wireguard.listenPort == null;
        description = "Enable local LAN mDNS discovery for Iroh (opens UDP 5353).";
      };
    };

    rollback = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Activate generations with test -> verify units + Iroh heartbeat -> boot, reverting on failure.";
      };

      confirmTimeoutSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 45;
        description = "Seconds to verify critical units and Iroh connectivity before automatic rollback.";
      };

      criticalUnits = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = defaultCriticalUnits;
        description = "Systemd units that must be active before committing a generation (never include tailscaled).";
      };
    };
  };

  config = lib.mkMerge [
    {
      assertions = [
        {
          assertion =
            builtins.length distinctServerHosts <= 1 && builtins.length distinctServerEndpointIds <= 1;
          message = "At most one host/endpoint ID may define sebastianrasor.deploy.iroh.serverEndpointId; found hosts [${lib.concatStringsSep ", " distinctServerHosts}] with ${toString (builtins.length distinctServerEndpointIds)} distinct ID(s).";
        }
      ];
    }

    (lib.mkIf irohServerActive {
      environment.systemPackages = [ pkgs.nix-deploy ];

      sops.secrets."deploy/irohKeys/server" = lib.mkIf (cfg.iroh.serverSecretKeyFile == null) {
        owner = "hydra";
        group = "hydra";
        mode = "0400";
      };

      sebastianrasor.persistence.directories = [
        {
          directory = "/var/lib/hydra-deploy";
          user = "hydra";
          group = "hydra";
          mode = "0750";
        }
      ];
    })

    (lib.mkIf ((irohServerActive || irohClientActive) && cfg.iroh.mdns.enable) {
      networking.firewall.allowedUDPPorts = [ 5353 ];
    })

    (lib.mkIf irohClientActive {
      environment.etc."deploy-agent/critical-units.json".text =
        builtins.toJSON cfg.rollback.criticalUnits;

      sops.secrets."deploy/irohKeys/${hostName}" = lib.mkIf (cfg.iroh.secretKeyFile == null) {
        owner = "root";
        group = "root";
        mode = "0400";
      };

      sebastianrasor.persistence.directories = [
        {
          directory = "/var/lib/deploy-agent";
          user = "root";
          group = "root";
          mode = "0700";
        }
      ];

      systemd.services.deploy-agent = {
        description = "NixOS pull-based Iroh deployment agent";
        after = [ "network-online.target" ] ++ lib.optionals irohServerActive [ "deploy-server.service" ];
        wants = [ "network-online.target" ];
        wantedBy = [ "multi-user.target" ];
        unitConfig = {
          StartLimitIntervalSec = 0;
          RequiresMountsFor = [ "/var/lib/deploy-agent" ];
        };

        environment = config.nix.envVars // {
          HOME = "/root";
        };
        path = [
          config.nix.package.out
          config.system.build.nixos-rebuild
          pkgs.systemd
          pkgs.coreutils
        ]
        ++ config.systemd.defaultPath;

        serviceConfig = {
          Type = "notify";
          Restart = "always";
          RestartSec = "5s";
          StateDirectory = "deploy-agent";
          StateDirectoryMode = "0700";
          RuntimeDirectory = "deploy-agent";
          RuntimeDirectoryMode = "0700";
          ExecStart = lib.escapeShellArgs (
            [
              (lib.getExe pkgs.nix-deploy.passthru.agent)
              "daemon"
              "--host"
              hostName
              "--secret-key-file"
              agentSecretKeyPath
              "--server-endpoint-id"
              resolvedServerEndpointId
              "--state-dir"
              "/var/lib/deploy-agent"
              "--worker-socket"
              "/run/deploy-agent/worker.sock"
              "--confirm-timeout"
              (toString cfg.rollback.confirmTimeoutSeconds)
            ]
            ++ lib.optional cfg.server.enable "--self-host"
            ++ lib.optional (!cfg.rollback.enable) "--no-rollback"
            ++ lib.optional config.sebastianrasor.laptop.enable "--inhibit-sleep"
            ++ lib.optional (!cfg.iroh.mdns.enable) "--disable-mdns"
            ++ lib.concatMap (unit: [
              "--critical-unit"
              unit
            ]) cfg.rollback.criticalUnits
          );
        };
      };
    })
  ];
}
