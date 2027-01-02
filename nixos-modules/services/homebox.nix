{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.homebox;
in
{
  options.sebastianrasor.homebox = {
    enable = lib.mkEnableOption "Homebox";
  };

  config = lib.mkIf cfg.enable {
    services.homebox = {
      enable = true;
      database.createLocally = true;
      settings = {
        HBOX_OPTIONS_TRUST_PROXY = "true";
        HBOX_OPTIONS_HOSTNAME = "homebox.ts.${constants.domain}";
        HBOX_OPTIONS_ALLOW_LOCAL_LOGIN = "false";
        HBOX_OIDC_ENABLED = "true";
        HBOX_OIDC_ISSUER_URL = "https://${constants.authDomain}";
        HBOX_OIDC_CLIENT_ID = "homebox";
        HBOX_OIDC_SCOPE = "openid profile email";
        HBOX_OIDC_VERIFY_EMAIL = "true";
        HBOX_OIDC_AUTO_REDIRECT = "true";
        HBOX_OIDC_BUTTON_TEXT = "Sign in with Pocket ID";
      };
      secrets.HBOX_OIDC_CLIENT_SECRET = config.sops.secrets."oidc/clientSecrets/homebox".path;
    };

    sops.secrets."oidc/clientSecrets/homebox" = { };

    systemd.services.homebox.after = [
      "pocket-id.service"
      "nginx.service"
    ];

    sebastianrasor = {
      deploy.rollback.statefulUnits = [ { unit = "homebox.service"; } ];

      persistence.directories = [
        {
          directory = "/var/lib/homebox";
          user = "homebox";
          group = "homebox";
          mode = "0750";
        }
      ];

      reverse-proxy.proxies."homebox" = "http://127.0.0.1:7745";
    };
  };
}
