{ pkgs, self }:
let
  inherit (pkgs) lib;
  packages = import ./packages pkgs;
  packageChecks = lib.concatMapAttrs (
    pkgName: pkg:
    lib.mapAttrs' (checkName: check: lib.nameValuePair "${pkgName}-${checkName}" check) (
      pkg.passthru.checks or { }
    )
  ) packages;
  nixSources = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
  };
  deployModule = ./nixos-modules/system/deploy.nix;
  hydraModule = ./nixos-modules/services/hydra/default.nix;
  deployEvalTest =
    let
      dummyId = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
      evalNixos = import (pkgs.path + "/nixos/lib/eval-config.nix");
      mkSys =
        modules:
        evalNixos {
          system = "x86_64-linux";
          modules = [
            {
              options.sebastianrasor = {
                headscale.enable = lib.mkEnableOption "headscale";
                harmonia = {
                  enable = lib.mkEnableOption "harmonia";
                  host = lib.mkOption {
                    type = lib.types.str;
                    default = "127.0.0.1";
                  };
                  port = lib.mkOption {
                    type = lib.types.port;
                    default = 5000;
                  };
                };
                laptop.enable = lib.mkEnableOption "laptop";
                systemd-networkd.enable = lib.mkEnableOption "systemd-networkd";
                networkmanager.enable = lib.mkEnableOption "networkmanager";
                iroh-ingress = {
                  edge = {
                    enable = lib.mkEnableOption "iroh-ingress edge";
                    stunEnable = lib.mkEnableOption "tailscale stun";
                  };
                  origin.enable = lib.mkEnableOption "iroh-ingress origin";
                };
                reverse-proxy = {
                  baseDomainName = lib.mkOption {
                    type = lib.types.str;
                    default = "ts.example.test";
                  };
                  proxies = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                };
                persistence.directories = lib.mkOption {
                  type = lib.types.listOf lib.types.anything;
                  default = [ ];
                };
                unas = {
                  enable = lib.mkEnableOption "UNAS";
                  host = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                  };
                };
              };
              options.sops = {
                secrets = lib.mkOption {
                  type = lib.types.attrsOf (
                    lib.types.submodule (
                      { name, ... }:
                      {
                        options = {
                          path = lib.mkOption {
                            type = lib.types.str;
                            default = "/run/secrets/${name}";
                          };
                          owner = lib.mkOption {
                            type = lib.types.str;
                            default = "root";
                          };
                          group = lib.mkOption {
                            type = lib.types.str;
                            default = "root";
                          };
                          mode = lib.mkOption {
                            type = lib.types.str;
                            default = "0400";
                          };
                        };
                      }
                    )
                  );
                  default = { };
                };
                templates = lib.mkOption {
                  type = lib.types.attrsOf lib.types.anything;
                  default = { };
                };
                placeholder = lib.mkOption {
                  type = lib.types.attrsOf lib.types.str;
                  default = { };
                };
              };
              config = {
                fileSystems."/" = {
                  device = "/dev/null";
                  fsType = "tmpfs";
                };
                boot.loader.systemd-boot.enable = true;
                system.stateVersion = "25.11";
                nixpkgs.pkgs = pkgs;
              };
            }
          ]
          ++ modules;
        };
      mkSrv =
        {
          hostName ? "srv",
          extraConfig ? { },
        }:
        mkSys [
          (lib.modules.importApply deployModule {
            constants = {
              domain = "example.test";
              sshPublicKeys = [ ];
            };
            self = syntheticSelf;
          })
          (lib.modules.importApply hydraModule {
            constants = {
              domain = "example.test";
              sshPublicKeys = [ ];
            };
            self = syntheticSelf;
          })
          (lib.recursiveUpdate {
            networking.hostName = hostName;
            sops = {
              secrets."oidc/clientSecrets/hydra".path = "/run/secrets/hydra-oidc";
              templates = {
                "hydra/secrets.conf".path = "/run/secrets/hydra.conf";
                "hydra/nix.conf".path = "/run/secrets/hydra-nix.conf";
              };
              placeholder = {
                "github/personalAccessTokens/hydra" = "pat";
                "github/webhookSecrets/hydra" = "wh";
              };
            };
            sebastianrasor = {
              hydra.enable = true;
              harmonia = {
                enable = true;
                host = "0.0.0.0";
                port = 5000;
              };
              deploy = {
                server.enable = true;
                client.enable = true;
                iroh = {
                  endpointId = dummyId;
                  serverEndpointId = dummyId;
                };
              };
            };
          } extraConfig)
        ];
      mkCli =
        {
          hostName,
          extraConfig ? { },
        }:
        mkSys [
          (lib.modules.importApply deployModule {
            constants = {
              domain = "example.test";
              sshPublicKeys = [ ];
            };
            self = syntheticSelf;
          })
          {
            options.sebastianrasor.hydra.enable = lib.mkEnableOption "hydra";
            config = lib.recursiveUpdate {
              networking.hostName = hostName;
              sebastianrasor.deploy = {
                client.enable = true;
                iroh.endpointId = dummyId;
              };
            } extraConfig;
          }
        ];
      syntheticSelf = {
        nixosConfigurations = {
          srv = mkSrv { };
          srvReadOnlyProxy = mkSrv {
            extraConfig = {
              services.nginx.enable = true;
              sebastianrasor.hydra.readOnlyProxy = {
                enable = true;
                allowedClient = "172.30.0.2";
              };
            };
          };
          srvStage2a = mkSrv {
            extraConfig.sebastianrasor.deploy.iroh.endpointId = null;
          };
          cli = mkCli { hostName = "cli"; };
          vps = mkCli {
            hostName = "vps";
            extraConfig = {
              sebastianrasor.iroh-ingress.edge.enable = true;
              sebastianrasor.deploy.peerHoldScope = "fleet-shared";
            };
          };
        };
      };
      srvCfg = syntheticSelf.nixosConfigurations.srv.config;
      srvReadOnlyProxyCfg = syntheticSelf.nixosConfigurations.srvReadOnlyProxy.config;
      srvStage2aCfg = syntheticSelf.nixosConfigurations.srvStage2a.config;
      cliCfg = syntheticSelf.nixosConfigurations.cli.config;
      vpsCfg = syntheticSelf.nixosConfigurations.vps.config;
      srvVhosts = srvCfg.services.nginx.virtualHosts;
      roVhosts = srvReadOnlyProxyCfg.services.nginx.virtualHosts;
      roDeployLogs = roVhosts.deploy-logs-readonly;
      roHydra = roVhosts.hydra-readonly;
      roHydraProxiedLocations = lib.filter (loc: (loc.proxyPass or null) != null) (
        builtins.attrValues roHydra.locations
      );
      srvSvc = srvCfg.systemd.services;
      cliSvc = cliCfg.systemd.services;
      vpsSvc = vpsCfg.systemd.services;
      srvCriticalUnits = srvCfg.sebastianrasor.deploy.rollback.criticalUnits;
      srvHealthUnits = builtins.fromJSON srvCfg.environment.etc."deploy-agent/health-units.json".text;
      srvHydraQueueUnit = lib.findFirst (
        u: u.unit == "hydra-queue-runner.service"
      ) null srvHealthUnits.stateful_units;
      carbonCfg = self.nixosConfigurations.carbon.config;
      nepheleCfg = self.nixosConfigurations.nephele.config;
      carbonHealth = builtins.fromJSON carbonCfg.environment.etc."deploy-agent/health-units.json".text;
      carbonUnitNames = map (u: u.unit) carbonHealth.stateful_units;
      carbonImmichUnit = lib.findFirst (
        u: u.unit == "immich-server.service"
      ) null carbonHealth.stateful_units;
      carbonPaperlessUnit = lib.findFirst (
        u: u.unit == "paperless-web.service"
      ) null carbonHealth.stateful_units;
      srvServerKey = srvCfg.sops.secrets."deploy/irohKeys/server";
      srvAgentKey = srvCfg.sops.secrets."deploy/irohKeys/srv";
      cliAgentKey = cliCfg.sops.secrets."deploy/irohKeys/cli";
      vpsAgentKey = vpsCfg.sops.secrets."deploy/irohKeys/vps";
      hydraJobsetsJson =
        builtins.fromJSON
          (import ./nixos-modules/services/hydra/jobsets.nix {
            pulls = builtins.toFile "synthetic-pulls.json" (
              builtins.toJSON {
                "1" = {
                  title = "Same-repo branch with slash";
                  head = {
                    ref = "agy/test-branch";
                    repo.full_name = "sebastianrasor/nix-config";
                  };
                };
                "2" = {
                  title = "Fork PR";
                  head = {
                    ref = "feature";
                    repo.full_name = "contributor/nix-config";
                  };
                };
                "3" = {
                  title = "Deleted fork PR";
                  head = {
                    ref = "feature";
                    repo = null;
                  };
                };
              }
            );
          }).jobsets.json;
    in
    assert srvSvc ? deploy-server;
    assert !(srvSvc ? hydra-deploy-status);
    assert srvSvc ? deploy-agent;
    assert !(srvSvc ? deploy-client);
    assert cliSvc ? deploy-agent;
    assert !(cliSvc ? deploy-client);
    assert vpsSvc ? deploy-agent;
    assert srvServerKey.owner == "hydra";
    assert srvServerKey.group == "hydra";
    assert srvServerKey.mode == "0400";
    assert srvServerKey.path == "/run/secrets/deploy/irohKeys/server";
    assert srvAgentKey.owner == "root";
    assert srvAgentKey.group == "root";
    assert srvAgentKey.mode == "0400";
    assert srvAgentKey.path == "/run/secrets/deploy/irohKeys/srv";
    assert cliAgentKey.owner == "root";
    assert cliAgentKey.group == "root";
    assert cliAgentKey.mode == "0400";
    assert cliAgentKey.path == "/run/secrets/deploy/irohKeys/cli";
    assert vpsAgentKey.owner == "root";
    assert vpsAgentKey.group == "root";
    assert vpsAgentKey.mode == "0400";
    assert vpsAgentKey.path == "/run/secrets/deploy/irohKeys/vps";
    assert lib.elem 5353 cliCfg.networking.firewall.allowedUDPPorts;
    assert lib.elem 5353 srvStage2aCfg.networking.firewall.allowedUDPPorts;
    assert !(lib.elem 5353 vpsCfg.networking.firewall.allowedUDPPorts);
    assert lib.hasInfix "--disable-mdns" vpsSvc.deploy-agent.serviceConfig.ExecStart;
    assert !srvCfg.services.nats.enable;
    assert !(srvVhosts ? deploy-logs-readonly);
    assert !(srvVhosts ? hydra-readonly);
    assert roVhosts ? deploy-logs-readonly;
    assert roVhosts ? hydra-readonly;
    assert (lib.head roDeployLogs.listen).port == 9143;
    assert lib.hasInfix "allow 172.30.0.2;" roDeployLogs.extraConfig;
    assert lib.hasInfix "deny all;" roDeployLogs.extraConfig;
    assert lib.hasInfix "limit_except GET HEAD" roDeployLogs.locations."/".extraConfig;
    assert (lib.head roHydra.listen).port == 9144;
    assert lib.hasInfix "allow 172.30.0.2;" roHydra.extraConfig;
    assert lib.hasInfix "deny all;" roHydra.extraConfig;
    assert roHydra.locations."/".return == "404";
    assert !(lib.any (lib.hasInfix "push") (builtins.attrNames roHydra.locations));
    assert roHydraProxiedLocations != [ ];
    assert lib.all (loc: !(loc.recommendedProxySettings or true)) roHydraProxiedLocations;
    assert lib.all (
      loc: lib.hasInfix "proxy_set_header Host $host:$server_port;" loc.extraConfig
    ) roHydraProxiedLocations;
    assert lib.all (
      loc: lib.hasInfix "proxy_set_header X-Forwarded-Host $host:$server_port;" loc.extraConfig
    ) roHydraProxiedLocations;
    assert lib.all (
      loc: lib.hasInfix "proxy_set_header X-Forwarded-Port $server_port;" loc.extraConfig
    ) roHydraProxiedLocations;
    assert lib.any (lib.hasInfix "^/log/") (builtins.attrNames roHydra.locations);
    assert lib.any (lib.hasInfix "^/runcommandlog/") (builtins.attrNames roHydra.locations);
    assert lib.any (lib.hasInfix "/step/") (builtins.attrNames roHydra.locations);
    assert srvSvc.hydra-evaluator.environment.NIX_USER_CONF_FILES == "/run/secrets/hydra-nix.conf";
    assert srvCfg.services.hydra.evaluatorSettings.evaluator_max_memory_size == 8192;
    assert srvCfg.services.hydra.evaluatorSettings.max_concurrent_evals == 2;
    assert lib.hasInfix "extra-access-tokens = github.com=pat"
      srvCfg.sops.templates."hydra/nix.conf".content;
    assert srvCfg.sops.templates."hydra/nix.conf".owner == "hydra";
    assert srvCfg.sops.templates."hydra/nix.conf".group == "hydra";
    assert srvCfg.sops.templates."hydra/nix.conf".mode == "0440";
    assert hydraJobsetsJson.main.checkinterval == 60;
    assert hydraJobsetsJson.main.flake == "github:sebastianrasor/nix-config/main";
    assert hydraJobsetsJson.pr-1.flake == "github:sebastianrasor/nix-config/agy/test-branch";
    assert hydraJobsetsJson.pr-1.checkinterval == 60;
    assert hydraJobsetsJson.pr-2.flake == "github:sebastianrasor/nix-config/pull/2/head";
    assert hydraJobsetsJson.pr-3.flake == "github:sebastianrasor/nix-config/pull/3/head";
    assert !(lib.hasInfix "--legacy-nats-url" srvSvc.deploy-server.serviceConfig.ExecStart);
    assert !(lib.elem "nats.service" srvSvc.deploy-server.after);
    assert lib.elem "harmonia.socket" srvCriticalUnits;
    assert !(lib.elem "harmonia.service" srvCriticalUnits);
    assert !(lib.elem "tailscaled.service" srvCriticalUnits);
    assert !(lib.elem "tailscaled.service" cliCfg.sebastianrasor.deploy.rollback.criticalUnits);
    assert lib.isString srvSvc.deploy-server.serviceConfig.ExecStart;
    assert lib.hasInfix "--harmonia-url http://127.0.0.1:5000"
      srvSvc.deploy-server.serviceConfig.ExecStart;
    assert !(lib.hasInfix "0.0.0.0" srvSvc.deploy-server.serviceConfig.ExecStart);
    assert lib.hasInfix srvServerKey.path srvSvc.deploy-server.serviceConfig.ExecStart;
    assert srvSvc.deploy-server.serviceConfig.NoNewPrivileges;
    assert !(srvSvc.deploy-server.serviceConfig.PrivateTmp or false);
    assert lib.isString srvSvc.deploy-agent.serviceConfig.ExecStart;
    assert lib.hasInfix srvAgentKey.path srvSvc.deploy-agent.serviceConfig.ExecStart;
    assert lib.isString cliSvc.deploy-agent.serviceConfig.ExecStart;
    assert lib.hasInfix cliAgentKey.path cliSvc.deploy-agent.serviceConfig.ExecStart;
    assert lib.isString vpsSvc.deploy-agent.serviceConfig.ExecStart;
    assert lib.hasInfix vpsAgentKey.path vpsSvc.deploy-agent.serviceConfig.ExecStart;
    assert
      srvCfg.environment.etc."deploy-agent/critical-units.json".text == builtins.toJSON srvCriticalUnits;
    assert
      cliCfg.environment.etc."deploy-agent/critical-units.json".text
      == builtins.toJSON cliCfg.sebastianrasor.deploy.rollback.criticalUnits;
    assert lib.hasInfix "--fleet-shared-peer vps" srvSvc.deploy-server.serviceConfig.ExecStart;
    assert !(lib.hasInfix "--fleet-shared-peer cli" srvSvc.deploy-server.serviceConfig.ExecStart);
    assert srvHealthUnits.soak_secs == 15;
    assert srvHealthUnits.unas_host == null;
    assert srvHealthUnits.critical_units == srvCriticalUnits;
    assert srvHydraQueueUnit != null;
    assert !(srvHydraQueueUnit ? soak_secs);
    assert carbonCfg.sebastianrasor.deploy.rollback.confirmTimeoutSeconds == 90;
    assert nepheleCfg.sebastianrasor.deploy.peerHoldScope == "fleet-shared";
    assert lib.hasInfix "--fleet-shared-peer nephele"
      carbonCfg.systemd.services.deploy-server.serviceConfig.ExecStart;
    assert carbonHealth.unas_host == "10.0.0.103";
    assert lib.elem "redis-immich.service" carbonUnitNames;
    assert carbonImmichUnit != null && carbonImmichUnit.soak_secs == 30;
    assert lib.elem "pocket-id.service" carbonUnitNames;
    assert lib.elem "pocket-id-provision.service" carbonUnitNames;
    assert lib.elem "redis-paperless.service" carbonUnitNames;
    assert carbonPaperlessUnit != null && carbonPaperlessUnit.soak_secs == 30;
    assert !(lib.elem "hydra-auto-merge.service" carbonUnitNames);
    assert !(lib.elem "hydra-send-stats.service" carbonUnitNames);
    assert !(lib.elem "tailscaled.service" carbonUnitNames);
    assert !(lib.elem "tailscaled.service" carbonHealth.critical_units);
    assert lib.elem "noauto" carbonCfg.fileSystems."/srv/immich/backups".options;
    assert lib.elem "x-systemd.automount" carbonCfg.fileSystems."/srv/immich/backups".options;
    assert lib.elem "noauto" carbonCfg.fileSystems."/srv/immich/upload".options;
    assert lib.elem "x-systemd.automount" carbonCfg.fileSystems."/srv/immich/upload".options;
    assert lib.elem "noauto" carbonCfg.fileSystems."/media/pocket-id".options;
    assert lib.elem "x-systemd.automount" carbonCfg.fileSystems."/media/pocket-id".options;
    pkgs.runCommand "check-deploy-iroh-eval" { } ''
      touch "$out"
    '';
  antigravitySandboxEvalTest =
    let
      carbonCfg = self.nixosConfigurations.carbon.config;
      guestCfg = carbonCfg.microvm.vms.antigravity-sandbox.config.config;
      rules = guestCfg.systemd.tmpfiles.rules;
      hasRulePrefix = prefix: lib.any (lib.hasPrefix prefix) rules;
      vars = guestCfg.environment.sessionVariables;
    in
    assert carbonCfg.sebastianrasor.antigravity-sandbox.stateVolumeSize == 65536;
    assert carbonCfg.sebastianrasor.antigravity-sandbox.autoUpdate.timeoutSeconds == 10800;
    assert hasRulePrefix "L+ /var/lib/antigravity/home/workspace/AGENTS.md";
    assert hasRulePrefix "L+ /var/lib/antigravity/home/.gemini/config/rules/fish-shell.md";
    assert hasRulePrefix "L+ /var/lib/antigravity/home/ha-monitor/workspace/AGENTS.md";
    assert hasRulePrefix "L+ /var/lib/antigravity/home/.cargo/config.toml";
    assert hasRulePrefix "L+ /var/lib/antigravity/home/.config/agy-ws/includes.json";
    assert hasRulePrefix "d /var/lib/antigravity/home/.config/gcloud 0700";
    assert lib.any (
      pkg: lib.hasPrefix "google-cloud-sdk-" (pkg.name or "")
    ) guestCfg.environment.systemPackages;
    assert hasRulePrefix "r /var/lib/antigravity/home/workspace/.agents/rules/sandbox-environment.md";
    assert hasRulePrefix
      "r /var/lib/antigravity/home/.config/systemd/user/antigravity-cli-daemon.service";
    assert hasRulePrefix "R /var/lib/antigravity/home/.cache/cargo-target";
    assert !(hasRulePrefix "L+ /var/lib/antigravity/home/.gemini/antigravity-cli/settings.json");
    assert guestCfg.systemd.services ? antigravity-settings-sync;
    assert guestCfg.systemd.services ? cargo-clean-all;
    assert guestCfg.systemd.services ? agy-conversations-clean;
    assert guestCfg.systemd.timers ? cargo-clean-all;
    assert guestCfg.systemd.timers ? agy-conversations-clean;
    assert guestCfg.systemd.user.services ? antigravity-cli-daemon;
    assert guestCfg.systemd.user.services.antigravity-cli-daemon.enableDefaultPath == false;
    assert
      !(lib.hasInfix ''Environment="PATH=''
        guestCfg.systemd.user.units."antigravity-cli-daemon.service".text
      );
    assert vars.CARGO_INCREMENTAL == "0";
    assert vars.SCCACHE_CACHE_SIZE == "6G";
    assert vars.SCCACHE_DIR == "/var/lib/antigravity/home/.cache/sccache";
    assert vars.NO_COLOR == "1";
    assert vars ? ESPHOME_DATA_DIR;
    assert vars ? PLATFORMIO_CORE_DIR;
    assert !(vars ? BASH_ENV);
    assert !(vars ? CARGO_TARGET_DIR);
    pkgs.runCommand "check-antigravity-sandbox-eval" { } ''
      touch "$out"
    '';
  esphomeEvalTest =
    let
      evalNixos = import (pkgs.path + "/nixos/lib/eval-config.nix");
      acmeModule = ./nixos-modules/services/acme.nix;
      reverseProxyModule = ./nixos-modules/services/reverse-proxy.nix;
      esphomeModule = ./nixos-modules/services/esphome.nix;
      constants = {
        domain = "example.test";
      };
      evaluated = evalNixos {
        system = "x86_64-linux";
        modules = [
          (lib.modules.importApply acmeModule { inherit constants; })
          (lib.modules.importApply reverseProxyModule { inherit constants; })
          (lib.modules.importApply esphomeModule { inherit constants; })
          {
            options.sebastianrasor = {
              secrets.enable = lib.mkEnableOption "secrets";
              persistence.directories = lib.mkOption {
                type = lib.types.listOf lib.types.anything;
                default = [ ];
              };
            };
            options.sops = {
              secrets = lib.mkOption {
                type = lib.types.attrsOf (
                  lib.types.submodule (
                    { name, ... }:
                    {
                      options = {
                        path = lib.mkOption {
                          type = lib.types.str;
                          default = "/run/secrets/${name}";
                        };
                        owner = lib.mkOption {
                          type = lib.types.str;
                          default = "root";
                        };
                        group = lib.mkOption {
                          type = lib.types.str;
                          default = "root";
                        };
                        mode = lib.mkOption {
                          type = lib.types.str;
                          default = "0400";
                        };
                        restartUnits = lib.mkOption {
                          type = lib.types.listOf lib.types.str;
                          default = [ ];
                        };
                      };
                    }
                  )
                );
                default = { };
              };
              templates = lib.mkOption {
                type = lib.types.attrsOf (
                  lib.types.submodule (
                    { name, ... }:
                    {
                      options = {
                        owner = lib.mkOption {
                          type = lib.types.str;
                          default = "root";
                        };
                        group = lib.mkOption {
                          type = lib.types.str;
                          default = "root";
                        };
                        mode = lib.mkOption {
                          type = lib.types.str;
                          default = "0400";
                        };
                        content = lib.mkOption {
                          type = lib.types.str;
                          default = "";
                        };
                        path = lib.mkOption {
                          type = lib.types.str;
                          default = "/run/secrets/rendered/${name}";
                        };
                        file = lib.mkOption {
                          type = lib.types.str;
                          default = "/nix/store/dummy-${name}";
                        };
                        restartUnits = lib.mkOption {
                          type = lib.types.listOf lib.types.str;
                          default = [ ];
                        };
                      };
                    }
                  )
                );
                default = { };
              };
              placeholder = lib.mkOption {
                type = lib.types.attrsOf lib.types.str;
                default = { };
              };
            };
            config = {
              fileSystems."/" = {
                device = "/dev/null";
                fsType = "tmpfs";
              };
              boot.loader.systemd-boot.enable = true;
              networking.hostName = "srv";
              system.stateVersion = "25.11";
              nixpkgs.pkgs = pkgs;
              sops.placeholder = {
                "cloudflare/dnsApiToken" = "<cf-token>";
                "esphome/apiEncryptionKey" = "<api-key>";
                "esphome/wifiSsid" = "<wifi-ssid>";
                "esphome/wifiPassword" = "<wifi-password>";
                "esphome/threadTlv" = "<thread-tlv>";
              };
              sebastianrasor = {
                secrets.enable = true;
                acme.enable = true;
                reverse-proxy = {
                  enable = true;
                  baseDomainName = "ts.example.test";
                };
                esphome.enable = true;
              };
            };
          }
        ];
      };
      cfg = evaluated.config;
      domain = "esphome.lan.example.test";
      vhost = cfg.services.nginx.virtualHosts.${domain};
      expectedSubnets = [
        "10.0.107.0/24"
        "fd4d:91d0:5158::/48"
        "100.64.0.0/10"
        "fd7a:115c:a1e0::/48"
        "127.0.0.1"
        "::1"
      ];
      expectedSecrets = [
        "esphome/apiEncryptionKey"
        "esphome/wifiSsid"
        "esphome/wifiPassword"
        "esphome/threadTlv"
        "esphome/firmwareToken"
      ];
      listenEntries = vhost.listen or [ ];
      hasListen =
        addr: lib.any (entry: entry.addr == addr && entry.port == 8443 && entry.ssl == true) listenEntries;
    in
    assert cfg.security.acme.certs ? ${domain};
    assert vhost.onlySSL == true;
    assert hasListen "0.0.0.0";
    assert hasListen "[::]";
    assert lib.hasInfix "gzip off;" vhost.extraConfig;
    assert lib.hasInfix "autoindex off;" vhost.extraConfig;
    assert lib.all (s: lib.hasInfix "allow ${s};" vhost.extraConfig) expectedSubnets;
    assert lib.hasInfix "deny all;" vhost.extraConfig;
    assert lib.elem 8443 cfg.networking.firewall.allowedTCPPorts;
    assert !(lib.elem 443 cfg.networking.firewall.allowedTCPPorts);
    assert cfg.systemd.services.esphome-firmware-build.serviceConfig.PrivateNetwork == true;
    assert cfg.systemd.services.esphome-firmware-build.serviceConfig.RemainAfterExit == true;
    assert builtins.length cfg.systemd.services.esphome-firmware-build.restartTriggers == 2;
    assert lib.elem "esphome-firmware-build.service"
      cfg.sops.secrets."esphome/firmwareToken".restartUnits;
    assert lib.elem "esphome-firmware-build.service"
      cfg.sops.templates."esphome-secrets.json".restartUnits;
    assert lib.all (k: cfg.sops.secrets ? ${k}) expectedSecrets;
    assert lib.elem "esphome-builder" cfg.users.users.nginx.extraGroups;
    pkgs.runCommand "check-esphome-eval" { } ''
      touch "$out"
    '';
  irohIngressEvalTest =
    let
      carbonCfg = self.nixosConfigurations.carbon.config;
      nepheleCfg = self.nixosConfigurations.nephele.config;
      sakuraCfg = self.nixosConfigurations.sakura.config;
      publicDomains = [
        "www.sebastianrasor.com"
        "sebastianrasor.com"
        "tranquil.rasor.us"
        "headscale.rasor.us"
        "id.rasor.app"
        "immich.rasor.us"
        "hydra-webhook.rasor.us"
      ];
      publicVhosts = publicDomains ++ [ "_" ];
      hasListenEntry =
        vhost: addr: port: proxyProtocol:
        lib.any (
          entry:
          entry.addr == addr
          && entry.port == port
          && entry.ssl == true
          && (entry.proxyProtocol or false) == proxyProtocol
        ) (vhost.listen or [ ]);
      edgeConfig = nepheleCfg.environment.etc."iroh-ingress/edge.json".source;
      originConfig = carbonCfg.environment.etc."iroh-ingress/origin.json".source;
      nginxConfig = carbonCfg.environment.etc."nginx/nginx.conf".source;
      nepheleHostnames = lib.concatLists (builtins.attrValues nepheleCfg.networking.hosts);
    in
    assert nepheleCfg.sebastianrasor.iroh-ingress.edge.enable == true;
    assert !nepheleCfg.sebastianrasor.iroh-ingress.origin.enable;
    assert carbonCfg.sebastianrasor.iroh-ingress.origin.enable == true;
    assert !carbonCfg.sebastianrasor.iroh-ingress.edge.enable;
    assert !sakuraCfg.sebastianrasor.iroh-ingress.edge.enable;
    assert !sakuraCfg.sebastianrasor.iroh-ingress.origin.enable;
    assert !(nepheleCfg.systemd.network.netdevs ? "50-wg0");
    assert !(carbonCfg.systemd.network.netdevs ? "50-wg0");
    assert !nepheleCfg.networking.nat.enable;
    assert !(lib.any (d: lib.elem d nepheleHostnames) publicDomains);
    assert
      lib.elem 80 nepheleCfg.networking.firewall.allowedTCPPorts
      && lib.elem 443 nepheleCfg.networking.firewall.allowedTCPPorts;
    assert
      lib.elem 3478 nepheleCfg.networking.firewall.allowedUDPPorts
      && lib.elem 51820 nepheleCfg.networking.firewall.allowedUDPPorts;
    assert !(lib.elem 8010 nepheleCfg.networking.firewall.allowedTCPPorts);
    assert nepheleCfg.systemd.services ? iroh-ingress && nepheleCfg.systemd.services ? tailscale-stun;
    assert carbonCfg.systemd.services ? iroh-ingress;
    assert lib.elem "iroh-ingress.service" nepheleCfg.sebastianrasor.deploy.rollback.criticalUnits;
    assert lib.elem "tailscale-stun.service" nepheleCfg.sebastianrasor.deploy.rollback.criticalUnits;
    assert lib.elem "iroh-ingress.service" carbonCfg.sebastianrasor.deploy.rollback.criticalUnits;
    assert
      lib.elem "tcp_bbr" nepheleCfg.boot.kernelModules
      && nepheleCfg.boot.kernel.sysctl."net.core.default_qdisc" == "fq"
      && nepheleCfg.boot.kernel.sysctl."net.ipv4.tcp_congestion_control" == "bbr";
    assert
      lib.elem "AF_NETLINK" nepheleCfg.systemd.services.iroh-ingress.serviceConfig.RestrictAddressFamilies
      && lib.elem "AF_NETLINK" carbonCfg.systemd.services.iroh-ingress.serviceConfig.RestrictAddressFamilies;
    assert carbonCfg.services.postgresql.settings.max_connections >= 300;
    assert !(lib.elem "tcp_bbr" sakuraCfg.boot.kernelModules);
    assert lib.hasInfix "set_real_ip_from 127.0.0.1;" carbonCfg.services.nginx.commonHttpConfig;
    assert lib.hasInfix "set_real_ip_from ::1;" carbonCfg.services.nginx.commonHttpConfig;
    assert lib.hasInfix "real_ip_header proxy_protocol;" carbonCfg.services.nginx.commonHttpConfig;
    assert lib.all (d: lib.elem d carbonCfg.networking.hosts."127.0.0.1") publicDomains;
    assert lib.all (d: lib.elem d carbonCfg.networking.hosts."::1") publicDomains;
    assert lib.all (
      name:
      let
        vhost = carbonCfg.services.nginx.virtualHosts.${name};
      in
      hasListenEntry vhost "127.0.0.1" 4443 true
      && hasListenEntry vhost "[::1]" 4443 true
      && hasListenEntry vhost "0.0.0.0" 443 false
    ) publicVhosts;
    assert
      !(lib.any (entry: (entry.port or null) == 4443) (
        carbonCfg.services.nginx.virtualHosts."hydra.ts.rasor.us".listen or [ ]
      ));
    assert carbonCfg.services.headscale.settings.derp.server.stun_listen_addr == "127.0.0.1:3478";
    assert !carbonCfg.systemd.network.config.networkConfig.ManageForeignRoutes;
    assert !carbonCfg.systemd.network.config.networkConfig.ManageForeignRoutingPolicyRules;
    assert !nepheleCfg.systemd.network.config.networkConfig.ManageForeignRoutingPolicyRules;
    assert carbonCfg.systemd.network.networks."50-tailscale".linkConfig.Unmanaged;
    assert nepheleCfg.systemd.network.networks."50-tailscale".linkConfig.Unmanaged;
    assert
      carbonCfg.systemd.services ? tailscaled-policy-rules
      && nepheleCfg.systemd.services ? tailscaled-policy-rules;
    assert !(self.nixosConfigurations.dahlia.config.systemd.services ? tailscaled-policy-rules);
    assert lib.hasInfix "--resolve" carbonCfg.systemd.services.headscale.preStart;
    assert (carbonCfg.systemd.services.headscale.environment.GODEBUG or "") == "netdns=go";
    assert lib.elem "headscale.service" carbonCfg.systemd.services.tailscaled-policy-rules.after;
    assert !carbonCfg.services.headscale.settings.oidc.only_start_if_oidc_is_available;
    assert lib.elem "systemd-networkd.service"
      carbonCfg.systemd.services.tailscaled-policy-rules.wantedBy;
    pkgs.runCommand "check-iroh-ingress-eval" { } ''
      for domain in ${lib.escapeShellArgs publicDomains}; do
        grep -qF "$domain" ${edgeConfig}
      done
      grep -qF '"quic_port": 51820' ${edgeConfig}
      ! grep -qF '.ts.rasor.us' ${edgeConfig}
      grep -qF 'nephele.rasor.us:51820' ${originConfig}
      grep -qF '127.0.0.1:4443' ${originConfig}
      test -e ${nginxConfig}
      touch "$out"
    '';
  pocketIdEvalTest =
    let
      carbonCfg = self.nixosConfigurations.carbon.config;
      nginxConfig = carbonCfg.environment.etc."nginx/nginx.conf".source;
    in
    assert lib.elem "id.rasor.app" carbonCfg.sebastianrasor.acme.extraDomainNames;
    assert carbonCfg.services.pocket-id.credentials.STATIC_API_KEY == "/run/pocket-id-apikey/key";
    assert carbonCfg.systemd.services.pocket-id-provision.serviceConfig.IPAddressDeny == "any";
    assert carbonCfg.systemd.services.pocket-id-provision.serviceConfig.IPAddressAllow == "localhost";
    assert carbonCfg.systemd.services.pocket-id-provision.serviceConfig.MemoryDenyWriteExecute == true;
    assert carbonCfg.sebastianrasor.pocket-id.clients ? actual;
    assert carbonCfg.sebastianrasor.pocket-id.clients ? homebox;
    assert carbonCfg.services.actual.settings.openId.discoveryURL == "https://id.rasor.app";
    assert carbonCfg.services.actual.settings.enforceOpenId == true;
    assert carbonCfg.services.actual.settings.allowedLoginMethods == [ "openid" ];
    assert
      carbonCfg.systemd.services.actual.environment.ACTUAL_OPENID_CLIENT_SECRET_FILE
      == "%d/oidc-client-secret";
    assert lib.any (lib.hasPrefix "oidc-client-secret:")
      carbonCfg.systemd.services.actual.serviceConfig.LoadCredential;
    assert carbonCfg.services.homebox.settings.HBOX_OIDC_ISSUER_URL == "https://id.rasor.app";
    assert carbonCfg.services.homebox.settings.HBOX_OIDC_AUTO_REDIRECT == "true";
    assert carbonCfg.services.homebox.settings.HBOX_OPTIONS_ALLOW_LOCAL_LOGIN == "false";
    assert carbonCfg.services.homebox.secrets ? HBOX_AUTH_API_KEY_PEPPER;
    assert carbonCfg.services.homebox.secrets ? HBOX_OIDC_CLIENT_SECRET;
    assert lib.hasInfix "<provider pocket-id>" carbonCfg.services.hydra.extraConfig;
    assert !(lib.hasInfix "<provider authentik>" carbonCfg.services.hydra.extraConfig);
    assert lib.hasInfix "local_auth_enabled = 0" carbonCfg.services.hydra.extraConfig;
    assert lib.hasInfix "require_nbf = 0" carbonCfg.services.hydra.extraConfig;
    assert
      carbonCfg.services.paperless.settings.PAPERLESS_LOGOUT_REDIRECT_URL
      == "https://id.rasor.app/api/oidc/end-session";
    assert carbonCfg.services.paperless.settings.PAPERLESS_DISABLE_REGULAR_LOGIN == true;
    assert carbonCfg.services.paperless.settings.PAPERLESS_REDIRECT_LOGIN_TO_SSO == true;
    assert lib.hasInfix "https://id.rasor.app/.well-known/openid-configuration"
      carbonCfg.sops.templates."paperless.env".content;
    assert lib.hasInfix ''"email_authentication":true''
      carbonCfg.sops.templates."paperless.env".content;
    assert carbonCfg.sebastianrasor.pocket-id.clients ? immich;
    assert carbonCfg.services.immich.settings.oauth.enabled == true;
    assert carbonCfg.services.immich.settings.oauth.autoLaunch == true;
    assert carbonCfg.services.immich.settings.oauth.issuerUrl == "https://id.rasor.app";
    assert carbonCfg.services.immich.settings.oauth.signingAlgorithm == "RS256";
    assert carbonCfg.services.immich.settings.oauth.profileSigningAlgorithm == "none";
    assert carbonCfg.services.immich.settings.oauth.tokenEndpointAuthMethod == "client_secret_post";
    assert carbonCfg.services.immich.settings.passwordLogin.enabled == false;
    assert !carbonCfg.services.immich.ignoreDBConfig;
    assert carbonCfg.services.tranquil-pds.settings.sso.oidc.issuer == "https://id.rasor.app";
    assert carbonCfg.services.tranquil-pds.settings.sso.oidc.client_id == "tranquil-pds";
    assert carbonCfg.services.vaultwarden.config.SSO_AUTHORITY == "https://id.rasor.app";
    assert carbonCfg.services.vaultwarden.config.SSO_CLIENT_ID == "vaultwarden";
    assert carbonCfg.services.vaultwarden.config.SSO_ONLY == true;
    assert carbonCfg.services.headscale.settings.oidc.issuer == "https://id.rasor.app";
    assert carbonCfg.services.headscale.settings.oidc.client_id == "headscale";
    assert lib.hasInfix "https://id.rasor.app/.well-known/openid-configuration"
      carbonCfg.systemd.services.headscale.preStart;
    assert lib.hasInfix "id.rasor.app:443:127.0.0.1,::1" carbonCfg.systemd.services.headscale.preStart;
    pkgs.runCommand "check-pocket-id-eval"
      {
        nativeBuildInputs = [ pkgs.python3 ];
      }
      ''
        python3 - "${nginxConfig}" <<'PY'
        import sys

        text = open(sys.argv[1], "r", encoding="utf-8").read()
        blocks = []
        i = 0
        while True:
            idx = text.find("server {", i)
            if idx == -1:
                break
            depth = 0
            for j in range(idx, len(text)):
                if text[j] == "{":
                    depth += 1
                elif text[j] == "}":
                    depth -= 1
                    if depth == 0:
                        blocks.append(text[idx : j + 1])
                        i = j + 1
                        break
            else:
                raise AssertionError("unterminated server block in nginx.conf")

        matches = [
            b
            for b in blocks
            if "server_name id.rasor.app;" in b and "return 301 https://$host$request_uri;" not in b
        ]
        assert len(matches) == 1, f"expected 1 id.rasor.app TLS server block, got {len(matches)}"
        server_block = matches[0]
        loc_idx = server_block.find("location / {")
        assert loc_idx != -1, "missing location / block in id.rasor.app server block"
        depth = 0
        loc_block = None
        for j in range(loc_idx, len(server_block)):
            if server_block[j] == "{":
                depth += 1
            elif server_block[j] == "}":
                depth -= 1
                if depth == 0:
                    loc_block = server_block[loc_idx : j + 1]
                    break
        assert loc_block is not None, "unterminated location / block"
        assert 'proxy_set_header X-API-Key "";' in loc_block, (
            f'missing X-API-Key strip inside location /:\n{loc_block}'
        )
        PY
        touch "$out"
      '';
  workaroundsTrackedTest =
    let
      permanentOverlays = [
        "crane.nix"
        "default.nix"
        "packages.nix"
      ];
      overlayFiles = lib.pipe (builtins.readDir ./overlays) [
        (lib.filterAttrs (name: type: type == "regular" && lib.hasSuffix ".nix" name))
        builtins.attrNames
        (lib.filter (name: !(lib.elem name permanentOverlays)))
      ];
      workaroundsText = builtins.readFile ./WORKAROUNDS.md;
      untrackedOverlays = lib.filter (
        name: !(lib.hasInfix "overlays/${name}" workaroundsText)
      ) overlayFiles;
    in
    assert lib.assertMsg (untrackedOverlays == [ ]) (
      "Temporary overlay(s) missing from WORKAROUNDS.md: "
      + lib.concatStringsSep ", " (map (name: "overlays/${name}") untrackedOverlays)
    );
    pkgs.runCommand "check-workarounds-tracked" { } ''
      touch "$out"
    '';
in
packages
// packageChecks
// lib.optionalAttrs (packages ? nix-deploy) {
  nix-deploy-agent = packages.nix-deploy.passthru.agent;
}
// lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
  antigravity-sandbox-eval = antigravitySandboxEvalTest;
  deploy-iroh-eval = deployEvalTest;
  esphome-eval = esphomeEvalTest;
  iroh-ingress-eval = irohIngressEvalTest;
  pocket-id-eval = pocketIdEvalTest;
  workarounds-tracked = workaroundsTrackedTest;
}
// {
  formatting =
    pkgs.runCommand "check-formatting"
      {
        nativeBuildInputs = with pkgs; [
          fd
          nixfmt
        ];
      }
      ''
        fd -e nix -E hardware-configuration.nix . ${nixSources} -X nixfmt --check
        touch "$out"
      '';
  statix =
    pkgs.runCommand "check-statix"
      {
        nativeBuildInputs = [ pkgs.statix ];
      }
      ''
        statix check -i '**/hardware-configuration.nix' ${nixSources}
        touch "$out"
      '';
}
