{
  constants,
  microvm,
  ...
}:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.antigravity-sandbox;
  tapInterface = "vm-agy";
  guestMac = "02:00:00:00:00:01";
  tailscaleInterface = config.services.tailscale.interfaceName;
  tailscaleTargets = builtins.filter (target: target.viaTailscale) cfg.allowedTargets;
  hostTargets = builtins.filter (target: target.address == cfg.hostAddress) cfg.allowedTargets;

  haMonitorDir = "/var/lib/antigravity/home/ha-monitor";
  haMonitorWorkspace = "${haMonitorDir}/workspace";
  haMonitorReadonlyTools = [
    "ha_get_skill_guide"
    "ha_eval_template"
    "ha_get_state"
    "ha_get_entity"
    "ha_get_device"
    "ha_get_integration"
    "ha_list_floors_areas"
    "ha_search"
    "ha_get_history"
    "ha_get_logs"
    "ha_get_automation_traces"
    "ha_get_system_health"
    "ha_get_overview"
    "ha_get_camera_image"
    "ha_get_todo"
  ];

  guestHosts = builtins.foldl' (
    acc: target:
    if target.hostNames == [ ] then
      acc
    else
      acc
      // {
        ${target.address} = (acc.${target.address} or [ ]) ++ target.hostNames;
      }
  ) { } cfg.allowedTargets;

  antigravitySettingsFile = pkgs.writeText "antigravity-settings.json" (
    builtins.toJSON {
      enableTerminalSandbox = false;
      toolPermission = "always-proceed";
      trustedWorkspaces = [
        "/var/lib/antigravity/home/workspace"
      ]
      ++ lib.optional cfg.haMonitor.enable haMonitorWorkspace;
    }
  );

  haMonitorSettingsFile = pkgs.writeText "ha-monitor-settings.json" (
    builtins.toJSON {
      toolPermission = "request-review";
      permissions = {
        allow = [
          "read_file(${haMonitorWorkspace})"
        ]
        ++ map (tool: "mcp(ha-mcp/${tool})") haMonitorReadonlyTools;
        deny = [
          "command(*)"
          "write_file(*)"
          "read_file(${haMonitorDir}/secrets)"
        ];
      };
    }
  );

  haMonitorVerdictSchemaFile = pkgs.writeText "ha-monitor-verdict-schema.json" (
    builtins.toJSON {
      type = "object";
      properties = {
        alert = {
          type = "boolean";
        };
        severity = {
          type = "string";
          enum = [
            "none"
            "info"
            "warning"
            "critical"
          ];
        };
        fingerprint = {
          type = "string";
        };
        title = {
          type = "string";
        };
        message = {
          type = "string";
        };
        evidence = {
          type = "array";
          items = {
            type = "string";
          };
        };
        suggested_baseline_note = {
          type = "string";
        };
        proposed_actions = {
          type = "array";
          maxItems = 2;
          items = {
            type = "object";
            properties = {
              title = {
                type = "string";
              };
              service = {
                type = "string";
                enum = [
                  "cover.close_cover"
                  "lock.lock"
                  "light.turn_off"
                  "switch.turn_off"
                  "fan.turn_off"
                  "media_player.turn_off"
                  "climate.turn_off"
                  "vacuum.return_to_base"
                ];
              };
              entity_id = {
                type = "string";
              };
            };
            required = [
              "title"
              "service"
              "entity_id"
            ];
            additionalProperties = false;
          };
        };
      };
      required = [
        "alert"
        "severity"
        "fingerprint"
        "title"
        "message"
        "evidence"
        "suggested_baseline_note"
        "proposed_actions"
      ];
      additionalProperties = false;
    }
  );

  haMonitorRuleFile = pkgs.writeText "ha-watchdog.md" ''
    ---
    trigger: always_on
    ---

    You are the read-only Tier-2 Home Assistant anomaly investigator.
    - Read `home-baseline.md` in this workspace to avoid flagging expected household behavior.
    - Verify escalations using read-only `ha-mcp` tools (`ha_get_history`, `ha_get_logs`, `ha_get_automation_traces`, `ha_eval_template`, `ha_get_state`, `ha_get_entity`, `ha_get_device`) before deciding to alert.
    - Do not duplicate alerts already handled by existing native Home Assistant automations unless the automation itself appears broken or silent.
    - Return concise, evidence-backed structured JSON matching the provided schema.
    - When `alert: true` and a safe-direction one-tap action directly resolves the issue, include up to 2 `proposed_actions` (short <=20 char `title`, allowlisted `service`, exact `entity_id`); otherwise return `proposed_actions: []`.
    - When an escalation turns out to be benign or expected, set `alert: false`, `severity: "none"`, `proposed_actions: []`, and provide a one-line `suggested_baseline_note` describing the normal pattern.
  '';

  haMonitorSeedBaselineFile = pkgs.writeText "home-baseline.md" ''
    # Home Baseline

    Document normal household patterns, expected device states, and existing native Home Assistant alerts here so the anomaly monitor avoids false positives.
  '';

  haMonitorAutoArchiveScript = pkgs.writeScript "ha-monitor-auto-archive" ''
    #!${lib.getExe pkgs.python3}
    import json
    import os
    from pathlib import Path
    import sys
    import urllib.request

    data = json.load(sys.stdin)
    cid = str(data.get("conversationId", "")).strip()
    last_input = str(data.get("lastUserInput", ""))
    addr = os.environ.get("ANTIGRAVITY_LS_ADDRESS", "")
    tok = os.environ.get("ANTIGRAVITY_CSRF_TOKEN", "")

    curator_file = Path("${haMonitorDir}/data/curator-conversation-id")
    curator_id = (
        curator_file.read_text(encoding="utf-8").strip() if curator_file.is_file() else ""
    )

    is_curator = (
        (curator_id and cid == curator_id)
        or last_input.startswith("Review these newly staged Tier-2 Home Assistant baseline suggestions")
    )

    if cid and addr and tok and not is_curator:
        req = urllib.request.Request(
            f"http://{addr}/product.v1.ConversationService/UpdateConversation",
            data=json.dumps(
                {
                    "conversationId": cid,
                    "annotations": {"archived": True, "tags": ["ha-monitor-tier2"]},
                }
            ).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Connect-Protocol-Version": "1",
                "x-antigravity-csrf-token": tok,
            },
            method="POST",
        )
        try:
            urllib.request.urlopen(req, timeout=5).read()
        except Exception:
            pass

    print(json.dumps({"decision": "stop"}))
  '';

  haMonitorHooksFile = pkgs.writeText "ha-monitor-hooks.json" (
    builtins.toJSON {
      auto-archive = {
        Stop = [
          {
            type = "command";
            command = "${haMonitorAutoArchiveScript}";
            timeout = 10;
          }
        ];
      };
    }
  );

  haMonitorEnv = {
    HOME = "/var/lib/antigravity/home";
    HA_BASE_URL = cfg.haMonitor.haBaseUrl;
    LLAMA_URL = cfg.haMonitor.llamaUrl;
    HA_MONITOR_DIR = haMonitorDir;
    TIER2_MODEL = cfg.haMonitor.tier2Model;
    AUDIT_MODEL = cfg.haMonitor.auditModel;
    CURATOR_MODEL = cfg.haMonitor.curatorModel;
    AGY_BIN = lib.getExe' pkgs.antigravity-cli "agy";
  };

  mcpConfigFile = pkgs.writeText "mcp_config.json" (
    builtins.toJSON {
      inherit (cfg) mcpServers;
    }
  );

  direnvBashEnvFile = pkgs.writeText "direnv-bash-env" ''
    if [[ -z "''${DIRENV_DIR:-}" && -z "''${_DIRENV_BASH_ENV_LOADING:-}" ]]; then
      _DIRENV_BASH_ENV_LOADING=1
      eval "$(DIRENV_CONFIG=/etc/direnv _DIRENV_BASH_ENV_LOADING=1 ${lib.getExe pkgs.direnv} export bash 2>/dev/null)"
      unset _DIRENV_BASH_ENV_LOADING
    fi
  '';

  jjConfigFile = (pkgs.formats.toml { }).generate "jj-config.toml" {
    user = {
      name = cfg.jj.userName;
      email = cfg.jj.userEmail;
    };
    git.write-change-id-header = false;
  };
