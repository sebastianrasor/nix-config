{ constants, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.hydra;
  natsUrl = "nats://127.0.0.1:${toString config.services.nats.port}";
  hydraApi = "http://${config.services.hydra.listenHost}:${toString config.services.hydra.port}";
  ghDeploymentsUrl = "https://api.github.com/repos/sebastianrasor/nix-config/deployments";
  ghHeaders = config.sops.templates."hydra/github-headers".path;

  allowedSignersFile = pkgs.writeText "hydra-allowed-signers" (
    lib.concatMapStringsSep "\n" (
      key: ''sebastian@${constants.domain} namespaces="git" ${key}''
    ) constants.sshPublicKeys
    + "\n"
  );

  notifyDeploy = pkgs.writeShellApplication {
    name = "hydra-notify-deploy";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.curl
      pkgs.git
      pkgs.jq
      pkgs.natscli
      pkgs.openssh
    ];
    text = ''
      put_config() {
        local host="$1" value="$2"
        for _ in {1..15}; do
          if nats --server="${natsUrl}" kv put configs "$host" "$value" >/dev/null; then
            return 0
          fi
          sleep 2
        done
        return 1
      }

      req_build_id=$(
        jq -r 'select(.buildStatus == 0) | (.build // .id) // empty' "$HYDRA_JSON"
      )
      [ -n "$req_build_id" ] || exit 0

      eval_id=$(
        curl --retry 5 --retry-connrefused -fsSL -H "Accept: application/json" \
          "${hydraApi}/build/$req_build_id" \
          | jq -r '.jobsetevals | max // empty'
      )
      if [ -z "$eval_id" ]; then
        echo "Failed to resolve evaluation ID for build $req_build_id" >&2
        exit 1
      fi

      rev=$(
        curl --retry 5 --retry-connrefused -fsSL -H "Accept: application/json" \
          "${hydraApi}/eval/$eval_id" \
          | jq -r '(.flake // "" | try capture("(?<rev>[0-9a-f]{40})").rev) // empty'
      ) || rev=""

      ${lib.optionalString cfg.verifyDeploySignature ''
        if [ -z "$rev" ]; then
          echo "Refusing to deploy: could not resolve commit SHA for evaluation $eval_id" >&2
          exit 1
        fi
        verify_dir="$(mktemp -d)"
        trap 'rm -rf "$verify_dir"' EXIT
        GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 git init --bare -q "$verify_dir"
        fetched=0
        for _ in 1 2 3; do
          if GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 git -C "$verify_dir" \
            fetch -q --depth=1 --filter=blob:none --no-tags \
            "https://github.com/${cfg.autoMerge.repo}.git" "$rev"; then
            fetched=1
            break
          fi
          sleep 2
        done
        if [ "$fetched" -ne 1 ]; then
          echo "Refusing to deploy commit $rev: failed to fetch commit for signature verification" >&2
          exit 1
        fi
        if ! GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 git -C "$verify_dir" \
          -c gpg.format=ssh -c "gpg.ssh.allowedSignersFile=${allowedSignersFile}" \
          verify-commit "$rev"; then
          echo "Refusing to deploy commit $rev: missing or untrusted SSH signature" >&2
          exit 1
        fi
      ''}

      builds_json=$(
        curl --retry 5 --retry-connrefused -fsSL -H "Accept: application/json" \
          "${hydraApi}/eval/$eval_id/builds"
      )

      failed=0
      while IFS=$'\t' read -r host build_id store_path; do
        [ -n "$host" ] || continue

        current_path=""
        read -r current_path _ < <(
          nats --server="${natsUrl}" kv get configs "$host" --raw 2>/dev/null || true
        ) || true
        if [ "$current_path" = "$store_path" ]; then
          echo "Skipping $host: $store_path already published to NATS"
          continue
        fi

        deployment_id=$(
          jq -n \
            --arg ref "''${rev:-main}" \
            --arg env "$host" \
            --arg desc "$store_path" \
            '{ref: $ref, environment: $env, auto_merge: false, required_contexts: [], description: $desc}' \
          | curl --retry 3 --retry-connrefused -fsSL -X POST -H "@${ghHeaders}" "${ghDeploymentsUrl}" -d @- \
          | jq -r '.id // empty'
        ) || deployment_id=""

        if [ -n "$deployment_id" ]; then
          jq -n --arg url "${config.services.hydra.hydraURL}/build/$build_id" \
            '{state: "queued", log_url: $url}' \
          | curl --retry 3 --retry-connrefused -fsSL -X POST -H "@${ghHeaders}" \
              "${ghDeploymentsUrl}/$deployment_id/statuses" -d @- >/dev/null || true
        fi

        if ! put_config "$host" "$store_path''${deployment_id:+ $deployment_id $build_id}"$'\n'; then
          echo "Failed to publish $host -> $store_path to NATS" >&2
          if [ -n "$deployment_id" ]; then
            jq -n --arg url "${config.services.hydra.hydraURL}/build/$build_id" \
              '{state: "error", log_url: $url}' \
            | curl --retry 3 --retry-connrefused -fsSL -X POST -H "@${ghHeaders}" \
                "${ghDeploymentsUrl}/$deployment_id/statuses" -d @- >/dev/null || true
          fi
          failed=1
          continue
        fi

        echo "Published $host -> $store_path (ref=''${rev:-main}, deployment=''${deployment_id:-none})"
      done < <(
        jq -r '
          [
            .[]
            | select(
                .buildstatus == 0
                and (.job | startswith("nixosConfigurations."))
                and (.buildoutputs.out.path // "" | startswith("/nix/store/"))
              )
            | {
                host: (.job | ltrimstr("nixosConfigurations.")),
                build_id: .id,
                store_path: .buildoutputs.out.path
              }
          ]
          | sort_by(.host == "carbon", .host)
          | .[]
          | [.host, .build_id, .store_path]
          | @tsv
        ' <<< "$builds_json"
      )

      exit "$failed"
    '';
  };
in
{
  options.sebastianrasor.hydra = {
    enable = lib.mkEnableOption "hydra";

    verifyDeploySignature = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Verify commits on main against constants.sshPublicKeys before deploying.";
    };

    autoMerge = {
      enable = lib.mkEnableOption "automatic fast-forward of YubiKey-signed single-commit PRs after Hydra required checks pass";

      repo = lib.mkOption {
        type = lib.types.str;
        default = "sebastianrasor/nix-config";
        description = "GitHub repository in owner/name format.";
      };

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

      githubAppDir = lib.mkOption {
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
  };

  config = lib.mkIf cfg.enable {
    services = {
      hydra = {
        enable = true;
        hydraURL = "https://hydra.${config.sebastianrasor.reverse-proxy.baseDomainName}";
        listenHost = "127.0.0.1";
        notificationSender = "hydra@${constants.domain}";
        useSubstitutes = true;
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
            command = ${lib.getExe notifyDeploy}
          </runcommand>
        '';
      };

      hydra-builder = {
        enable = true;
        queueRunnerAddr = "http://[::1]:${toString config.services.hydra.queueRunner.grpc.port}";
      };

      nginx.virtualHosts."hydra-webhook.${constants.domain}".locations = {
        "/".return = "444";
        "= /api/push-github" = {
          proxyPass = "${hydraApi}/api/push-github";
          extraConfig = ''
            client_max_body_size 10M;
          '';
        };
      };
    };

    systemd = {
      tmpfiles.rules =
        lib.optional (cfg.autoMerge.enable && cfg.autoMerge.privateKeyFile == null)
          "d ${cfg.autoMerge.githubAppDir} 0700 hydra hydra -";

      services = {
      hydra-init = {
        stopIfChanged = false;
        unitConfig.RequiresMountsFor = [ "/var/lib/hydra" ];
      };
      hydra-builder = {
        after = [
          "hydra-init.service"
          "hydra-queue-runner.service"
        ];
        requires = [ "hydra-init.service" ];
      };
      hydra-server.after = [
        "authentik.service"
        "nginx.service"
      ];
      hydra-notify.after = [ "nats.service" ];

      hydra-deploy-status = {
        description = "Forward NATS NixOS deployment statuses to GitHub Deployments";
        after = [
          "network-online.target"
          "nats.service"
        ];
        wants = [ "network-online.target" ];
        wantedBy = [ "multi-user.target" ];
        unitConfig.StartLimitIntervalSec = 0;

        path = [
          pkgs.curl
          pkgs.jq
          pkgs.natscli
        ];

        script = ''
          while :; do
            while IFS= read -r line; do
              read -r state _ deployment_id build_id <<< "$line" || true
              [[ "$deployment_id" =~ ^[0-9]+$ ]] || continue

              case "$state" in
                in_progress) gh_state="in_progress" ;;
                succeeded)   gh_state="success" ;;
                failed)      gh_state="failure" ;;
                *)           continue ;;
              esac

              last_state=$(
                curl --retry 3 --retry-connrefused -fsSL -H "@${ghHeaders}" \
                  "${ghDeploymentsUrl}/$deployment_id/statuses?per_page=100" \
                | jq -r '(max_by(.id) | .state) // empty'
              ) || continue
              [ "$last_state" != "$gh_state" ] || continue

              log_url="${config.services.hydra.hydraURL}''${build_id:+/build/$build_id}"
              jq -n --arg state "$gh_state" --arg url "$log_url" \
                '{state: $state, log_url: $url}' \
              | curl --retry 3 --retry-connrefused -fsSL -X POST -H "@${ghHeaders}" \
                  "${ghDeploymentsUrl}/$deployment_id/statuses" -d @- >/dev/null || true
            done < <(
              nats --server="${natsUrl}" sub "\$KV.status.*" \
                --stream=KV_status --last-per-subject --wait=5m --raw || true
            )
            sleep 2
          done
        '';

        serviceConfig = {
          User = "hydra";
          Group = "hydra";
          Restart = "always";
          RestartSec = "5s";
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
          ExecStart = lib.escapeShellArgs (
            [
              (lib.getExe pkgs.hydra-auto-merge)
              "--repo"
              cfg.autoMerge.repo
              "--base"
              cfg.autoMerge.baseBranch
              "--required-context"
              cfg.autoMerge.requiredContext
              "--allowed-signers"
              "${allowedSignersFile}"
              "--poll-interval"
              (toString cfg.autoMerge.pollIntervalSeconds)
              "--github-app-dir"
              cfg.autoMerge.githubAppDir
            ]
            ++ lib.optionals (cfg.autoMerge.appId != null) [
              "--app-id"
              cfg.autoMerge.appId
            ]
            ++ lib.optionals (cfg.autoMerge.installationId != null) [
              "--installation-id"
              cfg.autoMerge.installationId
            ]
            ++ lib.optionals (cfg.autoMerge.privateKeyFile != null) [
              "--private-key"
              "${cfg.autoMerge.privateKeyFile}"
            ]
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
      };
    };

    sops = {
      secrets = {
        "github/personalAccessTokens/hydra" = { };
        "github/webhookSecrets/hydra" = { };
        "oidc/clientSecrets/hydra".owner = "hydra-www";
      }
      // lib.optionalAttrs cfg.autoMerge.enable {
        "github/apps/merger/privateKey" = {
          owner = "hydra";
          group = "hydra";
          mode = "0400";
        };
      };
      templates = {
        "hydra/github-headers" = {
          content = ''
            Accept: application/vnd.github+json
            Authorization: Bearer ${config.sops.placeholder."github/personalAccessTokens/hydra"}
            X-GitHub-Api-Version: 2022-11-28
          '';
          owner = "hydra";
          group = "hydra";
          mode = "0440";
        };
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
      };
    };
  };
}
