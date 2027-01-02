{ constants, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.pocket-id;
  jsonFormat = pkgs.formats.json { };

  userSubmodule = lib.types.submodule (
    { name, config, ... }:
    {
      options = {
        id = lib.mkOption {
          type = lib.types.str;
          description = "Stable UUID used as the OIDC sub claim.";
        };
        username = lib.mkOption {
          type = lib.types.str;
          default = name;
        };
        email = lib.mkOption {
          type = lib.types.str;
        };
        emailVerified = lib.mkOption {
          type = lib.types.bool;
          default = true;
        };
        firstName = lib.mkOption {
          type = lib.types.str;
        };
        lastName = lib.mkOption {
          type = lib.types.str;
          default = "";
        };
        displayName = lib.mkOption {
          type = lib.types.str;
          default = "${config.firstName}${lib.optionalString (config.lastName != "") " ${config.lastName}"}";
        };
        isAdmin = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        disabled = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
      };
    }
  );

  groupSubmodule = lib.types.submodule (
    { name, ... }:
    {
      options = {
        name = lib.mkOption {
          type = lib.types.str;
          default = name;
        };
        friendlyName = lib.mkOption {
          type = lib.types.str;
        };
        notes = lib.mkOption {
          type = lib.types.str;
          default = "";
        };
        members = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ ];
          description = "Attribute names in sebastianrasor.pocket-id.users belonging to this group.";
        };
      };
    }
  );

  clientSubmodule = lib.types.submodule (
    { name, ... }:
    {
      options = {
        id = lib.mkOption {
          type = lib.types.str;
          default = name;
        };
        name = lib.mkOption {
          type = lib.types.str;
        };
        notes = lib.mkOption {
          type = lib.types.str;
          default = "";
        };
        callbackURLs = lib.mkOption {
          type = lib.types.listOf lib.types.str;
        };
        logoutCallbackURLs = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ ];
        };
        launchURL = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
        };
        isPublic = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        pkceEnabled = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        requiresReauthentication = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        skipConsent = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        isGroupRestricted = lib.mkOption {
          type = lib.types.bool;
          default = false;
        };
        allowedGroups = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ ];
          description = "Attribute names in sebastianrasor.pocket-id.groups allowed to use this client.";
        };
        secretFile = lib.mkOption {
          type = lib.types.nullOr lib.types.path;
          default = null;
        };
      };
    }
  );

  confidentialClients = lib.filterAttrs (_: c: !c.isPublic) cfg.clients;

  unknownGroupMembers = lib.concatMap (
    group: lib.filter (member: !(cfg.users ? ${member})) group.members
  ) (builtins.attrValues cfg.groups);

  unknownClientGroups = lib.concatMap (
    client: lib.filter (groupName: !(cfg.groups ? ${groupName})) client.allowedGroups
  ) (builtins.attrValues cfg.clients);

  invalidClientSecrets = lib.filter (
    client: if client.isPublic then client.secretFile != null else client.secretFile == null
  ) (builtins.attrValues cfg.clients);

  desiredState = {
    users = map (u: {
      inherit (u)
        id
        username
        email
        emailVerified
        firstName
        lastName
        displayName
        isAdmin
        disabled
        ;
    }) (builtins.attrValues cfg.users);
    groups = map (g: {
      inherit (g)
        name
        friendlyName
        notes
        ;
      memberUserIds = map (member: cfg.users.${member}.id) g.members;
    }) (builtins.attrValues cfg.groups);
    clients = map (c: {
      inherit (c)
        id
        name
        notes
        callbackURLs
        logoutCallbackURLs
        launchURL
        pkceEnabled
        requiresReauthentication
        skipConsent
        ;
      auth =
        if c.isPublic then
          { kind = "public"; }
        else
          {
            kind = "confidential";
            secretCredential = "clientSecret-${c.id}";
          };
      access =
        if c.isGroupRestricted then
          {
            mode = "restricted";
            groups = map (groupName: cfg.groups.${groupName}.name) c.allowedGroups;
          }
        else
          { mode = "allUsers"; };
    }) (builtins.attrValues cfg.clients);
  };

  desiredStateFile = jsonFormat.generate "pocket-id-provision.json" desiredState;

  pocketIdInnerCli = pkgs.writeShellScript "pocket-id-cli-inner" ''
    set -euo pipefail
    export ENCRYPTION_KEY
    ENCRYPTION_KEY="$(${config.systemd.package}/bin/systemd-creds cat ENCRYPTION_KEY_FILE)"
    exec ${lib.getExe config.services.pocket-id.package} "$@"
  '';

  pocketIdCli = pkgs.writeShellApplication {
    name = "pocket-id-cli";
    text = ''
      exec ${config.systemd.package}/bin/systemd-run \
        --wait \
        --pipe \
        --quiet \
        --collect \
        --property=User=${config.services.pocket-id.user} \
        --property=Group=${config.services.pocket-id.group} \
        --property=WorkingDirectory=${config.services.pocket-id.dataDir} \
        --property=Environment=APP_URL=https://${cfg.domain} \
        --property=LoadCredential=ENCRYPTION_KEY_FILE:${
          config.sops.secrets."pocket-id/encryptionKey".path
        } \
        ${pocketIdInnerCli} "$@"
    '';
  };
