{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.paperless;
in
{
  options.sebastianrasor.paperless = {
    enable = lib.mkEnableOption "Paperless-ngx";
  };

  config = lib.mkIf cfg.enable {
    services.paperless = {
      enable = true;
      database.createLocally = true;
      domain = "paperless.ts.${constants.domain}";
      environmentFile = config.sops.templates."paperless.env".path;
      settings = {
        PAPERLESS_ENABLE_ALLAUTH = true;
        PAPERLESS_APPS = "allauth.socialaccount.providers.openid_connect";
        PAPERLESS_AUTO_LOGIN = true;
        PAPERLESS_AUTO_CREATE = true;
        PAPERLESS_DISABLE_REGULAR_LOGIN = true;
        PAPERLESS_REDIRECT_LOGIN_TO_SSO = true;
        PAPERLESS_LOGOUT_REDIRECT_URL = "https://${constants.authDomain}/api/oidc/end-session";
      };
    };

    systemd.services.paperless-web.after = [
      "pocket-id.service"
      "nginx.service"
    ];

    sops = {
      secrets."oidc/clientSecrets/paperless" = { };
      templates."paperless.env".content = ''
        PAPERLESS_SOCIALACCOUNT_PROVIDERS=${
          builtins.toJSON {
            "openid_connect" = {
              "APPS" = [
                {
                  "provider_id" = "pocket-id";
                  "name" = "Pocket ID";
                  "client_id" = "paperless";
                  "secret" = config.sops.placeholder."oidc/clientSecrets/paperless";
                  "settings" = {
                    "server_url" = "https://${constants.authDomain}/.well-known/openid-configuration";
                    "claims"."username" = "email";
                    "email_authentication" = true;
                  };
                }
              ];
              "OAUTH_PKCE_ENABLED" = "True";
            };
          }
        }
      '';
    };

    sebastianrasor = {
      deploy.rollback.statefulUnits = [
        { unit = "redis-paperless.service"; }
        { unit = "paperless-scheduler.service"; }
        { unit = "paperless-consumer.service"; }
        { unit = "paperless-task-queue.service"; }
        {
          unit = "paperless-web.service";
          soakSecs = 30;
        }
      ];

      persistence.directories = [
        {
          inherit (config.services.paperless) user;
          directory = config.services.paperless.dataDir;
        }
      ];

      reverse-proxy.proxies."paperless" = {
        target = "http://127.0.0.1:${toString config.services.paperless.port}";
        maxBodySize = "200m";
        timeout = "300s";
      };
    };
  };
}
