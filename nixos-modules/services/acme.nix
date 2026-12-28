{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.acme;
in
{
  options.sebastianrasor.acme = {
    enable = lib.mkEnableOption "ACME";

    baseDomainName = lib.mkOption {
      type = lib.types.str;
      default = "${config.networking.hostName}.${constants.domain}";
    };

    extraDomainNames = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
    };

    extraCerts = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.submodule {
          options = {
            domain = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
            };

            extraDomainNames = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
            };
          };
        }
      );
      default = { };
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "acme";
    };
  };

  config = lib.mkIf cfg.enable {
    security.acme = {
      acceptTerms = true;
      defaults = {
        dnsProvider = "cloudflare";
        dnsResolver = "1.1.1.1:53";
        email = "general@${constants.domain}";
        environmentFile = config.sops.templates."acme.env".path;
      };
      certs = {
        ${cfg.baseDomainName} = {
          inherit (cfg) extraDomainNames group;
        };
      }
      // lib.mapAttrs (
        _: cert:
        {
          inherit (cfg) group;
          inherit (cert) extraDomainNames;
        }
        // lib.optionalAttrs (cert.domain != null) {
          inherit (cert) domain;
        }
      ) cfg.extraCerts;
    };

    sebastianrasor.persistence.directories = [ "/var/lib/acme" ];

    sops = {
      secrets."cloudflare/dnsApiToken" = { };
      templates."acme.env".content = ''
        CF_DNS_API_TOKEN=${config.sops.placeholder."cloudflare/dnsApiToken"}
      '';
    };
  };
}
