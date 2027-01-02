{
  constants,
  microvm,
  nixpkgs,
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
  guestSshHostKey = "/var/lib/antigravity/ssh/ssh_host_ed25519_key";
  ipv4BlockedRanges = [
    "0.0.0.0/8"
    "10.0.0.0/8"
    "172.16.0.0/12"
    "192.168.0.0/16"
    "100.64.0.0/10"
    "169.254.0.0/16"
    "127.0.0.0/8"
    "198.18.0.0/15"
    "224.0.0.0/4"
    "240.0.0.0/4"
    "255.255.255.255/32"
  ];
  ipv6BlockedRanges = [
    "::/128"
    "::1/128"
    "64:ff9b::/96"
    "fc00::/7"
    "fe80::/10"
    "ff00::/8"
  ];
  tailscaleInterface = config.services.tailscale.interfaceName;
  tailscaleTargets = builtins.filter (target: target.viaTailscale) cfg.allowedTargets;
  hostTargets = builtins.filter (target: target.address == cfg.hostAddress) cfg.allowedTargets;

  haMonitorDir = "/var/lib/antigravity/home/ha-monitor";
  haMonitorWorkspace = "${haMonitorDir}/workspace";
  googleCloudSdk = pkgs.google-cloud-sdk.withExtraComponents (
    with pkgs.google-cloud-sdk.components;
    [
      alpha
      beta
    ]
  );
  haMonitorReadonlyTools = [
    "ha_get_skill_guide"
    "ha_eval_template"
    "ha_get_state"
    "ha_get_entity"
    "ha_get_device"
    "ha_get_integration"
    "ha_list_floors_areas"
    "ha_list_services"
    "ha_search"
    "ha_get_history"
    "ha_get_logs"
    "ha_get_automation_traces"
    "ha_get_system_health"
    "ha_get_overview"
    "ha_get_camera_image"
    "ha_get_todo"
    "ha_get_app"
    "ha_get_hacs_info"
    "ha_get_zone"
    "ha_list_files"
    "ha_read_file"
    "ha_config_get_automation"
    "ha_config_get_script"
    "ha_config_get_scene"
    "ha_config_get_yaml"
    "ha_config_get_dashboard"
    "ha_config_get_category"
    "ha_config_get_label"
    "ha_config_get_calendar_events"
    "ha_config_list_helpers"
    "ha_config_list_groups"
    "ha_config_list_dashboard_resources"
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

  syncAntigravitySettingsScript = pkgs.writeShellApplication {
    name = "sync-antigravity-settings";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.jq
    ];
    text = ''
      settings="/var/lib/antigravity/home/.gemini/antigravity-cli/settings.json"
      defaults=${lib.escapeShellArg "${antigravitySettingsFile}"}
      mkdir -p "$(dirname "$settings")"
      if [ -r "$settings" ] && jq -e 'type == "object"' "$settings" >/dev/null 2>&1; then
        existing="$settings"
      else
        existing="$defaults"
      fi
      tmp="$(mktemp "$settings.XXXXXX")"
      trap 'rm -f "$tmp"' EXIT
      jq -s '
        .[0] as $cur | .[1] as $req |
        ($cur * $req) + {
          trustedWorkspaces: ((($cur.trustedWorkspaces // []) + ($req.trustedWorkspaces // [])) | unique)
        }
      ' "$existing" "$defaults" > "$tmp"
      chmod 0600 "$tmp"
      mv -f "$tmp" "$settings"
    '';
  };

  agyWsIncludesFile = pkgs.writeText "agy-ws-includes.json" (
    builtins.toJSON {
      esphome-configs = [ "secrets.yaml" ];
    }
  );

  cargoConfigFile = (pkgs.formats.toml { }).generate "cargo-config.toml" {
    build.rustc-wrapper = lib.getExe pkgs.sccache;
    target.x86_64-unknown-linux-gnu.rustflags = [
      "-C"
      "link-arg=-fuse-ld=mold"
    ];
    profile.dev.debug = "line-tables-only";
  };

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
          "edit_file(*)"
          "write_file(*)"
          "read_file(${haMonitorDir}/secrets)"
          "read_file(${cfg.githubApp.configDir})"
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
        summary = {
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
        "summary"
        "message"
        "evidence"
        "suggested_baseline_note"
        "proposed_actions"
      ];
      additionalProperties = false;
    }
  );

  haMonitorRuleFile = pkgs.writeText "ha-watchdog-AGENTS.md" ''
    # Home Assistant Anomaly Watchdog

    You are the read-only Tier-2 Home Assistant anomaly investigator.
    - Read `home-baseline.md` in this workspace to avoid flagging expected household behavior.
    - Verify escalations using strictly read-only `ha-mcp` tools (`ha_get_*`, `ha_list_*`, `ha_search`, `ha_eval_template`, `ha_config_get_*`, `ha_config_list_*`, `ha_read_file`) before deciding to alert.
    - Never call `ha_manage_*` (e.g., `ha_manage_backup`, `ha_manage_updates`, `ha_manage_logs`, `ha_manage_blueprints`), `ha_call_*`, `ha_set_*`, `ha_remove_*`, `ha_config_set_*`, `ha_config_remove_*`, `ha_config_delete_*`, `ha_write_file`, `ha_delete_file`, `ha_reload_core`, `ha_restart`, or `ha_report_issue` — they are permission-denied in this sandbox and calling one aborts the run.
    - Do not duplicate alerts already handled by existing native Home Assistant automations unless the automation itself appears broken or silent.
    - Return concise, evidence-backed structured JSON matching the provided schema.
    - In user-facing `title`, `summary`, and `message` text, refer to power circuits and devices by their human-recognizable alias or load name from `home-baseline.md` or the entity registry (e.g., "Kitchen GFCI / Peninsula circuit" instead of bare "CT Clamp 3").
    - Set `summary` to a concise plain-text mobile push preview (<=280 chars, no Markdown like `**` or backticks; empty when `alert: false`), and put the full Markdown report in `message` (rendered in Home Assistant's persistent notification panel).
    - When `alert: true` and a safe-direction one-tap action directly resolves the issue, include up to 2 `proposed_actions` (short <=20 char `title`, allowlisted `service`, exact `entity_id`); otherwise return `proposed_actions: []`.
    - When an escalation turns out to be benign or expected, set `alert: false`, `severity: "none"`, `proposed_actions: []`, and provide a one-line `suggested_baseline_note` describing the normal pattern (for autonomous, thermostatic, or scheduled systems, describe them as state-independent — do not qualify them with "while Asleep", "while Awake", or time of day).
  '';

  haMonitorSeedBaselineFile = pkgs.writeText "home-baseline.md" ''
    # Home Baseline

    Document normal household patterns, expected device states, and existing native Home Assistant alerts here so the anomaly monitor avoids false positives.
  '';

  haMonitorRulesFile = pkgs.writeText "ha-monitor-rules.json" (builtins.toJSON cfg.haMonitor.rules);

  autoUpdateSettingsFile = pkgs.writeText "auto-update-settings.json" (
    builtins.toJSON {
      enableTerminalSandbox = false;
      toolPermission = "always-proceed";
      trustedWorkspaces = [ "/var/lib/antigravity/home/workspace" ];
      permissions.deny = [
        "mcp(ha-mcp/*)"
        "mcp(fuck_data_brokers/*)"
      ];
    }
  );

  autoUpdateOutcomeSchemaFile = pkgs.writeText "auto-update-outcome-schema.json" (
    builtins.toJSON {
      type = "object";
      properties = {
        status = {
          type = "string";
          enum = [
            "pr_ready"
            "up_to_date"
            "needs_human_input"
            "failed"
          ];
        };
        pr_url = {
          type = [
            "string"
            "null"
          ];
        };
        archived = {
          type = "boolean";
        };
        summary = {
          type = "string";
        };
        blockers = {
          type = "array";
          items = {
            type = "string";
          };
        };
        workarounds_added = {
          type = "array";
          items = {
            type = "string";
          };
        };
        workarounds_removed = {
          type = "array";
          items = {
            type = "string";
          };
        };
      };
      required = [
        "status"
        "pr_url"
        "archived"
        "summary"
        "blockers"
        "workarounds_added"
        "workarounds_removed"
      ];
      additionalProperties = false;
    }
  );

  autoUpdatePromptFile = pkgs.writeText "auto-update-prompt.txt" ''
    Run the scheduled autonomous nix-config update task in autonomous scheduled mode by following the `nix-config-update` skill (`~/.gemini/config/skills/nix-config-update/SKILL.md`).

    Target branch: `${cfg.autoUpdate.branchName}` (single commit atop `main@origin`).

    Requirements:
    - Audit every entry in `WORKAROUNDS.md` and remove any workaround whose upstream fix has landed (along with its entry).
    - Record every newly introduced temporary workaround in `WORKAROUNDS.md` in the same commit with a loud failure guard (`assert` or `--replace-fail`) where practical.
    - After all Hydra CI checks pass on the PR, attach per-host `dix` closure diffs via `nix-config-dix-diff <PR#> --split-dir <tmpdir> --sync-comments` (updating/pruning marked overflow comments idempotently) and search upstream changelogs for notable items that did not surface automatically during builds/evals (including `nix-config-dix-diff <PR#> --mode notable`).
    - On success (`pr_ready` or `up_to_date`), park `@` on `main@origin`, release the `agy-ws` lease, and archive this conversation via `agy-conversation-annotation --title "nix-config update (YYYY-MM-DD) — <outcome>" --archive`.
    - On failure or `needs_human_input`, do NOT archive this conversation; title it without `--archive` so it remains open in Antigravity as the notification, and return concrete `blockers`.
    - Never push to `main` and never merge the PR.
    - Return structured JSON matching the provided schema.
  '';

  autoUpdateScript = pkgs.writeShellApplication {
    name = "nix-config-auto-update";
    runtimeInputs = [
      pkgs.antigravity-cli
      pkgs.coreutils
      pkgs.jq
      pkgs.util-linux
      ghWrapped
    ];
    text = ''
      lock_dir="/var/lib/antigravity/home/.cache"
      lock_file="$lock_dir/nix-config-auto-update.lock"
      mkdir -p "$lock_dir"
      exec 9>"$lock_file"
      if ! flock -n 9; then
        echo "Another nix-config-auto-update run is already active; exiting."
        exit 0
      fi

      branch=${lib.escapeShellArg cfg.autoUpdate.branchName}
      open_prs="$(gh pr list --repo sebastianrasor/nix-config --state open --head "$branch" --json number,url,body,createdAt)"
      open_count="$(jq 'length' <<<"$open_prs")"
      if [ "$open_count" -gt 0 ]; then
        incomplete_prs="$(jq '[.[] | select((.body // "") | contains("### Closure Diffs (dix)") | not)]' <<<"$open_prs")"
        if [ "$(jq 'length' <<<"$incomplete_prs")" -gt 0 ]; then
          echo "Incomplete open PR exists for $branch (missing Closure Diffs section; likely an interrupted prior run):" >&2
          jq -r '.[] | "  #\(.number) \(.url) (created \(.createdAt))"' <<<"$incomplete_prs" >&2
          exit 1
        fi
        echo "Open PR already exists for $branch; skipping update run:"
        jq -r '.[] | "  #\(.number) \(.url) (created \(.createdAt))"' <<<"$open_prs"
        exit 0
      fi

      cd /var/lib/antigravity/home/workspace

      out_file="$(mktemp)"
      trap 'rm -f "$out_file"' EXIT

      prompt="$(cat ${autoUpdatePromptFile})"
      args=(
        -p "$prompt"
        --model ${lib.escapeShellArg cfg.autoUpdate.model}
        --settings ${autoUpdateSettingsFile}
        --output-format json
        --json-schema ${autoUpdateOutcomeSchemaFile}
        --print-timeout ${lib.escapeShellArg "${toString cfg.autoUpdate.timeoutSeconds}s"}
      )
      ${lib.optionalString (cfg.autoUpdate.agyProject != null) ''
        args+=(--project ${lib.escapeShellArg cfg.autoUpdate.agyProject})
      ''}

      agy_rc=0
      agy "''${args[@]}" >"$out_file" || agy_rc=$?
      if [ "$agy_rc" -ne 0 ]; then
        if [ -s "$out_file" ]; then
          echo "agy exited with status $agy_rc; leaving conversation open for review." >&2
          cat "$out_file" >&2
        else
          echo "agy exited with status $agy_rc with empty JSON output (likely hit --print-timeout ${toString cfg.autoUpdate.timeoutSeconds}s or crashed before emitting JSON); leaving conversation open for review." >&2
        fi
        exit 1
      fi

      if ! jq -e '.status == "SUCCESS" and (.structured_output | type == "object")' "$out_file" >/dev/null; then
        echo "agy output did not report SUCCESS with structured_output; leaving conversation open." >&2
        cat "$out_file" >&2
        exit 1
      fi

      jq -r '{
        conversation_id,
        outcome: .structured_output
      }' "$out_file"

      outcome_status="$(jq -r '.structured_output.status' "$out_file")"
      case "$outcome_status" in
        pr_ready | up_to_date)
          echo "nix-config-auto-update completed cleanly with status=$outcome_status."
          exit 0
          ;;
        needs_human_input | failed)
          echo "nix-config-auto-update requires attention (status=$outcome_status); conversation left open." >&2
          exit 1
          ;;
        *)
          echo "Unexpected structured outcome status: $outcome_status" >&2
          exit 1
          ;;
      esac
    '';
  };

  haMonitorEnv = {
    HOME = "/var/lib/antigravity/home";
    HA_BASE_URL = cfg.haMonitor.haBaseUrl;
    LLAMA_URL = cfg.haMonitor.llamaUrl;
    HA_MONITOR_DIR = haMonitorDir;
    FOLLOWUP_WORKSPACE_DIR = "/var/lib/antigravity/home/workspace";
    TIER2_MODEL = cfg.haMonitor.tier2Model;
    AUDIT_MODEL = cfg.haMonitor.auditModel;
    AUDIT_TIMEOUT_SECONDS = toString cfg.haMonitor.auditTimeoutSeconds;
    CURATOR_MODEL = cfg.haMonitor.curatorModel;
    AGY_BIN = lib.getExe' pkgs.antigravity-cli "agy";
  }
  // lib.optionalAttrs (cfg.haMonitor.agyProject != null) {
    AGY_PROJECT = cfg.haMonitor.agyProject;
  };

  mcpConfigFile = pkgs.writeText "mcp_config.json" (
    builtins.toJSON {
      inherit (cfg) mcpServers;
    }
  );

  jjConfigFile = (pkgs.formats.toml { }).generate "jj-config.toml" (
    {
      user = {
        name = cfg.jj.userName;
        email = cfg.jj.userEmail;
      };
      git.write-change-id-header = false;
    }
    // lib.optionalAttrs cfg.githubApp.enable {
      templates.git_push_bookmark = ''"${cfg.githubApp.branchPrefix}" ++ change_id.short()'';
    }
  );

  gitConfigFile = pkgs.writeText "sandbox-git-config" ''
    [credential "https://github.com"]
      helper =
      helper = !${lib.getExe pkgs.github-app-token} git-credential --config-dir ${lib.escapeShellArg cfg.githubApp.configDir}
  '';

  ghWrapped = pkgs.writeShellApplication {
    name = "gh";
    runtimeInputs = [
      pkgs.gawk
      pkgs.github-app-token
      pkgs.jujutsu
    ];
    text = ''
      unset ANTIGRAVITY_AGENT
      export GH_NO_UPDATE_NOTIFIER=1
      if [ -z "''${GH_TOKEN:-}" ] && [ -z "''${GITHUB_TOKEN:-}" ]; then
        token="$(github-app-token token --optional --config-dir ${lib.escapeShellArg cfg.githubApp.configDir})" || true
        if [ -n "$token" ]; then
          export GH_TOKEN="$token"
        fi
      fi
      if [ -z "''${GH_REPO:-}" ]; then
        has_repo_arg=0
        for arg in "$@"; do
          case "$arg" in
            -R|--repo|--repo=*) has_repo_arg=1; break ;;
          esac
        done
        if [ "$has_repo_arg" -eq 0 ] && ! [ -e .git ]; then
          if jj_root="$(jj --no-pager --ignore-working-copy root 2>/dev/null)" && [ ! -e "$jj_root/.git" ]; then
            origin_url="$(jj --no-pager --ignore-working-copy git remote list 2>/dev/null | awk '$1 == "origin" { print $2; exit }')"
            case "$origin_url" in
              https://github.com/*)
                repo_slug="''${origin_url#https://github.com/}"
                repo_slug="''${repo_slug%.git}"
                if [ -n "$repo_slug" ]; then
                  export GH_REPO="$repo_slug"
                fi
                ;;
              git@github.com:*)
                repo_slug="''${origin_url#git@github.com:}"
                repo_slug="''${repo_slug%.git}"
                if [ -n "$repo_slug" ]; then
                  export GH_REPO="$repo_slug"
                fi
                ;;
            esac
          fi
        fi
      fi
      exec ${lib.getExe pkgs.gh} "$@"
    '';
  };

  hydraPrStatus = pkgs.writeShellApplication {
    name = "hydra-pr-status";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.curl
      ghWrapped
      pkgs.gnugrep
      pkgs.jq
    ];
    text = ''
      tail_lines=40
      project=""
      prs=()
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --tail)
            shift
            tail_lines="''${1:?missing value for --tail}"
            ;;
          --project)
            shift
            project="''${1:?missing value for --project}"
            ;;
          -h|--help)
            echo "Usage: hydra-pr-status [--project <hydra-project>] [--tail <lines>] <pr-number> [pr-number ...]"
            exit 0
            ;;
          *)
            prs+=("$1")
            ;;
        esac
        shift
      done

      if [ "''${#prs[@]}" -eq 0 ]; then
        echo "Usage: hydra-pr-status [--project <hydra-project>] [--tail <lines>] <pr-number> [pr-number ...]" >&2
        exit 2
      fi

      hydra_url="''${HYDRA_READONLY_URL:-${
        if cfg.observability.hydraUrl != null then cfg.observability.hydraUrl else ""
      }}"
      if [ -z "$hydra_url" ]; then
        echo "HYDRA_READONLY_URL is not set" >&2
        exit 1
      fi

      if [ -z "$project" ]; then
        project="$(gh repo view --json name -q .name 2>/dev/null || echo nix-config)"
      fi

      overall_rc=0
      first=1
      for pr in "''${prs[@]}"; do
        if [ "$first" -eq 0 ]; then
          echo ""
        fi
        first=0

        pr_json="$(gh pr view "$pr" --json number,title,headRefName,headRefOid,statusCheckRollup)"
        head_ref="$(jq -r '.headRefName' <<<"$pr_json")"
        head_sha="$(jq -r '.headRefOid[0:10]' <<<"$pr_json")"
        title="$(jq -r '.title' <<<"$pr_json")"
        echo "PR #$pr ($head_ref @ $head_sha): $title"

        hydra_checks="$(jq '[.statusCheckRollup[]? | select((.context // "") | startswith("ci/hydra:"))]' <<<"$pr_json")"
        total="$(jq 'length' <<<"$hydra_checks")"
        success="$(jq '[.[] | select(.state == "SUCCESS")] | length' <<<"$hydra_checks")"
        pending="$(jq '[.[] | select(.state == "PENDING" or .state == "EXPECTED")] | length' <<<"$hydra_checks")"
        failed="$(jq '[.[] | select(.state != "SUCCESS" and .state != "PENDING" and .state != "EXPECTED")] | length' <<<"$hydra_checks")"
        req_state="$(jq -r '[.[] | select(.context == "ci/hydra:required")][0].state // "MISSING"' <<<"$hydra_checks")"
        req_url="$(jq -r '[.[] | select(.context == "ci/hydra:required")][0].targetUrl // ""' <<<"$hydra_checks")"
        echo "Hydra checks: $success/$total passed, $pending pending, $failed failed (ci/hydra:required=$req_state)"

        has_eval_err=0
        if [ "$total" -eq 0 ] || [ "$req_state" = "MISSING" ] || [ "$failed" -gt 0 ]; then
          eval_err="$(curl -fsSL "$hydra_url/jobset/$project/pr-$pr/errors" 2>/dev/null || true)"
          if [ -n "$eval_err" ] && ! grep -q "No evaluation errors" <<<"$eval_err"; then
            has_eval_err=1
            echo "--- Hydra jobset $project/pr-$pr errors ---"
            printf '%s\n' "$eval_err" | tail -n "$tail_lines"
          fi
        fi

        if [ "$failed" -gt 0 ]; then
          while IFS=$'\t' read -r ctx state url; do
            build_id="''${url##*/build/}"
            build_id="''${build_id%%/*}"
            echo ""
            echo "=== FAILED: $ctx ($state, build #$build_id) ==="
            if [ "$ctx" = "ci/hydra:required" ] && [ -n "$build_id" ]; then
              curl -fsSL -H "Accept: application/json" "$hydra_url/build/$build_id/constituents" 2>/dev/null \
                | jq -r '.[] | select(.buildstatus != 0) | "  constituent #\(.id) \(.job): buildstatus=\(.buildstatus)"' || true
            elif [ -n "$build_id" ]; then
              curl -fsSL "$hydra_url/build/$build_id/log/raw" 2>/dev/null | tail -n "$tail_lines" || true
            fi
          done < <(jq -r '.[] | select(.state != "SUCCESS" and .state != "PENDING" and .state != "EXPECTED") | [.context, .state, (.targetUrl // "")] | @tsv' <<<"$hydra_checks")
          overall_rc=1
        elif [ "$has_eval_err" -eq 1 ]; then
          overall_rc=1
        elif [ "$req_state" = "SUCCESS" ]; then
          [ -n "$req_url" ] && echo "Required build: $req_url"
        elif [ "$overall_rc" -eq 0 ]; then
          overall_rc=2
        fi
      done

      exit "$overall_rc"
    '';
  };

  hooksConfigFile = pkgs.writeText "antigravity-hooks.json" (
    builtins.toJSON {
      agy-ws-pool = {
        SessionStart = [
          {
            type = "command";
            command = "${lib.getExe pkgs.agy-ws} hook";
            timeout = 10;
          }
        ];
        PreInvocation = [
          {
            type = "command";
            command = "${lib.getExe pkgs.agy-ws} hook";
            timeout = 10;
          }
        ];
        PreToolUse = [
          {
            matcher = "write_file|edit_file|run_command";
            hooks = [
              {
                type = "command";
                command = "${lib.getExe pkgs.agy-ws} hook";
                timeout = 10;
              }
            ];
          }
        ];
        Stop = [
          {
            type = "command";
            command = "${lib.getExe pkgs.agy-ws} hook";
            timeout = 10;
          }
        ];
      };
    }
  );

  sandboxEnvironmentRuleFile = pkgs.writeText "AGENTS.md" (
    ''
      # Antigravity Sandbox Environment

      - **Host & permissions:** `x86_64-linux` NixOS MicroVM (`${cfg.vmName}`). `sudo` is disabled; network access is restricted to allowlisted targets.
    ''
    + lib.optionalString cfg.nix.enable ''
      - **Nix:** Talks to the host `nix-daemon` over vsock (`NIX_REMOTE=daemon`). Configured with `allow-import-from-derivation = false` (matching Hydra), `sandbox = true`, `warn-dirty = false`, and `experimental-features = nix-command flakes`. Always pass `--no-link` to `nix build` inside worktrees to avoid `result` symlinks.
    ''
    + ''
      - **Workspace layout (`/var/lib/antigravity/home/workspace`):** Contains canonical `jj` checkouts (`nix-config`, `esphome-configs`) and pooled worktrees under `.worktrees/<repo>/slot-N`. Use `agy-ws run <repo> -- <cmd...>` or `agy-ws path <repo>` to act inside your leased slot without repeating worktree paths; subagents automatically inherit their ancestor conversation's active lease. Untracked repo-local files (such as `esphome-configs/secrets.yaml`) are symlinked into claimed slots via `.worktreeinclude` and `~/.config/agy-ws/includes.json`.
      - **Rust, ESPHome & direnv:** Cargo uses `sccache` (`~/.cache/sccache`, 6 GiB cap) with per-slot `target/` directories (avoiding cross-slot lock contention; cleaned daily by `cargo-clean-all`), `mold` linking, and `debug = "line-tables-only"` via `~/.cargo/config.toml`; ESPHome/PlatformIO caches are shared at `~/.cache/esphome` and `~/.cache/platformio`. Baseline Rust tools (`rustc`, `cargo`, `clippy`, `rustfmt`, `gcc`, `mold`, `cargo-nextest`, `cargo-clean-all`, `sccache`) are pre-installed. `direnv`/`nix-direnv` is pre-whitelisted for explicit `direnv exec <dir> <cmd>` (for crate-specific devShells like `ha-monitor`, `www-sebastianrasor-com`, or `esphome-configs`) rather than auto-loading on `cd`.
      - **Pre-installed tools:** `agy-ws`, `rust-docs`, `jj`, `git`, ${
        if cfg.githubApp.enable then
          "`gh` (pre-wrapped with `github-app-token` scoped to `${cfg.githubApp.branchPrefix}*` branches), `gh-stack`, "
          + lib.optionalString (cfg.observability.hydraUrl != null) "`hydra-pr-status`, "
        else
          ""
      }`rustc`, `cargo`, `clippy`, `rustfmt`, `mold`, `cargo-nextest`, `cargo-clean-all`, `sccache`, `dix`, `nix-config-dix-diff`, `agy-conversation-annotation`, `nixfmt`, `statix`, `deadnix`, `nix-diff`, `nvd`, `nix-eval-jobs`, `gcloud`, `bq`, `gsutil`, `fd`, `rg`, `jq`, `yq`, `shellcheck`, `shfmt`, `python3`, `sqlite`, `curl`, `file`, `lsof`, `binutils`.
      - **Customization ownership:** `~/.gemini/config/hooks.json`,${
        lib.optionalString (cfg.mcpServers != { }) " `~/.gemini/config/mcp_config.json`,"
      } `~/.gemini/config/rules/{fish-shell.md,home-assistant.md,nix-config.md,rust-guidelines.md${lib.optionalString cfg.githubApp.enable ",github-pr-workflow.md"}${lib.optionalString hasObservability ",deploy-and-hydra-logs.md"}}`, `~/.gemini/config/skills/{rust-guidelines,nix-config-update}`, `~/.gemini/config/plugins/{egm,jj-sensei,rust-guidelines-guard}`, `~/.local/share/rust-docs`, `~/.config/agy-ws/includes.json`, `~/.cargo/config.toml`, and this `AGENTS.md` are Nix-store symlinks declared in `nix-config` (`nixos-modules/services/antigravity-sandbox.nix` and `packages/antigravity-customizations/`) — modify them via a `nix-config` PR, not in place. `~/.gemini/antigravity-cli/settings.json` has its mandatory keys reconciled declaratively on boot and daemon start; ${
        if cfg.mcpServers == { } then
          "`~/.gemini/config/mcp_config.json` and `~/.gemini/config/config.json` are local runtime state."
        else
          "`~/.gemini/config/config.json` is local runtime state."
      }
    ''
  );

  nixConfigRuleFile = pkgs.writeText "nix-config.md" ''
    ---
    trigger: model_decision
    description: "Use whenever inspecting, editing, updating, or verifying the nix-config repository."
    ---

    ${builtins.readFile ../../AGENTS.md}
  '';

  githubPrRuleFile = pkgs.writeText "github-pr-workflow.md" ''
    ---
    trigger: model_decision
    description: "Use whenever making code changes, committing, pushing, or opening pull requests in GitHub repositories such as nix-config or esphome-configs."
    ---

    When proposing changes in a GitHub repository from this sandbox:
    - If your project root is `/var/lib/antigravity/home/workspace`, never edit or run mutating `jj` commands inside the shared canonical checkout (`/var/lib/antigravity/home/workspace/<repo>`). For read-only `jj` inspection in a canonical checkout, always pass `--ignore-working-copy` (bare `jj` commands snapshot `@`).
    - Before editing a `jj` repository, claim an isolated pooled workspace with `agy-ws claim <repo>` (`--conv` defaults to `$ANTIGRAVITY_CONVERSATION_ID`). `agy-ws claim` automatically fetches `origin`, syncs the canonical checkout, symlinks configured untracked files (e.g., `esphome-configs/secrets.yaml`), and parks `@` cleanly atop `main@origin` — no immediate follow-up `jj git fetch` is needed. Use `agy-ws run <repo> -- <cmd...>` or `agy-ws path <repo>` to run commands inside your leased slot without repeating the full path; subagents automatically inherit their ancestor conversation's active lease.
    - Each claimed slot (`.worktrees/<repo>/slot-N`) is a real colocated `git` worktree (`.git` file pointing into `<repo>/.git/worktrees/slot-N`), so `git rev-parse --show-toplevel`, `nix run`, `nix eval`, and `nix build` inside the slot all resolve to the claimed slot rather than the canonical checkout. When evaluating or building newly added uncommitted files in a linked worktree before `jj` syncs the git worktree index, use `path:.#...` (do not run mutating `git add`).
    - Tracking `${cfg.githubApp.branchPrefix}*` bookmarks lets `jj git fetch --remote origin` automatically delete merged local bookmarks once GitHub deletes the remote branches; forget any remaining stale local `${cfg.githubApp.branchPrefix}*` bookmarks whose PRs are already merged or closed.
    - Keep every pull request strictly **1 commit** with a bookmark prefixed with `${cfg.githubApp.branchPrefix}`:
      - **Single logical change:** create 1 commit atop `main@origin` on `${cfg.githubApp.branchPrefix}<short-topic>`, push it with `jj --no-pager git push --remote origin --bookmark <bookmark>`, and open a PR with `gh pr create --base main --head <bookmark> --title "..." --body "..."`.
      - **Multi-step change or multi-PR batch:** stack single-commit bookmarks `${cfg.githubApp.branchPrefix}<step-1>`, `${cfg.githubApp.branchPrefix}<step-2>`, etc., push them together with `jj --no-pager git push --remote origin --bookmark <step-1> --bookmark <step-2> ...`, and open stacked PRs where the bottom PR targets `--base main` and each upper PR targets `--base ${cfg.githubApp.branchPrefix}<previous>`. Then register the ordered PR numbers (bottom-to-top) as a native GitHub Stack via `gh stack link <bottom-pr> <next-pr> ... <top-pr>` (fallback if `gh stack` is unavailable: `jq -n --argjson prs '[<bottom>, ..., <top>]' '{pull_requests: $prs}' | gh api --method POST -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2026-03-10" repos/<owner>/<repo>/stacks --input -`). Never run local branch-mutating `gh stack` commands (`init`, `add`, `rebase`, `modify`, `sync`) because `jj` owns version control, and never use GitHub's server-side "Rebase stack" button — commits rebased on GitHub lack the user's YubiKey SSH signature required by `hydra-auto-merge`.
    - Poll Hydra CI with `hydra-pr-status <PR#> [PR# ...]` (or `gh pr checks <PR#>` / `gh api repos/<owner>/<repo>/commits/<sha>/status`) until `ci/hydra:required` finishes on every layer (use `schedule` timers rather than shell `sleep`; Hydra polls PR jobsets every 60s, and failure logs are reachable read-only via `$HYDRA_READONLY_URL` per `deploy-and-hydra-logs.md`). If any check fails, fix it in the owning commit, let `jj` rebase any upper commits in the stack, push the updated `${cfg.githubApp.branchPrefix}` bookmark(s), and re-check until green.
    - Never push to `main` and never merge pull requests — leave the green, single-commit PR (or stack) ready for the user to review and sign with their YubiKey.
    - Once the `${cfg.githubApp.branchPrefix}*` bookmark(s) are pushed, PR(s) are open, and CI is green, park `@` on `main@origin` (`jj --no-pager new main@origin`) and run `agy-ws release <repo>`. (`agy-ws release` refuses dirty/unparked slots and cleans stray `result` symlinks; parking on `main@origin` ensures the next fetch cleanly deletes merged `${cfg.githubApp.branchPrefix}*` bookmarks and abandons superseded unsigned commits.)
  '';

  hasObservability = cfg.observability.deployLogsUrl != null || cfg.observability.hydraUrl != null;

  observabilityRuleFile = pkgs.writeText "deploy-and-hydra-logs.md" (
    ''
      ---
      trigger: model_decision
      description: "Use whenever checking NixOS fleet deployment status, deploy switch logs, closure diffs, or Hydra CI build/evaluation logs and failures."
      ---

      Read-only deployment and Hydra log proxies are reachable from this sandbox with `curl` (no authentication required):
    ''
    + lib.optionalString (cfg.observability.deployLogsUrl != null) ''

      ## Deploy logs (`$DEPLOY_LOGS_URL` = `${cfg.observability.deployLogsUrl}`)
      - `GET $DEPLOY_LOGS_URL/status.json` — fleet online state, path kind, current/desired store paths, latest deployment IDs/phases, and recent 30 deployments (pipe through `jq`)
      - `GET $DEPLOY_LOGS_URL/<host>/latest.txt` — plain-text ANSI-stripped metadata, closure diff, and switch log for `<host>`'s latest deployment
      - `GET $DEPLOY_LOGS_URL/<host>/<id>.txt` — plain-text deploy log for a specific deployment ID
    ''
    + lib.optionalString (cfg.observability.hydraUrl != null) ''

      ## Hydra read-only logs (`$HYDRA_READONLY_URL` = `${cfg.observability.hydraUrl}`)
      - Pass `-L` to `curl` on raw log and `latest-eval` endpoints (Hydra responds with 301/302 redirects to `/log/<drv>`, `/build/<id>/step/<step>/log/...`, `/runcommandlog/<uuid>`, or `/eval/<id>`)
      - `GET $HYDRA_READONLY_URL/build/<id>` — build summary (send `Accept: application/json` for JSON)
      - `GET $HYDRA_READONLY_URL/build/<id>/constituents` — constituent builds of an aggregate job such as `required`
      - `GET $HYDRA_READONLY_URL/build/<id>/log/raw` — raw build log (redirects to `/log/<drv>`)
      - `GET $HYDRA_READONLY_URL/build/<id>/step/<step>/log/raw` — raw log for a specific derivation step (legacy `/build/<id>/nixlog/<step>/raw` redirects here; use `/log/<drv>?tail=50` for raw tail)
      - `GET $HYDRA_READONLY_URL/build/<id>/runcommandlog/<uuid>/raw` — raw runcommand hook output (redirects to `/runcommandlog/<uuid>`)
      - `GET $HYDRA_READONLY_URL/eval/<id>` and `/eval/<id>/builds` — evaluation metadata and builds
      - `GET $HYDRA_READONLY_URL/jobset/<project>/<jobset>` (`/evals`, `/latest-eval`, `/errors`) and `/project/<project>` — `/errors` shows Nix evaluation errors when a job fails to evaluate
      - `GET $HYDRA_READONLY_URL/queue-summary`, `/status`, `/steps`, `/api/latestbuilds`
    ''
  );

  guestVolumes = [
    {
      image = "state.img";
      mountPoint = "/var/lib/antigravity";
      size = cfg.stateVolumeSize;
    }
  ];

  prepareGuestVolumesScript = pkgs.writeShellApplication {
    name = "prepare-microvm-volumes-${cfg.vmName}";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.e2fsprogs
      pkgs.gawk
    ];
    text = ''
      # Reclaim obsolete writable overlay volumes replaced by the host nix-daemon vsock proxy.
      rm -f nix-store.img nix-var.img

      grow_volume() {
        local image="$1"
        local target_mib="$2"

        if [ ! -f "$image" ]; then
          return 0
        fi

        local target_bytes=$((target_mib * 1024 * 1024))
        local current_bytes
        current_bytes="$(stat -c%s "$image")"

        if [ "$current_bytes" -lt "$target_bytes" ]; then
          truncate -s "''${target_mib}M" "$image"
          current_bytes="$(stat -c%s "$image")"
        fi

        local dumpe2fs_out block_count block_size fs_bytes
        dumpe2fs_out="$(LC_ALL=C dumpe2fs -h "$image" 2>/dev/null)"
        block_count="$(awk -F: '/^Block count:/ { gsub(/[[:space:]]/, "", $2); print $2; exit }' <<< "$dumpe2fs_out")"
        block_size="$(awk -F: '/^Block size:/ { gsub(/[[:space:]]/, "", $2); print $2; exit }' <<< "$dumpe2fs_out")"

        if [ -z "$block_count" ] || [ -z "$block_size" ]; then
          echo "Failed to read ext4 geometry for $image" >&2
          return 1
        fi

        fs_bytes=$((block_count * block_size))
        if [ "$((current_bytes - fs_bytes))" -ge "$block_size" ]; then
          local fsck_rc=0
          e2fsck -f -p "$image" || fsck_rc=$?
          if [ "$fsck_rc" -ge 4 ]; then
            echo "e2fsck failed on $image with exit code $fsck_rc" >&2
            return "$fsck_rc"
          fi
          resize2fs "$image"
        fi
      }

      ${lib.concatMapStringsSep "\n" (
        volume: "grow_volume ${lib.escapeShellArg volume.image} ${toString volume.size}"
      ) guestVolumes}
    '';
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
      default =
        let
          ifaces = builtins.attrNames config.sebastianrasor.systemd-networkd.interfacesRequiredForOnline;
        in
        if ifaces != [ ] then lib.head ifaces else "";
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
      enable = lib.mkEnableOption "host nix-daemon access over AF_VSOCK with read-only /nix/store inside the MicroVM";

      vsockPort = lib.mkOption {
        type = lib.types.port;
        default = 8889;
        description = "AF_VSOCK port bridging the guest nix-daemon socket to the host Nix daemon (must not conflict with cloud-hypervisor's notify port 8888).";
      };

      blockNixbldPrivateEgress = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Reject host nixbld Fixed-Output Derivation egress to private/LAN/Tailscale/loopback addresses (except systemd-resolved on 127.0.0.53:53).";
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

    githubApp = {
      enable = lib.mkEnableOption "GitHub App authentication for pushing PR branches from the sandbox";

      configDir = lib.mkOption {
        type = lib.types.str;
        default = "/var/lib/antigravity/home/.config/github-app";
        description = "Directory containing app-id, installation-id, and private-key.pem inside the MicroVM.";
      };

      branchPrefix = lib.mkOption {
        type = lib.types.str;
        default = "agy/";
        description = "Prefix applied to sandbox-pushed jj bookmarks.";
      };
    };

    observability = {
      deployLogsUrl = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional read-only deploy-logs base URL exported as DEPLOY_LOGS_URL inside the MicroVM.";
      };

      hydraUrl = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional read-only Hydra base URL exported as HYDRA_READONLY_URL inside the MicroVM.";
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

      auditTimeoutSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 600;
        description = "Timeout in seconds for scheduled deep audits.";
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

      rules = lib.mkOption {
        type = lib.types.attrsOf lib.types.anything;
        default = { };
        description = "Optional overrides written to monitor-rules.json for filter deadbands, watchdog thresholds, and household entity rules.";
      };

      agyProject = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional local Antigravity project ID or name passed via --project for ha-monitor conversations (defaults to CLI Project when null).";
      };
    };

    autoUpdate = {
      enable = lib.mkEnableOption "scheduled autonomous nix-config updates inside the sandbox MicroVM";

      calendar = lib.mkOption {
        type = lib.types.str;
        default = "Sun *-*-* 03:00:00";
        description = "systemd OnCalendar schedule for autonomous nix-config updates.";
      };

      randomizedDelaySec = lib.mkOption {
        type = lib.types.str;
        default = "15m";
        description = "Maximum random delay before starting the scheduled update run.";
      };

      model = lib.mkOption {
        type = lib.types.str;
        default = "gemini-pro-orchestrator-neon";
        description = "Antigravity model slug used for scheduled autonomous nix-config updates.";
      };

      timeoutSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 10800;
        description = "Print-mode timeout in seconds for scheduled autonomous nix-config updates.";
      };

      agyProject = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = "workspace";
        description = "Optional local Antigravity project ID or name passed via --project for update conversations.";
      };

      branchName = lib.mkOption {
        type = lib.types.str;
        default = "${cfg.githubApp.branchPrefix}update";
        description = "Git branch / jj bookmark name used for autonomous update PRs.";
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
        {
          assertion = !cfg.nix.enable || cfg.hypervisor == "cloud-hypervisor";
          message = "sebastianrasor.antigravity-sandbox: nix.enable requires hypervisor = \"cloud-hypervisor\" for AF_VSOCK socket multiplexing.";
        }
        {
          assertion = !cfg.nix.enable || cfg.nix.vsockPort != 8888;
          message = "sebastianrasor.antigravity-sandbox: nix.vsockPort must not be 8888 (reserved for cloud-hypervisor systemd-notify).";
        }
        {
          assertion = !cfg.nix.enable || config.nix.enable;
          message = "sebastianrasor.antigravity-sandbox: nix.enable requires host config.nix.enable = true.";
        }
        {
          assertion = cfg.externalInterface != "";
          message = "sebastianrasor.antigravity-sandbox: externalInterface must be non-empty (set it explicitly or configure sebastianrasor.systemd-networkd.interfacesRequiredForOnline).";
        }
        {
          assertion = !cfg.autoUpdate.enable || (cfg.nix.enable && cfg.githubApp.enable);
          message = "sebastianrasor.antigravity-sandbox: autoUpdate.enable requires nix.enable = true and githubApp.enable = true.";
        }
        {
          assertion =
            !cfg.autoUpdate.enable || lib.hasPrefix cfg.githubApp.branchPrefix cfg.autoUpdate.branchName;
          message = "sebastianrasor.antigravity-sandbox: autoUpdate.branchName must start with githubApp.branchPrefix.";
        }
      ];

      users = lib.mkIf cfg.nix.enable {
        groups."antigravity-nix-proxy" = { };
        users."antigravity-nix-proxy" = {
          isSystemUser = true;
          group = "antigravity-nix-proxy";
          description = "Unprivileged host nix-daemon socket proxy for Antigravity MicroVM";
        };
      };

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

        sockets."microvm-nix-daemon-proxy-${cfg.vmName}" = lib.mkIf cfg.nix.enable {
          description = "Host nix-daemon AF_VSOCK proxy socket for MicroVM '${cfg.vmName}'";
          # Avoid sockets.target (part of basic.target) since microvm-prepare runs after basic.target.
          wantedBy = [ "microvms.target" ];
          conflicts = [ "shutdown.target" ];
          after = [
            "microvm-prepare-${cfg.vmName}.service"
            "sysinit.target"
          ];
          requires = [ "microvm-prepare-${cfg.vmName}.service" ];
          before = [
            "microvm@${cfg.vmName}.service"
            "shutdown.target"
          ];
          unitConfig = {
            DefaultDependencies = false;
            RequiresMountsFor = [ "/var/lib/microvms" ];
          };
          listenStreams = [
            "/var/lib/microvms/${cfg.vmName}/notify.vsock_${toString cfg.nix.vsockPort}"
          ];
          socketConfig = {
            SocketUser = "microvm";
            SocketGroup = "kvm";
            SocketMode = "0660";
            RemoveOnStop = true;
          };
        };

        services = {
          # On impermanence hosts, systemd-tmpfiles-resetup can run before var-lib-microvms.mount
          # is mounted on the first rebuild. Ensure the VM dir exists inside the mount before
          # microvm.nix services chdir into it.
          "microvm-prepare-${cfg.vmName}" = {
            description = "Prepare persistent state directory for MicroVM '${cfg.vmName}'";
            before = [
              "install-microvm-${cfg.vmName}.service"
              "microvm-set-booted@${cfg.vmName}.service"
            ]
            ++ lib.optional cfg.nix.enable "microvm-nix-daemon-proxy-${cfg.vmName}.socket";
            requiredBy = [
              "install-microvm-${cfg.vmName}.service"
              "microvm-set-booted@${cfg.vmName}.service"
            ]
            ++ lib.optional cfg.nix.enable "microvm-nix-daemon-proxy-${cfg.vmName}.socket";
            unitConfig.RequiresMountsFor = [ "/var/lib/microvms" ];
            serviceConfig = {
              Type = "oneshot";
              RemainAfterExit = true;
            };
            script = ''
              ${lib.getExe' pkgs.coreutils "install"} -d -o microvm -g kvm -m 0775 /var/lib/microvms/${cfg.vmName}
            '';
          };

          "microvm-nix-daemon-proxy-${cfg.vmName}" = lib.mkIf cfg.nix.enable {
            description = "Unprivileged host nix-daemon socket proxy for MicroVM '${cfg.vmName}'";
            requires = [
              "microvm-nix-daemon-proxy-${cfg.vmName}.socket"
              "nix-daemon.socket"
            ];
            after = [
              "microvm-nix-daemon-proxy-${cfg.vmName}.socket"
              "nix-daemon.socket"
            ];
            serviceConfig = {
              User = "antigravity-nix-proxy";
              Group = "antigravity-nix-proxy";
              ExecStart = "${pkgs.systemd}/lib/systemd/systemd-socket-proxyd --exit-idle-time=5min /nix/var/nix/daemon-socket/socket";
              CapabilityBoundingSet = "";
              LockPersonality = true;
              MemoryDenyWriteExecute = true;
              NoNewPrivileges = true;
              PrivateNetwork = true;
              PrivateTmp = true;
              ProtectHome = true;
              ProtectSystem = "strict";
              ReadWritePaths = [ "/nix/var/nix/daemon-socket" ];
              RestrictAddressFamilies = [ "AF_UNIX" ];
              RestrictNamespaces = true;
              RestrictRealtime = true;
              RestrictSUIDSGID = true;
              SystemCallFilter = [ "@system-service" ];
            };
          };

          # microvm.nix only adds guest system.build.toplevel to restartTriggers, so host-side
          # runner changes (volume sizes, preStart, vcpu, mem) would not restart the VM on rebuild.
          "microvm@${cfg.vmName}" = {
            requires = lib.optional cfg.nix.enable "microvm-nix-daemon-proxy-${cfg.vmName}.socket";
            after = lib.optional cfg.nix.enable "microvm-nix-daemon-proxy-${cfg.vmName}.socket";
            restartTriggers = [
              config.microvm.vms.${cfg.vmName}.config.config.microvm.declaredRunner
            ];
          };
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

          extraCommands =
            let
              hasTailscaleTargets = tailscaleTargets != [ ];
              blockNixbld = cfg.nix.enable && cfg.nix.blockNixbldPrivateEgress;
              mangleRules = [
                "*mangle"
                ":agy-sandbox-in - [0:0]"
                "-A agy-sandbox-in ! -s ${cfg.guestAddress}/32 -j DROP"
                "-A agy-sandbox-in -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT"
              ]
              ++ lib.concatMap (
                target:
                map (
                  port: "-A agy-sandbox-in -d ${target.address} -p tcp --dport ${toString port} -j ACCEPT"
                ) target.ports
              ) cfg.allowedTargets
              ++ map (cidr: "-A agy-sandbox-in -d ${cidr} -j DROP") ipv4BlockedRanges
              ++ [ "-A agy-sandbox-in -j ACCEPT" ]
              ++ lib.optionals hasTailscaleTargets [
                ":agy-sandbox-ts-mangle - [0:0]"
                "-A agy-sandbox-ts-mangle -i ${tailscaleInterface} -o ${tapInterface} -m conntrack ! --ctstate ESTABLISHED,RELATED -j DROP"
                "-A agy-sandbox-ts-mangle -i ${tapInterface} -o ${tailscaleInterface} -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu"
              ]
              ++ [ "COMMIT" ];
              filterRules =
                lib.optionals (hasTailscaleTargets || blockNixbld) [ "*filter" ]
                ++ lib.optionals hasTailscaleTargets (
                  [
                    ":agy-sandbox-ts-fwd - [0:0]"
                    "-A agy-sandbox-ts-fwd -i ${tailscaleInterface} -o ${tapInterface} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT"
                  ]
                  ++ lib.concatMap (
                    target:
                    map (
                      port:
                      "-A agy-sandbox-ts-fwd -i ${tapInterface} -o ${tailscaleInterface} -s ${cfg.guestAddress}/32 -d ${target.address} -p tcp --dport ${toString port} -j ACCEPT"
                    ) target.ports
                  ) tailscaleTargets
                )
                ++ lib.optionals blockNixbld (
                  [
                    ":agy-sandbox-nixbld-out - [0:0]"
                    "-A agy-sandbox-nixbld-out -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT"
                    "-A agy-sandbox-nixbld-out -d 127.0.0.53/32 -p udp --dport 53 -j ACCEPT"
                    "-A agy-sandbox-nixbld-out -d 127.0.0.53/32 -p tcp --dport 53 -j ACCEPT"
                  ]
                  ++ map (cidr: "-A agy-sandbox-nixbld-out -d ${cidr} -j REJECT") ipv4BlockedRanges
                  ++ [ "-A agy-sandbox-nixbld-out -j RETURN" ]
                )
                ++ lib.optionals (hasTailscaleTargets || blockNixbld) [ "COMMIT" ];
              natRules = lib.optionals hasTailscaleTargets (
                [
                  "*nat"
                  ":agy-sandbox-ts-nat - [0:0]"
                ]
                ++ lib.concatMap (
                  target:
                  map (
                    port:
                    "-A agy-sandbox-ts-nat -s ${cfg.guestAddress}/32 -d ${target.address} -p tcp --dport ${toString port} -o ${tailscaleInterface} -j MASQUERADE"
                  ) target.ports
                ) tailscaleTargets
                ++ [ "COMMIT" ]
              );
              v4Restore = lib.concatStringsSep "\n" (mangleRules ++ filterRules ++ natRules);
              v6FilterRestore = lib.concatStringsSep "\n" (
                [
                  "*filter"
                  ":agy-sandbox-nixbld-out - [0:0]"
                  "-A agy-sandbox-nixbld-out -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT"
                ]
                ++ map (cidr: "-A agy-sandbox-nixbld-out -d ${cidr} -j REJECT") ipv6BlockedRanges
                ++ [
                  "-A agy-sandbox-nixbld-out -j RETURN"
                  "COMMIT"
                ]
              );
            in
            ''
              # Atomically replace user-defined chains via --noflush to avoid live -F fail-open windows.
              iptables-restore -w --noflush <<'EOF'
              ${v4Restore}
              EOF

              iptables -w -t mangle -C PREROUTING -i ${tapInterface} -j agy-sandbox-in 2>/dev/null \
                || iptables -w -t mangle -I PREROUTING 1 -i ${tapInterface} -j agy-sandbox-in

              ip6tables -w -t mangle -C PREROUTING -i ${tapInterface} -j DROP 2>/dev/null \
                || ip6tables -w -t mangle -I PREROUTING 1 -i ${tapInterface} -j DROP

              ${lib.optionalString hasTailscaleTargets ''
                # Prevent unsolicited inbound connections from tailnet peers into the MicroVM,
                # and clamp TCP MSS to Tailscale's 1280-byte MTU to avoid stalled TLS handshakes.
                iptables -w -t mangle -C FORWARD -j agy-sandbox-ts-mangle 2>/dev/null \
                  || iptables -w -t mangle -I FORWARD 1 -j agy-sandbox-ts-mangle

                # Explicitly permit forwarding and Tailscale-IP masquerading only for allowlisted Tailscale targets/ports.
                iptables -w -C FORWARD -j agy-sandbox-ts-fwd 2>/dev/null \
                  || iptables -w -A FORWARD -j agy-sandbox-ts-fwd

                iptables -w -t nat -C POSTROUTING -j agy-sandbox-ts-nat 2>/dev/null \
                  || iptables -w -t nat -A POSTROUTING -j agy-sandbox-ts-nat
              ''}

              ${lib.optionalString blockNixbld ''
                # Block host nixbld Fixed-Output Derivations from reaching localhost, LAN, or tailnet
                # services (allowing systemd-resolved DNS on 127.0.0.53:53).
                iptables -w -C OUTPUT -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out 2>/dev/null \
                  || iptables -w -I OUTPUT 1 -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out

                ip6tables-restore -w --noflush <<'EOF'
                ${v6FilterRestore}
                EOF
                ip6tables -w -C OUTPUT -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out 2>/dev/null \
                  || ip6tables -w -I OUTPUT 1 -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out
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

            iptables -w -D OUTPUT -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out 2>/dev/null || true
            iptables -w -F agy-sandbox-nixbld-out 2>/dev/null || true
            iptables -w -X agy-sandbox-nixbld-out 2>/dev/null || true

            ip6tables -w -D OUTPUT -m owner --gid-owner nixbld -j agy-sandbox-nixbld-out 2>/dev/null || true
            ip6tables -w -F agy-sandbox-nixbld-out 2>/dev/null || true
            ip6tables -w -X agy-sandbox-nixbld-out 2>/dev/null || true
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
            preStart = lib.getExe prepareGuestVolumesScript;
            vsock.cid = cfg.vsockCid;
            registerClosure = false;

            shares = [
              {
                proto = "virtiofs";
                tag = "store";
                source = "/nix/store";
                mountPoint = "/nix/store";
                readOnly = true;
              }
            ];

            volumes = guestVolumes;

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

          zramSwap.enable = true;

          systemd = {
            network = {
              enable = true;
              networks."10-eth" = {
                matchConfig.MACAddress = guestMac;
                address = [ "${cfg.guestAddress}/24" ];
                gateway = [ cfg.hostAddress ];
              };
            };

            sockets.nix-daemon-vsock-proxy = lib.mkIf cfg.nix.enable {
              description = "Forward guest nix-daemon socket connections to the host over AF_VSOCK";
              wantedBy = [ "sockets.target" ];
              listenStreams = [ "/nix/var/nix/daemon-socket/socket" ];
              socketConfig = {
                Accept = true;
                SocketMode = "0666";
                DirectoryMode = "0755";
              };
            };

            services = {
              sshd.unitConfig.RequiresMountsFor = [
                "/var/lib/antigravity"
              ];

              # Override nixpkgs' chmod 0755 to match the 0700 tmpfiles rule and wait for state mount.
              sshd-keygen = {
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                script = lib.mkForce ''
                  if ! [ -s ${lib.escapeShellArg guestSshHostKey} ]; then
                    if ! [ -h ${lib.escapeShellArg guestSshHostKey} ]; then
                      rm -f ${lib.escapeShellArg guestSshHostKey}
                    fi
                    mkdir -p "$(dirname ${lib.escapeShellArg guestSshHostKey})"
                    chmod 0700 "$(dirname ${lib.escapeShellArg guestSshHostKey})"
                    ssh-keygen -t ed25519 -f ${lib.escapeShellArg guestSshHostKey} -N ""
                  fi
                '';
              };

              "nix-daemon-vsock-proxy@" = lib.mkIf cfg.nix.enable {
                description = "Per-connection AF_VSOCK bridge to host nix-daemon";
                serviceConfig = {
                  ExecStart = "${lib.getExe pkgs.socat} STDIO VSOCK-CONNECT:2:${toString cfg.nix.vsockPort}";
                  StandardInput = "socket";
                  StandardError = "journal";
                  User = "nix-vsock-proxy";
                  Group = "nix-vsock-proxy";
                  CapabilityBoundingSet = "";
                  LockPersonality = true;
                  MemoryDenyWriteExecute = true;
                  NoNewPrivileges = true;
                  PrivateTmp = true;
                  ProtectHome = true;
                  ProtectSystem = "strict";
                  RestrictAddressFamilies = [
                    "AF_UNIX"
                    "AF_VSOCK"
                  ];
                  RestrictNamespaces = true;
                  RestrictRealtime = true;
                  RestrictSUIDSGID = true;
                };
              };

              antigravity-settings-sync = {
                description = "Reconcile mandatory Antigravity CLI settings keys";
                wantedBy = [ "multi-user.target" ];
                after = [ "systemd-tmpfiles-setup.service" ];
                before = [ "systemd-user-sessions.service" ];
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = lib.getExe syncAntigravitySettingsScript;
                };
              };

              agy-ws-prune = {
                description = "Prune excess clean unleased agy-ws workspace slots";
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe pkgs.agy-ws} prune --keep 2";
                };
              };

              cargo-clean-all = {
                description = "Clean stale Cargo target artifacts across workspace slots";
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe pkgs.cargo-clean-all} --yes --keep-size 2GB /var/lib/antigravity/home/workspace";
                };
              };

              agy-conversations-clean = {
                description = "Prune aged Antigravity CLI conversations and brain state";
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                environment.HOME = "/var/lib/antigravity/home";
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  ExecStart = "${lib.getExe' pkgs.antigravity-cli "agy"} conversations clean --older-than 14d --keep-recent 50 --yes";
                };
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
                  Type = "notify";
                  WatchdogSec = 120;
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

              nix-config-auto-update = lib.mkIf cfg.autoUpdate.enable {
                description = "Scheduled autonomous nix-config update via Antigravity CLI";
                after = [ "network-online.target" ];
                wants = [ "network-online.target" ];
                unitConfig.RequiresMountsFor = [ "/var/lib/antigravity" ];
                path = [
                  "/var/lib/antigravity/home/.gemini/antigravity-cli"
                  "/run/current-system/sw"
                  "/run/wrappers"
                ];
                environment = {
                  HOME = "/var/lib/antigravity/home";
                  CARGO_INCREMENTAL = "0";
                  NO_COLOR = "1";
                  SCCACHE_CACHE_SIZE = "6G";
                  SCCACHE_DIR = "/var/lib/antigravity/home/.cache/sccache";
                  NIX_REMOTE = "daemon";
                  DIRENV_CONFIG = "/etc/direnv";
                  GH_STACK_NO_UPDATE_NOTIFIER = "1";
                }
                // lib.optionalAttrs (cfg.observability.deployLogsUrl != null) {
                  DEPLOY_LOGS_URL = cfg.observability.deployLogsUrl;
                }
                // lib.optionalAttrs (cfg.observability.hydraUrl != null) {
                  HYDRA_READONLY_URL = cfg.observability.hydraUrl;
                };
                serviceConfig = {
                  Type = "oneshot";
                  User = "antigravity";
                  Group = "antigravity";
                  WorkingDirectory = "/var/lib/antigravity/home/workspace";
                  TimeoutStartSec = cfg.autoUpdate.timeoutSeconds + 300;
                  ExecStart = lib.getExe autoUpdateScript;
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

              agy-ws-prune = {
                description = "Schedule daily cleanup of excess agy-ws workspace slots";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = "daily";
                  Persistent = true;
                };
              };
              cargo-clean-all = {
                description = "Schedule daily cleanup of stale Cargo target artifacts";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = "daily";
                  Persistent = true;
                };
              };

              agy-conversations-clean = {
                description = "Schedule daily cleanup of aged Antigravity conversations";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = "daily";
                  Persistent = true;
                };
              };

              nix-config-auto-update = lib.mkIf cfg.autoUpdate.enable {
                description = "Schedule weekly autonomous nix-config updates";
                wantedBy = [ "timers.target" ];
                timerConfig = {
                  OnCalendar = cfg.autoUpdate.calendar;
                  RandomizedDelaySec = cfg.autoUpdate.randomizedDelaySec;
                  Persistent = true;
                };
              };
            };

            user.services.antigravity-cli-daemon = {
              description = "Antigravity remote-control daemon";
              # Preserve systemd --user's PAM PATH (/run/wrappers/bin:...:/run/current-system/sw/bin)
              # so agy hooks (sh -c ...) and tools work instead of being restricted to systemd.defaultPath.
              enableDefaultPath = false;
              after = [ "network.target" ];
              wantedBy = [ "default.target" ];
              unitConfig = {
                StartLimitIntervalSec = 0;
                ConditionPathExists = "/var/lib/antigravity/home/.gemini/antigravity-cli/antigravity-oauth-token";
              };
              serviceConfig = {
                Type = "simple";
                ExecStartPre = lib.getExe syncAntigravitySettingsScript;
                ExecStart = "${lib.getExe' pkgs.antigravity-cli "agy"} remote-control serve";
                Restart = "on-failure";
                RestartSec = "10s";
                RestartPreventExitStatus = 3;
                TimeoutStopSec = "30s";
              };
            };

            tmpfiles.rules = [
              "d /var/lib/antigravity/ssh 0700 root root -"
              "d /var/lib/antigravity/home 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/workspace 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.cache 0755 antigravity antigravity -"
              "R /var/lib/antigravity/home/.cache/cargo-target - - - -"
              "d /var/lib/antigravity/home/.cache/sccache 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.cache/esphome 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.cache/platformio 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.cargo 0750 antigravity antigravity -"
              "e /var/lib/antigravity/home/.gemini/antigravity-cli/brain/*/scratch - - - 7d"
              "d /var/lib/antigravity/home/.config 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config/agy-ws 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config/gcloud 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config/jj 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/antigravity-cli 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/config 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/config/rules 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/config/skills 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.gemini/config/plugins 0750 antigravity antigravity -"
              "d /var/lib/antigravity/home/.local 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.local/share 0755 antigravity antigravity -"
              "r /var/lib/antigravity/home/workspace/.agents/rules/sandbox-environment.md - - - -"
              "r /var/lib/antigravity/home/.config/systemd/user/antigravity-cli-daemon.service - - - -"
              "r /var/lib/antigravity/home/.config/systemd/user/default.target.wants/antigravity-cli-daemon.service - - - -"
              "L+ /var/lib/antigravity/home/.cargo/config.toml - - - - ${cargoConfigFile}"
              "L+ /var/lib/antigravity/home/.config/agy-ws/includes.json - - - - ${agyWsIncludesFile}"
              "L+ /var/lib/antigravity/home/.config/jj/config.toml - - - - ${jjConfigFile}"
              "L+ /var/lib/antigravity/home/.gemini/config/hooks.json - - - - ${hooksConfigFile}"
              "L+ /var/lib/antigravity/home/workspace/AGENTS.md - - - - ${sandboxEnvironmentRuleFile}"
              "L+ /var/lib/antigravity/home/.gemini/config/rules/home-assistant.md - - - - ${pkgs.antigravity-customizations}/rules/home-assistant.md"
              "L+ /var/lib/antigravity/home/.gemini/config/rules/nix-config.md - - - - ${nixConfigRuleFile}"
              "L+ /var/lib/antigravity/home/.gemini/config/rules/rust-guidelines.md - - - - ${pkgs.antigravity-customizations}/rules/rust-guidelines.md"
              "L+ /var/lib/antigravity/home/.gemini/config/rules/fish-shell.md - - - - ${pkgs.antigravity-customizations}/rules/fish-shell.md"
              "L+ /var/lib/antigravity/home/.gemini/config/skills/rust-guidelines - - - - ${pkgs.antigravity-customizations}/skills/rust-guidelines"
              "L+ /var/lib/antigravity/home/.gemini/config/skills/nix-config-update - - - - ${pkgs.antigravity-customizations}/skills/nix-config-update"
              "L+ /var/lib/antigravity/home/.gemini/config/plugins/egm - - - - ${pkgs.antigravity-customizations}/plugins/egm"
              "L+ /var/lib/antigravity/home/.gemini/config/plugins/jj-sensei - - - - ${pkgs.antigravity-customizations}/plugins/jj-sensei"
              "L+ /var/lib/antigravity/home/.gemini/config/plugins/rust-guidelines-guard - - - - ${pkgs.antigravity-customizations}/plugins/rust-guidelines-guard"
              "L+ /var/lib/antigravity/home/.local/share/rust-docs - - - - ${pkgs.antigravity-customizations}/share/rust-docs"
            ]
            ++ lib.optionals (cfg.mcpServers != { }) [
              "L+ /var/lib/antigravity/home/.gemini/config/mcp_config.json - - - - ${mcpConfigFile}"
            ]
            ++ lib.optionals cfg.githubApp.enable [
              "d ${cfg.githubApp.configDir} 0700 antigravity antigravity -"
              "d /var/lib/antigravity/home/.config/git 0755 antigravity antigravity -"
              "L+ /var/lib/antigravity/home/.config/git/config - - - - ${gitConfigFile}"
              "L+ /var/lib/antigravity/home/.gemini/config/rules/github-pr-workflow.md - - - - ${githubPrRuleFile}"
              "d /var/lib/antigravity/home/.local/share/gh 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.local/share/gh/extensions 0755 antigravity antigravity -"
              "d /var/lib/antigravity/home/.local/share/gh/extensions/gh-stack 0755 antigravity antigravity -"
              "L+ /var/lib/antigravity/home/.local/share/gh/extensions/gh-stack/gh-stack - - - - ${lib.getExe pkgs.gh-stack}"
            ]
            ++ lib.optionals hasObservability [
              "L+ /var/lib/antigravity/home/.gemini/config/rules/deploy-and-hydra-logs.md - - - - ${observabilityRuleFile}"
            ]
            ++ lib.optionals cfg.haMonitor.enable [
              "d ${haMonitorDir} 0750 antigravity antigravity -"
              "d ${haMonitorDir}/data 0750 antigravity antigravity -"
              "d ${haMonitorDir}/data/transcripts 0750 antigravity antigravity -"
              "d ${haMonitorDir}/secrets 0700 antigravity antigravity -"
              "d ${haMonitorWorkspace} 0750 antigravity antigravity -"
              "r ${haMonitorWorkspace}/.agents/hooks.json - - - -"
              "r ${haMonitorWorkspace}/.agents/rules/ha-watchdog.md - - - -"
              "L+ ${haMonitorWorkspace}/monitor-settings.json - - - - ${haMonitorSettingsFile}"
              "L+ ${haMonitorWorkspace}/verdict-schema.json - - - - ${haMonitorVerdictSchemaFile}"
              "L+ ${haMonitorWorkspace}/AGENTS.md - - - - ${haMonitorRuleFile}"
              "C ${haMonitorWorkspace}/home-baseline.md 0640 antigravity antigravity - ${haMonitorSeedBaselineFile}"
            ]
            ++ lib.optionals (cfg.haMonitor.enable && cfg.haMonitor.rules != { }) [
              "L+ ${haMonitorWorkspace}/monitor-rules.json - - - - ${haMonitorRulesFile}"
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
                path = guestSshHostKey;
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
            daemon.enable = false;
            nrBuildUsers = 0;
            registry.nixpkgs.flake = nixpkgs;
            settings = {
              allow-import-from-derivation = false;
              experimental-features = [
                "nix-command"
                "flakes"
              ];
              warn-dirty = false;
            };
          };

          users = {
            mutableUsers = false;
            groups = {
              antigravity = { };
            }
            // lib.optionalAttrs cfg.nix.enable {
              nix-vsock-proxy = { };
            };
            users = {
              root = {
                hashedPassword = "!";
                openssh.authorizedKeys.keys = constants.sshPublicKeys;
              };
              antigravity = {
                isNormalUser = true;
                group = "antigravity";
                extraGroups = [ "systemd-journal" ];
                home = "/var/lib/antigravity/home";
                createHome = true;
                linger = true;
                openssh.authorizedKeys.keys = constants.sshPublicKeys;
              };
            }
            // lib.optionalAttrs cfg.nix.enable {
              nix-vsock-proxy = {
                isSystemUser = true;
                group = "nix-vsock-proxy";
              };
            };
          };

          programs.direnv = lib.mkIf cfg.nix.enable {
            enable = true;
            silent = true;
            nix-direnv.enable = true;
            settings.whitelist.prefix = [
              "/var/lib/antigravity/home/workspace/nix-config"
              "/var/lib/antigravity/home/workspace/esphome-configs"
              "/var/lib/antigravity/home/workspace/.worktrees/nix-config"
              "/var/lib/antigravity/home/workspace/.worktrees/esphome-configs"
            ];
          };

          environment = {
            sessionVariables = {
              CARGO_INCREMENTAL = "0";
              ESPHOME_DATA_DIR = "/var/lib/antigravity/home/.cache/esphome";
              NO_COLOR = "1";
              PLATFORMIO_CORE_DIR = "/var/lib/antigravity/home/.cache/platformio";
              SCCACHE_CACHE_SIZE = "6G";
              SCCACHE_DIR = "/var/lib/antigravity/home/.cache/sccache";
            }
            // lib.optionalAttrs (cfg.observability.deployLogsUrl != null) {
              DEPLOY_LOGS_URL = cfg.observability.deployLogsUrl;
            }
            // lib.optionalAttrs (cfg.observability.hydraUrl != null) {
              HYDRA_READONLY_URL = cfg.observability.hydraUrl;
            }
            // lib.optionalAttrs cfg.githubApp.enable {
              GH_STACK_NO_UPDATE_NOTIFIER = "1";
            }
            // lib.optionalAttrs cfg.nix.enable {
              DIRENV_CONFIG = "/etc/direnv";
              NIX_REMOTE = "daemon";
            };

            systemPackages =
              with pkgs;
              [
                agy-ws
                antigravity-cli
                antigravity-customizations
                binutils
                cargo
                cargo-nextest
                cargo-clean-all
                clippy
                curl
                deadnix
                dix
                fd
                file
                gcc
                git
                googleCloudSdk
                jq
                jujutsu
                lsof
                mold
                nix-diff
                nix-eval-jobs
                nixfmt
                nvd
                python3
                ripgrep
                rustc
                rustfmt
                sccache
                shellcheck
                shfmt
                sqlite
                statix
                tree
                unzip
                yq-go
              ]
              ++ lib.optionals cfg.githubApp.enable [
                ghWrapped
                pkgs.gh-stack
                pkgs.github-app-token
              ]
              ++ lib.optional (cfg.githubApp.enable && cfg.observability.hydraUrl != null) hydraPrStatus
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