in
{
  options.sebastianrasor.antigravity-sandbox = {
    enable = lib.mkEnableOption "sandboxed Antigravity Remote Control MicroVM";

    vmName = lib.mkOption {
      type = lib.types.str;
      default = "antigravity-sandbox";
    };

    hypervisor = lib.mkOption {
      type = lib.types.str;
      default = "cloud-hypervisor";
    };

    vcpu = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
    };

    mem = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2048;
    };

    stateVolumeSize = lib.mkOption {
      type = lib.types.ints.positive;
      default = 4096;
      description = "Size of the persistent guest state volume in MiB.";
    };

    machineId = lib.mkOption {
      type = lib.types.str;
      default = "4a6e7c2b-9f14-4d8e-8a31-6c5b2e9f01a4";
      description = "Stable UUID for the guest /etc/machine-id across ephemeral reboots.";
    };

    vsockCid = lib.mkOption {
      type = lib.types.ints.positive;
      default = 3;
      description = "AF_VSOCK CID (>= 3) for guest-to-host systemd-notify readiness signaling.";
    };

    hostAddress = lib.mkOption {
      type = lib.types.str;
      default = "172.30.0.1";
    };

    guestAddress = lib.mkOption {
      type = lib.types.str;
      default = "172.30.0.2";
    };

    externalInterface = lib.mkOption {
      type = lib.types.str;
      default = lib.head (
        builtins.attrNames config.sebastianrasor.systemd-networkd.interfacesRequiredForOnline
      );
    };

    allowedTargets = lib.mkOption {
      type = lib.types.listOf (
        lib.types.submodule {
          options = {
            address = lib.mkOption {
              type = lib.types.str;
              description = "IPv4 address or CIDR reachable from the MicroVM (for example, Home Assistant over Tailscale or LAN).";
            };

            ports = lib.mkOption {
              type = lib.types.listOf lib.types.port;
              description = "TCP ports allowed on this target.";
            };

            hostNames = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              description = "Hostnames mapped to this address in the MicroVM's /etc/hosts.";
            };

            viaTailscale = lib.mkEnableOption "routing and masquerading traffic to this target over the host's Tailscale interface";
          };
        }
      );
      default = [ ];
    };

    mcpServers = lib.mkOption {
      type = lib.types.attrsOf lib.types.anything;
      default = { };
      description = "Optional MCP server entries written to ~/.gemini/config/mcp_config.json inside the MicroVM.";
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
    };
    nix = {
      enable = lib.mkEnableOption "sandboxed Nix daemon and writable store overlay inside the MicroVM";

      storeVolumeSize = lib.mkOption {
        type = lib.types.ints.positive;
        default = 16384;
        description = "Size of the guest writable /nix/store overlay volume in MiB.";
      };

      varVolumeSize = lib.mkOption {
        type = lib.types.ints.positive;
        default = 1024;
        description = "Size of the guest persistent /nix/var/nix volume in MiB.";
      };
    };

    jj = {
      userName = lib.mkOption {
        type = lib.types.str;
        default = "Antigravity";
        description = "Jujutsu user.name configured inside the MicroVM.";
      };

      userEmail = lib.mkOption {
        type = lib.types.str;
        default = "git@${constants.domain}";
        description = "Jujutsu user.email configured inside the MicroVM.";
      };
    };

    haMonitor = {
      enable = lib.mkEnableOption "two-tier event-driven Home Assistant anomaly monitor";

      haBaseUrl = lib.mkOption {
        type = lib.types.str;
        description = "Base HTTPS/HTTP URL of Home Assistant reachable from the MicroVM.";
      };

      llamaUrl = lib.mkOption {
        type = lib.types.str;
        default = "http://${cfg.hostAddress}:11435";
        description = "Base URL of the Tier-1 llama-server instance.";
      };

      tier2Model = lib.mkOption {
        type = lib.types.str;
        default = "gemini-4-neon-medium";
        description = "Antigravity model slug used for Tier-2 escalation investigations.";
      };

      auditModel = lib.mkOption {
        type = lib.types.str;
        default = "gemini-4-neon-high";
        description = "Antigravity model slug used for scheduled deep audits.";
      };

      auditCalendar = lib.mkOption {
        type = lib.types.str;
        default = "*-*-* 08:00:00";
        description = "systemd OnCalendar schedule for the deep audit.";
      };

      curatorModel = lib.mkOption {
        type = lib.types.str;
        default = "gemini-4-neon-low";
        description = "Antigravity CLI model slug used for scheduled baseline curation.";
      };

      baselineReviewCalendar = lib.mkOption {
        type = lib.types.str;
        default = "*-*-* 08:30:00";
        description = "systemd OnCalendar schedule for reviewing staged baseline notes.";
      };
    };
  };

  imports = [
    microvm.nixosModules.host
  ];

  config = lib.mkMerge [
    {
      microvm.host.enable = lib.mkDefault cfg.enable;
    }

    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = tailscaleTargets == [ ] || config.services.tailscale.enable;
          message = "sebastianrasor.antigravity-sandbox: allowedTargets with viaTailscale = true require services.tailscale.enable = true.";
        }
      ];

      sebastianrasor.persistence.directories = [
        {
          directory = "/var/lib/microvms";
          user = "microvm";
          group = "kvm";
          mode = "0775";
        }
      ];

      systemd = {
        # Sort before 99-ether in systemd-networkd.nix so the TAP interface gets a static IP instead of DHCP.
        network.networks."20-${tapInterface}" = {
          matchConfig.Name = tapInterface;
          address = [ "${cfg.hostAddress}/24" ];
          networkConfig.ConfigureWithoutCarrier = true;
          linkConfig.RequiredForOnline = "no";
        };

        # On impermanence hosts, systemd-tmpfiles-resetup can run before var-lib-microvms.mount
        # is mounted on the first rebuild. Ensure the VM dir exists inside the mount before
        # microvm.nix services chdir into it.
        services."microvm-prepare-${cfg.vmName}" = {
          description = "Prepare persistent state directory for MicroVM '${cfg.vmName}'";
          before = [
            "install-microvm-${cfg.vmName}.service"
            "microvm-set-booted@${cfg.vmName}.service"
          ];
          requiredBy = [
            "install-microvm-${cfg.vmName}.service"
            "microvm-set-booted@${cfg.vmName}.service"
          ];
          unitConfig.RequiresMountsFor = [ "/var/lib/microvms" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
          };
          script = ''
            ${lib.getExe' pkgs.coreutils "install"} -d -o microvm -g kvm -m 0775 /var/lib/microvms/${cfg.vmName}
          '';
        };
      };

      networking = {
        nat = {
          enable = true;
          externalInterface = lib.mkDefault cfg.externalInterface;
          internalInterfaces = [ tapInterface ];
        };

        # Filter sandbox ingress in mangle PREROUTING (before routing, INPUT, and filter FORWARD)
        # so tailscaled restarts inserting ts-forward at the top of filter FORWARD cannot bypass
        # the 100.64.0.0/10 block. Only explicitly allowlisted targets/ports and public internet
        # egress are permitted; Carbon itself and all other LAN/Tailscale hosts are unreachable.
        firewall = {
          interfaces.${tapInterface}.allowedTCPPorts = lib.concatMap (target: target.ports) hostTargets;

          extraCommands = ''
            iptables -w -t mangle -N agy-sandbox-in 2>/dev/null || iptables -w -t mangle -F agy-sandbox-in
            iptables -w -t mangle -A agy-sandbox-in -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
            ${lib.concatMapStringsSep "\n" (
              target:
              lib.concatMapStringsSep "\n" (port: ''
                iptables -w -t mangle -A agy-sandbox-in -d ${target.address} -p tcp --dport ${toString port} -j ACCEPT
              '') target.ports
            ) cfg.allowedTargets}
            iptables -w -t mangle -A agy-sandbox-in -d 10.0.0.0/8 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 172.16.0.0/12 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 192.168.0.0/16 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 100.64.0.0/10 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 169.254.0.0/16 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 127.0.0.0/8 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -d 224.0.0.0/4 -j DROP
            iptables -w -t mangle -A agy-sandbox-in -j ACCEPT

            iptables -w -t mangle -D PREROUTING -i ${tapInterface} -j agy-sandbox-in 2>/dev/null || true
            iptables -w -t mangle -I PREROUTING 1 -i ${tapInterface} -j agy-sandbox-in

            ip6tables -w -t mangle -D PREROUTING -i ${tapInterface} -j DROP 2>/dev/null || true
            ip6tables -w -t mangle -I PREROUTING 1 -i ${tapInterface} -j DROP

            ${lib.optionalString (tailscaleTargets != [ ]) ''
              # Prevent unsolicited inbound connections from tailnet peers into the MicroVM,
              # and clamp TCP MSS to Tailscale's 1280-byte MTU to avoid stalled TLS handshakes.
              iptables -w -t mangle -N agy-sandbox-ts-mangle 2>/dev/null || iptables -w -t mangle -F agy-sandbox-ts-mangle
              iptables -w -t mangle -A agy-sandbox-ts-mangle -i ${tailscaleInterface} -o ${tapInterface} -m conntrack ! --ctstate ESTABLISHED,RELATED -j DROP
              iptables -w -t mangle -A agy-sandbox-ts-mangle -i ${tapInterface} -o ${tailscaleInterface} -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu
              iptables -w -t mangle -D FORWARD -j agy-sandbox-ts-mangle 2>/dev/null || true
              iptables -w -t mangle -I FORWARD 1 -j agy-sandbox-ts-mangle

              # Explicitly permit forwarding and Tailscale-IP masquerading only for allowlisted Tailscale targets/ports.
              iptables -w -N agy-sandbox-ts-fwd 2>/dev/null || iptables -w -F agy-sandbox-ts-fwd
              iptables -w -A agy-sandbox-ts-fwd -i ${tailscaleInterface} -o ${tapInterface} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
              ${lib.concatMapStringsSep "\n" (
                target:
                lib.concatMapStringsSep "\n" (port: ''
                  iptables -w -A agy-sandbox-ts-fwd -i ${tapInterface} -o ${tailscaleInterface} -d ${target.address} -p tcp --dport ${toString port} -j ACCEPT
                '') target.ports
              ) tailscaleTargets}
              iptables -w -D FORWARD -j agy-sandbox-ts-fwd 2>/dev/null || true
              iptables -w -A FORWARD -j agy-sandbox-ts-fwd

              iptables -w -t nat -N agy-sandbox-ts-nat 2>/dev/null || iptables -w -t nat -F agy-sandbox-ts-nat
              ${lib.concatMapStringsSep "\n" (
                target:
                lib.concatMapStringsSep "\n" (port: ''
                  iptables -w -t nat -A agy-sandbox-ts-nat -s ${cfg.guestAddress}/32 -d ${target.address} -p tcp --dport ${toString port} -o ${tailscaleInterface} -j MASQUERADE
                '') target.ports
              ) tailscaleTargets}
              iptables -w -t nat -D POSTROUTING -j agy-sandbox-ts-nat 2>/dev/null || true
              iptables -w -t nat -A POSTROUTING -j agy-sandbox-ts-nat
            ''}
          '';

          extraStopCommands = ''
            iptables -w -t mangle -D PREROUTING -i ${tapInterface} -j agy-sandbox-in 2>/dev/null || true
            iptables -w -t mangle -F agy-sandbox-in 2>/dev/null || true
            iptables -w -t mangle -X agy-sandbox-in 2>/dev/null || true

            ip6tables -w -t mangle -D PREROUTING -i ${tapInterface} -j DROP 2>/dev/null || true

            iptables -w -t mangle -D FORWARD -j agy-sandbox-ts-mangle 2>/dev/null || true
            iptables -w -t mangle -F agy-sandbox-ts-mangle 2>/dev/null || true
            iptables -w -t mangle -X agy-sandbox-ts-mangle 2>/dev/null || true

            iptables -w -D FORWARD -j agy-sandbox-ts-fwd 2>/dev/null || true
            iptables -w -F agy-sandbox-ts-fwd 2>/dev/null || true
            iptables -w -X agy-sandbox-ts-fwd 2>/dev/null || true

            iptables -w -t nat -D POSTROUTING -j agy-sandbox-ts-nat 2>/dev/null || true
            iptables -w -t nat -F agy-sandbox-ts-nat 2>/dev/null || true
            iptables -w -t nat -X agy-sandbox-ts-nat 2>/dev/null || true
          '';
        };
      };

      microvm.vms.${cfg.vmName} = {
        inherit pkgs;
        config = {
          microvm = {
            inherit (cfg)
              hypervisor
              machineId
              mem
              vcpu
              ;
            balloon = true;
            vsock.cid = cfg.vsockCid;
            writableStoreOverlay = lib.mkIf cfg.nix.enable "/nix/.rw-store";
            registerClosure = lib.mkIf cfg.nix.enable false;

            shares = [
              {
                proto = "virtiofs";
                tag = "ro-store";
                source = "/nix/store";
                mountPoint = "/nix/.ro-store";
              }
            ];

            volumes = [
              {
                image = "state.img";
                mountPoint = "/var/lib/antigravity";
                size = cfg.stateVolumeSize;
              }
            ]
            ++ lib.optionals cfg.nix.enable [
              {
                image = "nix-store.img";
                mountPoint = "/nix/.rw-store";
                size = cfg.nix.storeVolumeSize;
              }
              {
                image = "nix-var.img";
                mountPoint = "/nix/var/nix";
                size = cfg.nix.varVolumeSize;
              }
            ];

            interfaces = [
              {
                type = "tap";
                id = tapInterface;
                mac = guestMac;
              }
            ];
          };

          networking = {
            hostName = cfg.vmName;
            enableIPv6 = false;
            useDHCP = false;
            useNetworkd = true;
            hosts = guestHosts;
            nameservers = [
              "1.1.1.1"
              "8.8.8.8"
            ];
            firewall.allowedTCPPorts = [ 22 ];
          };

          systemd = {
            network = {
              enable = true;
              networks."10-eth" = {
                matchConfig.MACAddress = guestMac;
                address = [ "${cfg.guestAddress}/24" ];
                gateway = [ cfg.hostAddress ];
              };
            };

            services = {
              sshd.unitConfig.RequiresMountsFor = [
                "/var/lib/antigravity"
              ];

              nix-daemon = lib.mkIf cfg.nix.enable {
                unitConfig.RequiresMountsFor = [
                  "/nix/var/nix"
                ];
              };

              ha-monitor = lib.mkIf cfg.haMonitor.enable {
                description = "Two-tier event-driven Home Assistant anomaly monitor";
                after = [ "network-online.target" ];
                wants = [ "network-online.target" ];
                wantedBy = [ "multi-user.target" ];
                unitConfig = {
                  RequiresMountsFor = [ "/var/lib/antigravity" ];
                  ConditionPathExists = "${haMonitorDir}/secrets/ha-token";
                };
                environment = haMonitorEnv;
                serviceConfig = {
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe pkgs.ha-monitor} run";
                  Restart = "on-failure";
                  RestartSec = 10;
                };
              };

              ha-monitor-audit = lib.mkIf cfg.haMonitor.enable {
                description = "Scheduled deep audit for Home Assistant anomaly monitor";
                after = [ "network-online.target" ];
                wants = [ "network-online.target" ];
                unitConfig = {
                  RequiresMountsFor = [ "/var/lib/antigravity" ];
                  ConditionPathExists = "${haMonitorDir}/secrets/ha-token";
                };
                environment = haMonitorEnv;
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe pkgs.ha-monitor} audit";
                };
              };

              ha-monitor-baseline-review = lib.mkIf cfg.haMonitor.enable {
                description = "Curate staged Home Assistant baseline notes into Antigravity conversation";
                after = [ "network-online.target" ];
                wants = [ "network-online.target" ];
                unitConfig = {
                  RequiresMountsFor = [ "/var/lib/antigravity" ];
                  ConditionPathExists = "${haMonitorDir}/data/suggested-baseline-notes.md";
                };
                environment = haMonitorEnv;
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe pkgs.ha-monitor} review-notes";
                };
              };
            };

            timers = {
              ha-monitor-audit = lib.mkIf cfg.haMonitor.enable {
                description = "Schedule daily deep audit for Home Assistant anomaly monitor";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = cfg.haMonitor.auditCalendar;
                  Persistent = true;
                };
              };

              ha-monitor-baseline-review = lib.mkIf cfg.haMonitor.enable {
                description = "Schedule daily curation of staged Home Assistant baseline notes";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = cfg.haMonitor.baselineReviewCalendar;
                  Persistent = true;
                };
              };
            };

            tmpfiles.rules = [
              "d /var/lib/antigravity/ssh 0700 root root -"
              "d /var/lib/antigravity/home 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/workspace 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config/jj 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/antigravity-cli 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/config 0700 antigravity antigravity -"
              "L+ /var/lib/antigravity/home/.config/jj/config.toml - - - - ${jjConfigFile}"
              "L+ /var/lib/antigravity/home/.gemini/antigravity-cli/settings.json - - - - ${antigravitySettingsFile}"
            ]
            ++ lib.optionals (cfg.mcpServers != { }) [
              "L+ /var/lib/antigravity/home/.gemini/config/mcp_config.json - - - - ${mcpConfigFile}"
            ]
            ++ lib.optionals cfg.haMonitor.enable [
              "d ${haMonitorDir} 0750 antigravity antigravity -"
              "d ${haMonitorDir}/data 0750 antigravity antigravity -"
              "d ${haMonitorDir}/secrets 0700 antigravity antigravity -"
              "d ${haMonitorWorkspace} 0750 antigravity antigravity -"
              "d ${haMonitorWorkspace}/.agents 0750 antigravity antigravity -"
              "d ${haMonitorWorkspace}/.agents/rules 0750 antigravity antigravity -"
              "L+ ${haMonitorWorkspace}/monitor-settings.json - - - - ${haMonitorSettingsFile}"
              "L+ ${haMonitorWorkspace}/verdict-schema.json - - - - ${haMonitorVerdictSchemaFile}"
              "L+ ${haMonitorWorkspace}/.agents/hooks.json - - - - ${haMonitorHooksFile}"
              "L+ ${haMonitorWorkspace}/.agents/rules/ha-watchdog.md - - - - ${haMonitorRuleFile}"
              "C ${haMonitorWorkspace}/home-baseline.md 0640 antigravity antigravity - ${haMonitorSeedBaselineFile}"
            ];
          };

          services.openssh = {
            enable = true;
            settings = {
              KbdInteractiveAuthentication = false;
              PasswordAuthentication = false;
              PermitRootLogin = "prohibit-password";
            };
            hostKeys = [
              {
                path = "/var/lib/antigravity/ssh/ssh_host_ed25519_key";
                type = "ed25519";
              }
            ];
          };

          security.sudo.enable = false;
          nix = {
            enable = cfg.nix.enable;
          }
          // lib.optionalAttrs cfg.nix.enable {
            channel.enable = false;
            optimise.automatic = false;
            gc = {
              automatic = true;
              dates = "weekly";
              options = "--delete-older-than 7d";
            };
            settings = {
              auto-optimise-store = false;
              experimental-features = [
                "nix-command"
                "flakes"
              ];
              sandbox = true;
              trusted-users = [ "root" ];
              warn-dirty = false;
            };
          };

          users = {
            mutableUsers = false;
            groups.antigravity = { };
            users = {
              root = {
                hashedPassword = "!";
                openssh.authorizedKeys.keys = constants.sshPublicKeys;
              };
              antigravity = {
                isNormalUser = true;
                group = "antigravity";
                home = "/var/lib/antigravity/home";
                createHome = true;
                linger = true;
                openssh.authorizedKeys.keys = constants.sshPublicKeys;
              };
            };
          };

          programs.direnv = lib.mkIf cfg.nix.enable {
            enable = true;
            silent = true;
            nix-direnv.enable = true;
            settings.whitelist.prefix = [
              "/var/lib/antigravity/home/workspace"
            ];
          };

          environment = {
            sessionVariables = lib.mkIf cfg.nix.enable {
              BASH_ENV = "${direnvBashEnvFile}";
              DIRENV_CONFIG = "/etc/direnv";
            };

            systemPackages =
              with pkgs;
              [
                antigravity-cli
                curl
                git
                jq
                jujutsu
                python3
                ripgrep
              ]
              ++ lib.optional cfg.haMonitor.enable pkgs.ha-monitor
              ++ cfg.extraPackages;
          };

          time.timeZone = config.time.timeZone;
          system.stateVersion = config.system.stateVersion;
        };
      };
    })
  ];
}
