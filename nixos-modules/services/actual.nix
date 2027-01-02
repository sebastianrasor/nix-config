{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.actual;
in
{
  options.sebastianrasor.actual = {
    enable = lib.mkEnableOption "Actual Budget";
  };

  config = lib.mkIf cfg.enable {
    services.actual = {
      enable = true;
      settings = {
        hostname = "127.0.0.1";
        loginMethod = "openid";
        allowedLoginMethods = [ "openid" ];
        enforceOpenId = true;
        openId = {
          discoveryURL = "https://${constants.authDomain}";
          client_id = "actual";
          server_hostname = "https://actual.ts.${constants.domain}";
          authMethod = "openid";
        };
        port = 5006;
      };
    };

    sops.secrets."oidc/clientSecrets/actual" = { };

    systemd.services.actual = {
      after = [
        "pocket-id.service"
        "nginx.service"
      ];
      environment.ACTUAL_OPENID_CLIENT_SECRET_FILE = "%d/oidc-client-secret";
      serviceConfig.LoadCredential = [
        "oidc-client-secret:${config.sops.secrets."oidc/clientSecrets/actual".path}"
      ];
    };

    sebastianrasor = {
      deploy.rollback.statefulUnits = [ { unit = "actual.service"; } ];
      reverse-proxy.proxies."actual" =
        "http://127.0.0.1:${toString config.services.actual.settings.port}";
    };

    # I really can't be bothered to try to figure out the best way to persist
    # the individual StateDirectory of a service with DynamicUser enabled.
    # Just going to add /var/lib/private as a persisted directory in core.
    #sebastianrasor.persistence.directories = [config.services.actual.settings.dataDir];

    #sebastianrasor.unas.mounts."Actual" = "/media/actual";
  };
}
