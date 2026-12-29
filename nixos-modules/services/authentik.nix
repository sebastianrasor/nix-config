{ authentik-nix, constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.authentik;
in
{
  options.sebastianrasor.authentik = {
    enable = lib.mkEnableOption "authentik";
  };

  imports = [
    authentik-nix.nixosModules.default
  ];

  config = lib.mkIf cfg.enable {
    services.authentik = {
      enable = true;
      environmentFile = config.sops.templates."authentik.env".path;
      nginx = {
        enable = true;
        host = "authentik.${constants.domain}";
      };
      settings = {
        disable_startup_analytics = true;
        avatars = "initials";
        web.base_url = "https://authentik.${constants.domain}";
      };
    };

    sebastianrasor = {
      deploy.rollback.statefulUnits = [
        { unit = "authentik-migrate.service"; }
        {
          unit = "authentik.service";
          soakSecs = 30;
        }
        {
          unit = "authentik-worker.service";
          soakSecs = 30;
        }
      ];

      reverse-proxy.proxies."authentik.${constants.domain}" = {
        public = true;
      };
    };

    sops = {
      secrets."authentik/secretKey" = { };
      templates."authentik.env".content = ''
        AUTHENTIK_SECRET_KEY=${config.sops.placeholder."authentik/secretKey"}
      '';
    };
  };
}