in
{
  options.sebastianrasor.pocket-id = {
    enable = lib.mkEnableOption "Pocket ID";

    domain = lib.mkOption {
      type = lib.types.str;
      default = constants.authDomain;
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 1411;
    };

    backup = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = cfg.enable && config.sebastianrasor.unas.enable;
      };

      unasShare = lib.mkOption {
        type = lib.types.str;
        default = "PocketID";
      };

      mountPath = lib.mkOption {
        type = lib.types.str;
        default = "/media/pocket-id";
      };

      retainDays = lib.mkOption {
        type = lib.types.ints.positive;
        default = 30;
      };
    };

    users = lib.mkOption {
      type = lib.types.attrsOf userSubmodule;
      default = { };
    };

    groups = lib.mkOption {
      type = lib.types.attrsOf groupSubmodule;
      default = { };
    };

    clients = lib.mkOption {
      type = lib.types.attrsOf clientSubmodule;
      default = { };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = unknownGroupMembers == [ ];
        message = "sebastianrasor.pocket-id.groups references unknown user(s): ${lib.concatStringsSep ", " unknownGroupMembers}";
      }
      {
        assertion = unknownClientGroups == [ ];
        message = "sebastianrasor.pocket-id.clients references unknown group(s): ${lib.concatStringsSep ", " unknownClientGroups}";
      }
      {
        assertion = invalidClientSecrets == [ ];
        message = "Confidential Pocket ID clients must set secretFile, and public clients must leave secretFile null: ${
          lib.concatStringsSep ", " (map (c: c.id) invalidClientSecrets)
        }";
      }
    ];

    services.pocket-id = {
      enable = true;
      credentials = {
        ENCRYPTION_KEY = config.sops.secrets."pocket-id/encryptionKey".path;
        STATIC_API_KEY = "/run/pocket-id-apikey/key";
      };
      settings = {
        APP_URL = "https://${cfg.domain}";
        APP_NAME = "Rasor ID";
        HOST = "127.0.0.1";
        PORT = cfg.port;
        TRUST_PROXY = true;
        ANALYTICS_DISABLED = true;
        VERSION_CHECK_DISABLED = true;
        UI_CONFIG_DISABLED = true;
        ALLOW_USER_SIGNUPS = "disabled";
        EMAILS_VERIFIED = true;
        EMAIL_LOGIN_CODES = "disabled";
        EMAIL_LOGIN_CODES_FOR_ADMINS = false;
        AUTO_CREATE_CLIENT_SECRET = false;
        WEBAUTHN_USER_VERIFICATION = "required";
      };
    };

    sops.secrets."pocket-id/encryptionKey" = { };

    environment.systemPackages = [ pocketIdCli ];

    systemd.services = {
      pocket-id-apikey = {
        description = "Generate ephemeral Pocket ID static API key";
        before = [ "pocket-id.service" ];
        wantedBy = [ "pocket-id.service" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          RuntimeDirectory = "pocket-id-apikey";
          RuntimeDirectoryMode = "0700";
          UMask = "0077";
        };
        script = ''
          if [[ ! -s /run/pocket-id-apikey/key ]]; then
            tmp="$(${lib.getExe' pkgs.coreutils "mktemp"} /run/pocket-id-apikey/.key.XXXXXX)"
            printf '%s' "$(${lib.getExe pkgs.openssl} rand -hex 32)" >"$tmp"
            ${lib.getExe' pkgs.coreutils "chmod"} 0400 "$tmp"
            ${lib.getExe' pkgs.coreutils "mv"} -f "$tmp" /run/pocket-id-apikey/key
          fi
        '';
      };

      pocket-id = {
        requires = [ "pocket-id-apikey.service" ];
        after = [ "pocket-id-apikey.service" ];
        unitConfig.RequiresMountsFor = [ config.services.pocket-id.dataDir ];
      };

      pocket-id-provision = {
        description = "Declaratively reconcile Pocket ID users, groups, and OIDC clients";
        requires = [
          "pocket-id.service"
          "pocket-id-apikey.service"
        ];
        after = [
          "pocket-id.service"
          "pocket-id-apikey.service"
        ];
        wantedBy = [ "multi-user.target" ];
        restartTriggers = [
          desiredStateFile
          pkgs.pocket-id-provision
        ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          User = config.services.pocket-id.user;
          Group = config.services.pocket-id.group;
          LoadCredential = [
            "staticApiKey:/run/pocket-id-apikey/key"
          ]
          ++ (lib.mapAttrsToList (_: c: "clientSecret-${c.id}:${c.secretFile}") confidentialClients);
          ExecStart = "${lib.getExe pkgs.pocket-id-provision} --base-url http://127.0.0.1:${toString cfg.port} --config ${desiredStateFile} --state-file ${config.services.pocket-id.dataDir}/provision-state.json";
          NoNewPrivileges = true;
          MemoryDenyWriteExecute = true;
          PrivateTmp = true;
          PrivateDevices = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          ReadWritePaths = [ config.services.pocket-id.dataDir ];
          RestrictAddressFamilies = [
            "AF_INET"
            "AF_INET6"
          ];
          IPAddressDeny = "any";
          IPAddressAllow = "localhost";
          LockPersonality = true;
          RestrictNamespaces = true;
          RestrictSUIDSGID = true;
          UMask = "0077";
        };
      };

      pocket-id-backup = lib.mkIf cfg.backup.enable {
        description = "Back up Pocket ID data to UNAS";
        unitConfig.RequiresMountsFor = [
          cfg.backup.mountPath
          config.services.pocket-id.dataDir
        ];
        serviceConfig = {
          Type = "oneshot";
          User = config.services.pocket-id.user;
          Group = config.services.pocket-id.group;
          SupplementaryGroups = lib.optional config.sebastianrasor.unas.enable "unifi-drive";
          WorkingDirectory = config.services.pocket-id.dataDir;
          LoadCredential = [
            "ENCRYPTION_KEY_FILE:${config.sops.secrets."pocket-id/encryptionKey".path}"
          ];
          Environment = [ "APP_URL=https://${cfg.domain}" ];
          UMask = "0077";
        };
        script = ''
          export ENCRYPTION_KEY
          ENCRYPTION_KEY="$(${config.systemd.package}/bin/systemd-creds cat ENCRYPTION_KEY_FILE)"
          ${lib.getExe config.services.pocket-id.package} export \
            --path "${cfg.backup.mountPath}/pocket-id-$(${lib.getExe' pkgs.coreutils "date"} -u +%Y-%m-%dT%H%M%SZ).zip"
          ${lib.getExe' pkgs.findutils "find"} "${cfg.backup.mountPath}" \
            -maxdepth 1 \
            -type f \
            -name 'pocket-id-*.zip' \
            -mtime +${toString cfg.backup.retainDays} \
            -delete
        '';
      };
    };

    systemd.timers.pocket-id-backup = lib.mkIf cfg.backup.enable {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "daily";
        Persistent = true;
        RandomizedDelaySec = "15m";
      };
    };

    sebastianrasor = {
      unas.mounts = lib.mkIf cfg.backup.enable {
        ${cfg.backup.unasShare} = cfg.backup.mountPath;
      };

      reverse-proxy.proxies.${cfg.domain} = {
        public = true;
        target = "http://127.0.0.1:${toString cfg.port}";
        extraConfig = ''
          proxy_set_header X-API-Key "";
        '';
      };

      persistence.directories = [
        {
          directory = config.services.pocket-id.dataDir;
          inherit (config.services.pocket-id) user group;
          mode = "0750";
        }
      ];

      deploy.rollback.statefulUnits = [
        { unit = "pocket-id.service"; }
        { unit = "pocket-id-provision.service"; }
      ];
    };
  };
}
