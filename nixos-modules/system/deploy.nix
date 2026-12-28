{ constants, self, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.deploy;
  inherit (config.networking) hostName;
  localNatsUrl = "nats://127.0.0.1:${toString config.services.nats.port}";
  serverUrl = if cfg.server.enable then localNatsUrl else "nats://deploy.ts.${constants.domain}:4222";
  peerHosts = builtins.filter (h: h != hostName) (builtins.attrNames self.nixosConfigurations);

  resolvedServerEndpointId =
    if cfg.iroh.serverEndpointId != null then
      cfg.iroh.serverEndpointId
    else
      lib.findFirst (id: id != null) null (
        lib.mapAttrsToList (
          _: hostCfg: hostCfg.config.sebastianrasor.deploy.iroh.serverEndpointId
        ) self.nixosConfigurations
      );

  irohServerActive = cfg.server.enable && cfg.iroh.serverEndpointId != null;
  irohClientActive =
    cfg.client.enable && cfg.iroh.endpointId != null && resolvedServerEndpointId != null;
  useLegacyNats = cfg.server.enable && (!irohServerActive || cfg.legacyNatsBridge.enable);

  defaultCriticalUnits =
    lib.optionals (cfg.server.enable && irohServerActive) [ "deploy-server.service" ]
    ++ lib.optionals config.sebastianrasor.hydra.enable [ "hydra-server.service" ]
    ++ lib.optionals config.sebastianrasor.harmonia.enable [ "harmonia.socket" ]
    ++ lib.optionals config.services.nginx.enable [ "nginx.service" ]
    ++ lib.optionals config.sebastianrasor.systemd-networkd.enable [ "systemd-networkd.service" ]
    ++ lib.optionals config.sebastianrasor.networkmanager.enable [ "NetworkManager.service" ];

  agentSecretKeyPath =
    if cfg.iroh.secretKeyFile != null then
      "${cfg.iroh.secretKeyFile}"
    else
      config.sops.secrets."deploy/irohKeys/${hostName}".path;

  deploySwitch = pkgs.writeShellApplication {
    name = "deploy-switch";
    runtimeEnv = config.nix.envVars // {
      HOME = "/root";
    };
    runtimeInputs = [
      pkgs.jq
      pkgs.natscli
      config.nix.package.out
      config.system.build.nixos-rebuild
    ]
    ++ config.systemd.defaultPath;
    text = ''
      store_path="$1"
      suffix="$2"
      deployment_id=""
      read -r deployment_id _ <<< "$suffix" || true
      log_key="${hostName}''${deployment_id:+_''${deployment_id}}"
      prev_system=$(readlink -f /run/current-system 2>/dev/null || true)
      started_at=$(date +%s)
      log_file=$(mktemp)
      diff_file=$(mktemp)
      trap 'rm -f "$log_file" "$diff_file"' EXIT

      put_status() {
        local value="$1"
        for _ in {1..15}; do
          if nats --server="${serverUrl}" kv put status "${hostName}" "$value"$'\n' >/dev/null; then
            return 0
          fi
          sleep 2
        done
        return 1
      }

      put_log() {
        local phase="$1" finished_at="''${2:-}" payload
        payload=$(
          jq -n \
            --arg host "${hostName}" \
            --arg store_path "$store_path" \
            --arg prev_path "$prev_system" \
            --arg phase "$phase" \
            --argjson started_at "$started_at" \
            --arg finished_at "$finished_at" \
            --rawfile diff "$diff_file" \
            --rawfile log "$log_file" \
            '{
              host: $host,
              store_path: $store_path,
              previous_path: $prev_path,
              phase: $phase,
              started_at: $started_at,
              finished_at: (if $finished_at == "" then null else ($finished_at | tonumber) end),
              diff: ($diff | if length > 20000 then "... (truncated)\n" + .[-19984:] else . end),
              log: ($log | if length > 40000 then "... (truncated)\n" + .[-39984:] else . end)
            }'
        ) || return 0
        for _ in 1 2 3; do
          if printf '%s\n' "$payload" | nats --server="${serverUrl}" kv put deploy_logs "$log_key" >/dev/null 2>&1; then
            return 0
          fi
          sleep 1
        done
        return 0
      }

      realise_closure() {
        for _ in {1..6}; do
          if nix-store --realise "$store_path"; then
            return 0
          fi
          echo "Retrying nix-store --realise in 5s..." >&2
          sleep 5
        done
        return 1
      }

      switch_system() {
        if nixos-rebuild switch --store-path "$store_path"; then
          return 0
        fi
        echo "Initial nixos-rebuild switch failed; retrying in 15s..." >&2
        sleep 15
        nixos-rebuild switch --store-path "$store_path"
      }

      ${lib.optionalString (cfg.server.enable && peerHosts != [ ]) ''
        put_log "waiting_for_peers"
        put_status "in_progress $store_path$suffix" || true
        sleep 5
        for _ in {1..150}; do
          peers_busy=0
          for peer in ${lib.escapeShellArgs peerHosts}; do
            peer_target=""
            read -r peer_target _ < <(
              nats --server="${serverUrl}" kv get configs "$peer" --raw 2>/dev/null || true
            ) || true
            peer_state=""
            peer_path=""
            read -r peer_state peer_path _ < <(
              nats --server="${serverUrl}" kv get status "$peer" --raw 2>/dev/null || true
            ) || true
            if [ -n "$peer_target" ] && [ "$peer_state" = "in_progress" ] && [ "$peer_path" = "$peer_target" ]; then
              peers_busy=1
              break
            fi
          done
          [ "$peers_busy" -eq 0 ] && break
          sleep 2
        done
      ''}
      put_log "realising"
      put_status "in_progress $store_path$suffix" || true
      if ! realise_closure 2>&1 | tee -a "$log_file"; then
        put_log "failed_realise" "$(date +%s)"
        put_status "failed $store_path$suffix" || true
        exit 1
      fi
      if [ -n "$prev_system" ] && [ -e "$prev_system" ]; then
        nix --extra-experimental-features nix-command store diff-closures "$prev_system" "$store_path" >"$diff_file" 2>/dev/null || true
      fi
      put_log "switching"
      put_status "in_progress $store_path$suffix" || true
      if switch_system 2>&1 | tee -a "$log_file"; then
        put_log "succeeded" "$(date +%s)"
        put_status "succeeded $store_path$suffix" || true
        exit 0
      fi
      put_log "failed_switch" "$(date +%s)"
      put_status "failed $store_path$suffix" || true
      exit 1
    '';
  };
