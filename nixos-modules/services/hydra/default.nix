{ constants, self, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.hydra;
  deployCfg = config.sebastianrasor.deploy;
  irohServerActive = deployCfg.server.enable && deployCfg.iroh.serverEndpointId != null;
  hydraApi = "http://${config.services.hydra.listenHost}:${toString config.services.hydra.port}";
  deployLogsUrl = "https://deploy-logs.${config.sebastianrasor.reverse-proxy.baseDomainName}";
  harmoniaUrl =
    if config.sebastianrasor.harmonia.enable then
      let
        rawHost = config.sebastianrasor.harmonia.host;
        host =
          if rawHost == "0.0.0.0" || rawHost == "::" then
            "127.0.0.1"
          else if lib.hasInfix ":" rawHost && !(lib.hasPrefix "[" rawHost) then
            "[${rawHost}]"
          else
            rawHost;
      in
      "http://${host}:${toString config.sebastianrasor.harmonia.port}"
    else
      "http://127.0.0.1:5000";
  serverSecretKeyPath =
    if deployCfg.iroh.serverSecretKeyFile != null then
      "${deployCfg.iroh.serverSecretKeyFile}"
    else
      config.sops.secrets."deploy/irohKeys/server".path;
  irohPeerArgs = lib.pipe self.nixosConfigurations [
    (lib.mapAttrsToList (
      host: hostCfg:
      let
        id = hostCfg.config.sebastianrasor.deploy.iroh.endpointId;
      in
      lib.optionals (id != null) [
        "--peer"
        "${host}=${id}"
      ]
    ))
    lib.concatLists
  ];
  fleetSharedPeerArgs = lib.pipe self.nixosConfigurations [
    (lib.mapAttrsToList (
      host: hostCfg:
      let
        d = hostCfg.config.sebastianrasor.deploy;
      in
      lib.optionals (d.iroh.endpointId != null && d.peerHoldScope == "fleet-shared") [
        "--fleet-shared-peer"
        host
      ]
    ))
    lib.concatLists
  ];

  allowedSignersFile = pkgs.writeText "hydra-allowed-signers" (
    lib.concatMapStringsSep "\n" (
      key: ''sebastian@${constants.domain} namespaces="git" ${key}''
    ) constants.sshPublicKeys
    + "\n"
  );

  githubAppArgs = [
    "--repo"
    cfg.repo
    "--github-app-dir"
    cfg.githubApp.dir
  ]
  ++ lib.optionals (cfg.githubApp.appId != null) [
    "--app-id"
    cfg.githubApp.appId
  ]
  ++ lib.optionals (cfg.githubApp.installationId != null) [
    "--installation-id"
    cfg.githubApp.installationId
  ]
  ++ lib.optionals (cfg.githubApp.privateKeyFile != null) [
    "--private-key"
    "${cfg.githubApp.privateKeyFile}"
  ];

  notifyDeploy = pkgs.writeShellScript "hydra-notify-deploy" ''
    exec ${
      lib.escapeShellArgs [
        (lib.getExe' pkgs.nix-deploy "deploy")
        "notify"
        "--control-socket"
        "/run/hydra-deploy/control.sock"
      ]
    }
  '';

  mkReadOnlyLocation = proxyPass: extraDirectives: {
    inherit proxyPass;
    recommendedProxySettings = false;
    extraConfig = ''
      limit_except GET HEAD {
        deny all;
      }
      proxy_set_header Host $host:$server_port;
      proxy_set_header X-Real-IP $remote_addr;
      proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto $scheme;
      proxy_set_header X-Forwarded-Host $host:$server_port;
      proxy_set_header X-Forwarded-Port $server_port;
      proxy_set_header X-Forwarded-Server $hostname;
      proxy_set_header Cookie "";
      proxy_set_header Authorization "";
      proxy_buffering off;
      ${extraDirectives}
    '';
  };

  readOnlyHydraLocation = mkReadOnlyLocation hydraApi "proxy_read_timeout 60s;";
in
{
  options.sebastianrasor.hydra = {
    enable = lib.mkEnableOption "hydra";

    verifyDeploySignature = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Verify commits on main against constants.sshPublicKeys before deploying.";
    };

    repo = lib.mkOption {
      type = lib.types.str;
      default = "sebastianrasor/nix-config";
      description = "GitHub repository in owner/name format.";
    };

    githubApp = {
      dir = lib.mkOption {
        type = lib.types.str;
        default = "/var/lib/hydra/github-app";
        description = "Directory containing app-id, installation-id, and private-key.pem for the merger GitHub App.";
      };

      appId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional GitHub App ID override.";
      };

      installationId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional GitHub App installation ID override.";
      };

      privateKeyFile = lib.mkOption {
        type = lib.types.nullOr (lib.types.either lib.types.path lib.types.str);
        default = null;
        description = "Optional path to the merger GitHub App private key PEM file.";
      };
    };

    deploy = {
      queuedTimeoutSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 900;
        description = "Seconds to wait for a queued host deployment before marking it inactive (offline/asleep).";
      };

      logServerPort = lib.mkOption {
        type = lib.types.port;
        default = 9142;
        description = "Local port for deploy-server to serve private deploy switch logs behind the Tailscale reverse proxy.";
      };
    };

    readOnlyProxy = {
      enable = lib.mkEnableOption "read-only local HTTP proxies for deploy logs and Hydra build logs restricted to an allowlisted client IP";

      allowedClient = lib.mkOption {
        type = lib.types.str;
        description = "Client IP address permitted to reach the read-only nginx listeners (for example, the MicroVM guest address).";
      };

      deployLogsPort = lib.mkOption {
        type = lib.types.port;
        default = 9143;
        description = "TCP port for the read-only deploy-logs nginx listener.";
      };

      hydraPort = lib.mkOption {
        type = lib.types.port;
        default = 9144;
        description = "TCP port for the read-only Hydra build/evaluation log nginx listener.";
      };
    };

    autoMerge = {
      enable = lib.mkEnableOption "automatic fast-forward of YubiKey-signed single-commit PRs after Hydra required checks pass";

      baseBranch = lib.mkOption {
        type = lib.types.str;
        default = "main";
        description = "Target base branch to fast-forward.";
      };

      requiredContext = lib.mkOption {
        type = lib.types.str;
        default = "ci/hydra:required";
        description = "GitHub commit status context that must be success before auto-merging.";
      };

      pollIntervalSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 20;
        description = "Seconds between GitHub PR poll cycles.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    sebastianrasor.deploy.rollback.statefulUnits = [
      { unit = "hydra-init.service"; }
      { unit = "hydra-queue-runner.service"; }
      { unit = "hydra-evaluator.service"; }
      { unit = "hydra-notify.service"; }
      { unit = "hydra-ws.service"; }
    ]
    ++ lib.optional config.services.hydra-builder.enable { unit = "hydra-builder.service"; };

    assertions = [
      {
        assertion = !cfg.readOnlyProxy.enable || config.services.nginx.enable;
        message = "sebastianrasor.hydra.readOnlyProxy requires services.nginx.enable = true.";
      }
      {
        assertion =
          !cfg.readOnlyProxy.enable || cfg.readOnlyProxy.deployLogsPort != cfg.readOnlyProxy.hydraPort;
        message = "sebastianrasor.hydra.readOnlyProxy.deployLogsPort and hydraPort must differ.";
      }
      {
        assertion =
          !cfg.readOnlyProxy.enable || cfg.readOnlyProxy.deployLogsPort != cfg.deploy.logServerPort;
        message = "sebastianrasor.hydra.readOnlyProxy.deployLogsPort must differ from sebastianrasor.hydra.deploy.logServerPort.";
      }
    ];

    services = {
      hydra = {
        enable = true;
        hydraURL = "https://hydra.${config.sebastianrasor.reverse-proxy.baseDomainName}";
        listenHost = "127.0.0.1";
        notificationSender = "hydra@${constants.domain}";
        useSubstitutes = true;
        evaluatorSettings = {
          evaluator_max_memory_size = 8192;
          max_concurrent_evals = 2;
        };
        extraConfig = ''
          Include ${config.sops.templates."hydra/secrets.conf".path}
          local_auth_enabled = 0
          <oidc>
            <provider authentik>
              display_name = "Authentik"
              discovery_url = "https://authentik.${constants.domain}/application/o/hydra/.well-known/openid-configuration"
              client_id = "9HU3wP6aMT3naM6vLC4WuSJSUaOstPTUoIpD1ppq"
              client_secret_file = "${config.sops.secrets."oidc/clientSecrets/hydra".path}"
              extra_scopes = "groups"
              role_claim = "groups"
              <role_mapping>
                hydra-admins = admin
                hydra-admins = bump-to-front
                hydra-admins = cancel-build
                hydra-admins = create-projects
                hydra-admins = eval-jobset
                hydra-admins = restart-jobs
              </role_mapping>
            </provider>
            <provider pocket-id>
              display_name = "Pocket ID"
              discovery_url = "https://${constants.authDomain}/.well-known/openid-configuration"
              client_id = "hydra"
              client_secret_file = "${config.sops.secrets."oidc/clientSecrets/hydra".path}"
              require_nbf = 0
              extra_scopes = "groups"
              role_claim = "groups"
              <role_mapping>
                hydra-admins = admin
                hydra-admins = bump-to-front
                hydra-admins = cancel-build
                hydra-admins = create-projects
                hydra-admins = eval-jobset
                hydra-admins = restart-jobs
              </role_mapping>
            </provider>
          </oidc>
          <githubstatus>
            jobs = nix-config:(main|pr-.*):required
            context = ci/hydra:required
            excludeBuildFromContext = 1
          </githubstatus>
          <githubstatus>
            jobs = nix-config:(main|pr-.*):(?!required$).+
            excludeBuildFromContext = 1
            useShortContext = 1
          </githubstatus>
          <runcommand>
            job = nix-config:main:required
            command = ${notifyDeploy}
          </runcommand>
        '';
      };

      hydra-builder = {
        enable = true;
        queueRunnerAddr = "http://[::1]:${toString config.services.hydra.queueRunner.grpc.port}";
      };

      nginx.virtualHosts = {
        "hydra-webhook.${constants.domain}".locations = {
          "/".return = "444";
          "= /api/push-github" = {
            proxyPass = "${hydraApi}/api/push-github";
            extraConfig = ''
              client_max_body_size 10M;
            '';
          };
        };

        "deploy-logs-readonly" = lib.mkIf (cfg.readOnlyProxy.enable && irohServerActive) {
          listen = [
            {
              addr = "0.0.0.0";
              port = cfg.readOnlyProxy.deployLogsPort;
              extraParameters = [ "default_server" ];
            }
          ];
          extraConfig = ''
            allow ${cfg.readOnlyProxy.allowedClient};
            deny all;
          '';
          locations."/" = mkReadOnlyLocation "http://127.0.0.1:${toString cfg.deploy.logServerPort}" "";
        };

        "hydra-readonly" = lib.mkIf cfg.readOnlyProxy.enable {
          listen = [
            {
              addr = "0.0.0.0";
              port = cfg.readOnlyProxy.hydraPort;
              extraParameters = [ "default_server" ];
            }
          ];
          extraConfig = ''
            allow ${cfg.readOnlyProxy.allowedClient};
            deny all;
          '';
          locations = {
            "/".return = "404";
            "~ ^/build/[0-9]+(/constituents|/log(/(raw|tail))?|/nixlog/[0-9]+(/(raw|tail))?|/step/[0-9]+(/log(/(raw|tail))?)?|/runcommandlog/[0-9a-fA-F-]+(/(raw|tail))?)?$" =
              readOnlyHydraLocation;
            "~ ^/log/(?!.*\\.\\.)[0-9a-z]+-[A-Za-z0-9+._?=-]+\\.drv$" = readOnlyHydraLocation;
            "~ ^/runcommandlog/[0-9a-fA-F-]+$" = readOnlyHydraLocation;
            "~ ^/eval/[0-9]+(/builds)?$" = readOnlyHydraLocation;
            "~ ^/jobset/(?!.*\\.\\.)[A-Za-z0-9._-]+/[A-Za-z0-9._-]+(/evals|/latest-eval|/errors)?$" =
              readOnlyHydraLocation;
            "~ ^/project/(?!.*\\.\\.)[A-Za-z0-9._-]+$" = readOnlyHydraLocation;
            "~ ^/(queue|queue-summary|status|steps)$" = readOnlyHydraLocation;
            "~ ^/api/(latestbuilds|jobsets|nrqueue|nrbuilds)$" = readOnlyHydraLocation;
          };
        };
      };
    };

    systemd = {
      tmpfiles.rules = lib.optional (
        cfg.githubApp.privateKeyFile == null
      ) "d ${cfg.githubApp.dir} 0750 hydra hydra -";

      services = {
        hydra-init = {
          stopIfChanged = false;
          unitConfig.RequiresMountsFor = [ "/var/lib/hydra" ];
        };
        hydra-evaluator.environment.NIX_USER_CONF_FILES = config.sops.templates."hydra/nix.conf".path;
        hydra-builder = {
          after = [
            "hydra-init.service"
            "hydra-queue-runner.service"
          ];
          requires = [ "hydra-init.service" ];
        };
        hydra-server.after = [
          "authentik.service"
          "pocket-id.service"
          "nginx.service"
        ];
        hydra-notify.after = lib.mkIf irohServerActive [ "deploy-server.service" ];

        deploy-server = lib.mkIf irohServerActive {
          description = "Iroh NixOS deployment hub, Harmonia proxy, GitHub sync, and log server";
          after = [
            "network-online.target"
          ];
          wants = [ "network-online.target" ];
          wantedBy = [ "multi-user.target" ];
          unitConfig = {
            RequiresMountsFor = [
              "/var/lib/hydra"
              "/var/lib/hydra-deploy"
            ];
            StartLimitIntervalSec = 0;
          };

          serviceConfig = {
            Type = "notify";
            User = "hydra";
            Group = "hydra";
            Restart = "always";
            RestartSec = "5s";
            RuntimeDirectory = "hydra-deploy";
            RuntimeDirectoryMode = "0750";
            Environment = [ "XDG_RUNTIME_DIR=/run/hydra-deploy" ];
            StateDirectory = "hydra-deploy";
            StateDirectoryMode = "0750";
            NoNewPrivileges = true;
            CapabilityBoundingSet = "";
            AmbientCapabilities = "";
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateDevices = true;
            ProtectKernelTunables = true;
            ProtectKernelModules = true;
            ProtectControlGroups = true;
            RestrictNamespaces = true;
            RestrictRealtime = true;
            LockPersonality = true;
            SystemCallArchitectures = "native";
            ReadWritePaths = [ "/tmp" ];
            ExecStart = lib.escapeShellArgs (
              [
                (lib.getExe' pkgs.nix-deploy "deploy-server")
                "--secret-key-file"
                serverSecretKeyPath
                "--self-host"
                config.networking.hostName
                "--db-path"
                "/var/lib/hydra-deploy/state.db"
                "--control-socket"
                "/run/hydra-deploy/control.sock"
                "--harmonia-url"
                harmoniaUrl
                "--hydra-api"
                hydraApi
                "--hydra-url"
                config.services.hydra.hydraURL
                "--queued-timeout"
                (toString cfg.deploy.queuedTimeoutSeconds)
                "--log-server-listen"
                "127.0.0.1:${toString cfg.deploy.logServerPort}"
                "--deploy-logs-url"
                deployLogsUrl
              ]
              ++ (
                if cfg.verifyDeploySignature then
                  [
                    "--allowed-signers"
                    "${allowedSignersFile}"
                  ]
                else
                  [ "--no-verify-signature" ]
              )
              ++ lib.optional (!deployCfg.iroh.mdns.enable) "--disable-mdns"
              ++ irohPeerArgs
              ++ fleetSharedPeerArgs
              ++ githubAppArgs
            );
          };
        };

        hydra-auto-merge = lib.mkIf cfg.autoMerge.enable {
          description = "Auto-fast-forward YubiKey-signed single-commit PRs after Hydra CI passes";
          after = [ "network-online.target" ];
          wants = [ "network-online.target" ];
          wantedBy = [ "multi-user.target" ];
          unitConfig = {
            RequiresMountsFor = [ "/var/lib/hydra" ];
            StartLimitIntervalSec = 0;
          };

          serviceConfig = {
            User = "hydra";
            Group = "hydra";
            Restart = "always";
            RestartSec = "10s";
            RuntimeDirectory = "hydra-auto-merge";
            RuntimeDirectoryMode = "0700";
            Environment = [ "XDG_RUNTIME_DIR=/run/hydra-auto-merge" ];
            PrivateTmp = true;
            NoNewPrivileges = true;
            CapabilityBoundingSet = "";
            AmbientCapabilities = "";
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateDevices = true;
            ProtectKernelTunables = true;
            ProtectKernelModules = true;
            ProtectControlGroups = true;
            RestrictNamespaces = true;
            RestrictRealtime = true;
            LockPersonality = true;
            SystemCallArchitectures = "native";
            UMask = "0077";
            ExecStart = lib.escapeShellArgs (
              [
                (lib.getExe pkgs.hydra-auto-merge)
                "--base"
                cfg.autoMerge.baseBranch
                "--required-context"
                cfg.autoMerge.requiredContext
                "--allowed-signers"
                "${allowedSignersFile}"
                "--poll-interval"
                (toString cfg.autoMerge.pollIntervalSeconds)
              ]
              ++ githubAppArgs
            );
          };
        };
      };
    };

    sebastianrasor = {
      deploy.server.enable = lib.mkDefault true;

      persistence.directories = [
        {
          directory = "/var/lib/hydra";
          user = "hydra";
          group = "hydra";
          mode = "0750";
        }
      ];

      reverse-proxy.proxies = {
        "hydra" = hydraApi;
        "hydra-webhook.${constants.domain}".public = true;
      }
      // lib.optionalAttrs irohServerActive {
        "deploy-logs" = "http://127.0.0.1:${toString cfg.deploy.logServerPort}";
      };
    };

    sops = {
      secrets = {
        "github/personalAccessTokens/hydra" = { };
        "github/webhookSecrets/hydra" = { };
        "github/apps/merger/privateKey" = {
          owner = "hydra";
          group = "hydra";
          mode = "0400";
        };
        "oidc/clientSecrets/hydra".owner = "hydra-www";
      };
      templates = {
        "hydra/secrets.conf" = {
          content = ''
            <github_authorization>
              sebastianrasor = Bearer ${config.sops.placeholder."github/personalAccessTokens/hydra"}
            </github_authorization>
            <webhooks>
              <github>
                secret = ${config.sops.placeholder."github/webhookSecrets/hydra"}
              </github>
            </webhooks>
          '';
          owner = "hydra";
          group = "hydra";
          mode = "0440";
        };
        "hydra/nix.conf" = {
          content = ''
            extra-access-tokens = github.com=${config.sops.placeholder."github/personalAccessTokens/hydra"}
          '';
          owner = "hydra";
          group = "hydra";
          mode = "0440";
        };
      };
    };
  };
}
