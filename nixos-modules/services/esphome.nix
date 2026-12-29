{ constants, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.esphome;
  stateDir = "/var/lib/esphome-firmware";
  wwwDir = "${stateDir}/www";
  workDir = "/var/cache/esphome-firmware";
  rejectVhostName = "_esphome_reject_${toString cfg.port}";
  tlsListen = [
    {
      addr = "0.0.0.0";
      inherit (cfg) port;
      ssl = true;
    }
    {
      addr = "[::]";
      inherit (cfg) port;
      ssl = true;
    }
  ];
in
{
  options.sebastianrasor.esphome = {
    enable = lib.mkEnableOption "declarative ESPHome firmware builder and OTA server";

    domain = lib.mkOption {
      type = lib.types.str;
      default = "esphome.lan.${constants.domain}";
      description = "Internal HTTPS hostname serving OTA manifests and binaries.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 8443;
      description = "Dedicated HTTPS port exposed on LAN/IPv6 for ESPHome OTA downloads.";
    };

    allowedSubnets = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [
        "10.0.107.0/24"
        "fd4d:91d0:5158::/48"
        "100.64.0.0/10"
        "fd7a:115c:a1e0::/48"
        "127.0.0.1"
        "::1"
      ];
      description = "Client IP/CIDR allowlist permitted to fetch OTA artifacts.";
    };

    configDir = lib.mkOption {
      type = lib.types.path;
      default = lib.fileset.toSource {
        root = ../../esphome;
        fileset = ../../esphome;
      };
      description = "Path to declarative ESPHome configuration directory.";
    };

    package = lib.mkPackageOption pkgs "esphome-builder" { };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.sebastianrasor.acme.enable;
        message = "sebastianrasor.esphome requires sebastianrasor.acme.enable = true.";
      }
      {
        assertion = config.sebastianrasor.secrets.enable;
        message = "sebastianrasor.esphome requires sebastianrasor.secrets.enable = true.";
      }
    ];

    users = {
      users = {
        esphome-builder = {
          isSystemUser = true;
          group = "esphome-builder";
        };
        nginx.extraGroups = [ "esphome-builder" ];
      };
      groups.esphome-builder = { };
    };

    sops = {
      secrets = {
        "esphome/apiEncryptionKey" = { };
        "esphome/wifiSsid" = { };
        "esphome/wifiPassword" = { };
        "esphome/threadTlv" = { };
        "esphome/firmwareToken" = {
          owner = "esphome-builder";
          group = "esphome-builder";
          mode = "0400";
          restartUnits = [ "esphome-firmware-build.service" ];
        };
      };
      templates."esphome-secrets.json" = {
        owner = "esphome-builder";
        group = "esphome-builder";
        mode = "0400";
        restartUnits = [ "esphome-firmware-build.service" ];
        content = builtins.toJSON {
          api_encryption_key = config.sops.placeholder."esphome/apiEncryptionKey";
          wifi_ssid = config.sops.placeholder."esphome/wifiSsid";
          wifi_password = config.sops.placeholder."esphome/wifiPassword";
          thread_tlv = config.sops.placeholder."esphome/threadTlv";
        };
      };
    };

    sebastianrasor = {
      acme.extraCerts.${cfg.domain} = { };
      persistence.directories = [
        {
          directory = stateDir;
          user = "esphome-builder";
          group = "esphome-builder";
          mode = "0750";
        }
        {
          directory = workDir;
          user = "esphome-builder";
          group = "esphome-builder";
          mode = "0700";
        }
      ];
    };

    systemd.services.esphome-firmware-build = {
      description = "Build declarative ESPHome firmware images";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" ];
      restartTriggers = [
        cfg.configDir
        cfg.package
      ];
      serviceConfig = {
        Type = "exec";
        RemainAfterExit = true;
        User = "esphome-builder";
        Group = "esphome-builder";
        StateDirectory = "esphome-firmware";
        StateDirectoryMode = "0750";
        CacheDirectory = "esphome-firmware";
        CacheDirectoryMode = "0700";
        ExecStart = lib.escapeShellArgs [
          (lib.getExe cfg.package)
          "--config-dir"
          "${cfg.configDir}"
          "--secrets-file"
          config.sops.templates."esphome-secrets.json".path
          "--token-file"
          config.sops.secrets."esphome/firmwareToken".path
          "--base-url"
          "https://${cfg.domain}:${toString cfg.port}"
          "--output-dir"
          wwwDir
          "--work-dir"
          workDir
        ];
        CapabilityBoundingSet = "";
        LockPersonality = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateNetwork = true;
        PrivateTmp = true;
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectSystem = "strict";
        RestrictAddressFamilies = [ "AF_UNIX" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        UMask = "0027";
      };
    };

    services.nginx = {
      enable = true;
      virtualHosts = {
        ${rejectVhostName} = {
          default = true;
          rejectSSL = true;
          listen = tlsListen;
        };
        ${cfg.domain} = {
          onlySSL = true;
          useACMEHost = cfg.domain;
          listen = tlsListen;
          root = wwwDir;
          extraConfig = ''
            gzip off;
            autoindex off;
            add_header Cache-Control "no-store";
            ${lib.concatMapStringsSep "\n" (subnet: "allow ${subnet};") cfg.allowedSubnets}
            deny all;
          '';
          locations."/".tryFiles = "$uri =404";
        };
      };
    };

    networking.firewall.allowedTCPPorts = [ cfg.port ];
  };
}