in
{
  options.sebastianrasor.deploy = {
    server.enable = lib.mkEnableOption "NixOS deployment server";
    client.enable = lib.mkEnableOption "pull-based NixOS deployment agent";

    legacyNatsBridge.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Keep NATS running and mirror target store paths so sleeping legacy agents auto-upgrade to Iroh.";
    };

    iroh = {
      endpointId = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "This host's Ed25519 Iroh EndpointId. When unset, falls back to the legacy NATS deploy-client.";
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
    (lib.mkIf useLegacyNats {
      services = {
        nats = {
          enable = true;
          jetstream = true;
        };

        headscale.settings.dns.extra_records = lib.mkIf config.sebastianrasor.headscale.enable [
          {
            name = "deploy.ts.${constants.domain}";
            type = "A";
            value = "100.64.0.3";
          }
        ];
      };

      environment.systemPackages = [ pkgs.natscli ];

      sebastianrasor.persistence.directories = [
        {
          directory = config.services.nats.dataDir;
          inherit (config.services.nats) user group;
          mode = "0750";
        }
      ];
    })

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
        unitConfig.StartLimitIntervalSec = 0;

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

    (lib.mkIf (cfg.client.enable && !irohClientActive) {
      systemd.services.deploy-client = {
        description = "NixOS pull-based NATS deployment agent";
        after = [
          "network-online.target"
          "tailscaled.service"
        ]
        ++ lib.optionals cfg.server.enable [ "nats.service" ];
        wants = [ "network-online.target" ];
        wantedBy = [ "multi-user.target" ];
        unitConfig.StartLimitIntervalSec = 0;

        path = [ pkgs.natscli ];

        script = ''
          put_status() {
            local value="$1"
            for _ in {1..15}; do
              if nats --server="${serverUrl}" kv put status "${hostName}" "$value"$'\n' >/dev/null; then
                return 0
              fi
              sleep 2
            done
            return 1
          }

          wait_for_switch() {
            while :; do
              case "$(systemctl is-active deploy-switch.service || true)" in
                active | activating | deactivating) sleep 1 ;;
                *) break ;;
              esac
            done
          }

          while :; do
            while IFS= read -r line; do
              read -r store_path meta <<< "$line" || true
              [[ "$store_path" == /nix/store/* ]] || continue
              suffix="''${meta:+ $meta}"

              wait_for_switch

              current_status=$(nats --server="${serverUrl}" kv get status "${hostName}" --raw 2>/dev/null || true)
              if [ "$current_status" = "failed $store_path$suffix" ]; then
                continue
              fi

              if [[ "$current_status" != "failed $store_path" && "$current_status" != "failed $store_path "* ]] \
                && [ "$(readlink -f /run/current-system)" = "$store_path" ]; then
                if [ "$current_status" != "succeeded $store_path$suffix" ]; then
                  put_status "succeeded $store_path$suffix" || true
                fi
                continue
              fi

              systemd-run --collect --unit=deploy-switch ${lib.getExe deploySwitch} "$store_path" "$suffix" || true
              wait_for_switch
            done < <(
              nats --server="${serverUrl}" sub "\$KV.configs.${hostName}" \
                --stream=KV_configs --last-per-subject --wait=5m --raw || true
            )
            sleep 2
          done
        '';

        serviceConfig = {
          Restart = "always";
          RestartSec = "5s";
        };
      };
    })
  ];
}
