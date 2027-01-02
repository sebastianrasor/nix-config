{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.immich;
in
{
  options.sebastianrasor.immich = {
    enable = lib.mkEnableOption "Immich";
  };

  config = lib.mkIf cfg.enable {
    services = {
      immich = {
        accelerationDevices = null;
        enable = true;

        mediaLocation = "/srv/immich";
        settings = {
          oauth = {
            enabled = true;
            issuerUrl = "https://${constants.authDomain}";
            clientId = "immich";
            clientSecret._secret = config.sops.secrets."oidc/clientSecrets/immich".path;
            scope = "openid email profile";
            signingAlgorithm = "RS256";
            profileSigningAlgorithm = "none";
            tokenEndpointAuthMethod = "client_secret_post";
            endSessionEndpoint = "";
            buttonText = "Login with Pocket ID";
            autoRegister = true;
            autoLaunch = true;
            mobileOverrideEnabled = false;
            mobileRedirectUri = "";
          };
          passwordLogin.enabled = false;
        };
      };

      immich-public-proxy = {
        enable = true;
        port = 3001;
        immichUrl = "http://[::1]:${toString config.services.immich.port}";
      };
    };

    users.users.immich.extraGroups = [
      "video"
      "render"
    ];

    fileSystems = {
      "/srv/immich/backups" = {
        device = "/media/immich/backups";
        fsType = "none";
        options = [
          "bind"
          "_netdev"
          "nofail"
          "noauto"
          "x-systemd.automount"
        ];
        depends = [ "/media/immich" ];
      };
      "/srv/immich/upload" = {
        device = "/media/immich/upload";
        fsType = "none";
        options = [
          "bind"
          "_netdev"
          "nofail"
          "noauto"
          "x-systemd.automount"
        ];
        depends = [ "/media/immich" ];
      };
    };

    sebastianrasor = {
      reverse-proxy.proxies = {
        "immich" = {
          target = "http://[::1]:${toString config.services.immich.port}";
          maxBodySize = "50000m";
          proxyBuffering = false;
          timeout = "600s";
        };
        "immich.${constants.domain}" = {
          public = true;
          target = "http://127.0.0.1:${toString config.services.immich-public-proxy.port}";
          proxyBuffering = false;
          timeout = "600s";
        };
      };

      unas.mounts."Immich" = "/media/immich";

      deploy.rollback.statefulUnits = [
        { unit = "redis-immich.service"; }
        { unit = "immich-machine-learning.service"; }
        {
          unit = "immich-server.service";
          externalMountDeps = [
            "/media/immich"
            "/srv/immich/backups"
            "/srv/immich/upload"
          ];
          soakSecs = 30;
        }
      ];
    };

    sebastianrasor.persistence.directories = [
      "/srv/immich/encoded-video"
      "/srv/immich/library"
      "/srv/immich/profile"
      "/srv/immich/thumbs"
    ];

    sops.secrets."oidc/clientSecrets/immich" = { };

    systemd.services.immich-server = {
      after = [
        "pocket-id.service"
        "nginx.service"
      ];
      unitConfig.RequiresMountsFor = [
        "/srv/immich/backups"
        "/srv/immich/encoded-video"
        "/srv/immich/library"
        "/srv/immich/profile"
        "/srv/immich/thumbs"
        "/srv/immich/upload"
      ];
    };
  };
}
