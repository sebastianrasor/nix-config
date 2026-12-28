_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.reverse-proxy;
  acmeEnabled = config.sebastianrasor.acme.enable;
  acmeBaseDomain = config.sebastianrasor.acme.baseDomainName;
  localWgIp = lib.head (lib.splitString "/" config.sebastianrasor.wireguard.address);
  localWgIp6 = "[${lib.head (lib.splitString "/" config.sebastianrasor.wireguard.ipv6Address)}]";

  publicDomains = lib.pipe cfg.proxies [
    builtins.attrValues
    (lib.filter (p: p.public))
    (lib.concatMap (p: [ p.domain ] ++ p.aliases))
    lib.unique
  ];
  hasPublicProxies = publicDomains != [ ];

  isWildcardSubdomain =
    domain:
    lib.hasSuffix ".${cfg.baseDomainName}" domain
    && !(lib.hasInfix "." (lib.removeSuffix ".${cfg.baseDomainName}" domain));
  proxyUsesWildcard =
    proxy: !proxy.public && lib.all isWildcardSubdomain ([ proxy.domain ] ++ proxy.aliases);
  hasWildcardProxies = builtins.any proxyUsesWildcard (builtins.attrValues cfg.proxies);
  publicCertDomains = lib.pipe cfg.proxies [
    builtins.attrValues
    (lib.filter (p: !(proxyUsesWildcard p)))
    (lib.concatMap (proxy: [ proxy.domain ] ++ proxy.aliases))
    lib.unique
  ];

  proxySubmodule = lib.types.submodule (
    { name, ... }:
    {
      options = {
        domain = lib.mkOption {
          type = lib.types.str;
          default = if lib.hasInfix "." name then name else "${name}.${cfg.baseDomainName}";
        };

        target = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
        };

        aliases = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ ];
        };

        public = lib.mkEnableOption "exposing this proxy publicly";

        maxBodySize = lib.mkOption {
          type = lib.types.str;
          default = "16m";
        };

        proxyBuffering = lib.mkOption {
          type = lib.types.bool;
          default = true;
        };

        timeout = lib.mkOption {
          type = lib.types.str;
          default = "60s";
        };
      };
    }
  );
in
{
  options.sebastianrasor.reverse-proxy = {
    enable = lib.mkEnableOption "reverse proxy";

    baseDomainName = lib.mkOption {
      type = lib.types.str;
    };

    openFirewall = lib.mkEnableOption "opening firewall ports for the reverse proxy";

    proxies = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.coercedTo lib.types.str (target: { inherit target; }) proxySubmodule
      );
      default = { };
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.sebastianrasor.wireguard.enable;
        message = "sebastianrasor.reverse-proxy requires sebastianrasor.wireguard.enable = true.";
      }
    ];

    services.nginx = {
      enable = true;
      proxyResolveWhileRunning = true;
      recommendedProxySettings = true;
      recommendedTlsSettings = true;
      resolver.addresses = [ "127.0.0.53:53" ];
      virtualHosts = {
        "_" = {
          default = true;
          rejectSSL = true;
          listenAddresses =
            config.services.nginx.defaultListenAddresses
            ++ lib.optionals hasPublicProxies [
              localWgIp
              localWgIp6
            ];
          locations."/".return = "444";
        };
      }
      // lib.mapAttrs' (
        _: proxy:
        lib.nameValuePair proxy.domain {
          forceSSL = lib.mkForce acmeEnabled;
          useACMEHost = lib.mkIf acmeEnabled (
            lib.mkForce (if proxyUsesWildcard proxy then cfg.baseDomainName else acmeBaseDomain)
          );
          serverAliases = proxy.aliases;
          listenAddresses = lib.mkIf proxy.public (
            config.services.nginx.defaultListenAddresses
            ++ [
              localWgIp
              localWgIp6
            ]
          );
          locations = lib.mkIf (proxy.target != null) {
            "/" = {
              proxyPass = lib.mkForce proxy.target;
              proxyWebsockets = lib.mkForce true;
              extraConfig = lib.mkForce ''
                client_max_body_size ${proxy.maxBodySize};
                proxy_buffering ${if proxy.proxyBuffering then "on" else "off"};
                proxy_pass_header Authorization;
                proxy_read_timeout ${proxy.timeout};
                proxy_send_timeout ${proxy.timeout};
                proxy_ssl_server_name on;
                send_timeout ${proxy.timeout};
              '';
            };
          };
        }
      ) cfg.proxies;
    };

    networking.firewall.allowedTCPPorts = lib.mkIf cfg.openFirewall [
      80
      443
    ];

    sebastianrasor = {
      acme = {
        inherit (config.services.nginx) group;
        extraDomainNames = publicCertDomains;
        extraCerts = lib.mkIf hasWildcardProxies {
          ${cfg.baseDomainName}.domain = "*.${cfg.baseDomainName}";
        };
      };

      wireguard = lib.mkIf hasPublicProxies {
        domains = publicDomains;
        forwardPorts = [
          {
            port = 80;
            proto = "tcp";
          }
          {
            port = 443;
            proto = "tcp";
          }
        ];
      };
    };
  };
}
