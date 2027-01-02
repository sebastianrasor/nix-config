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

        extraConfig = lib.mkOption {
          type = lib.types.lines;
          default = "";
          description = "Additional nginx directives appended inside location \"/\".";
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

    proxyProtocolPort = lib.mkOption {
      type = lib.types.port;
      default = 4443;
      description = "Loopback-only TLS listen port expecting PROXY protocol v2 from iroh-ingress.";
    };

    proxies = lib.mkOption {
      type = lib.types.attrsOf (
        lib.types.coercedTo lib.types.str (target: { inherit target; }) proxySubmodule
      );
      default = { };
    };
  };

  config = lib.mkIf cfg.enable {
    services.nginx = {
      enable = true;
      proxyResolveWhileRunning = true;
      recommendedProxySettings = true;
      recommendedTlsSettings = true;
      resolver.addresses = [ "127.0.0.53:53" ];
      commonHttpConfig = lib.mkIf hasPublicProxies ''
        set_real_ip_from 127.0.0.1;
        set_real_ip_from ::1;
        real_ip_header proxy_protocol;
      '';
      virtualHosts = {
        "_" = {
          default = true;
          rejectSSL = true;
          listen =
            lib.concatMap (addr: [
              {
                inherit addr;
                port = config.services.nginx.defaultHTTPListenPort;
                ssl = false;
              }
              {
                inherit addr;
                port = config.services.nginx.defaultSSLListenPort;
                ssl = true;
              }
            ]) config.services.nginx.defaultListenAddresses
            ++ lib.optionals hasPublicProxies [
              {
                addr = "127.0.0.1";
                port = cfg.proxyProtocolPort;
                ssl = true;
                proxyProtocol = true;
              }
              {
                addr = "[::1]";
                port = cfg.proxyProtocolPort;
                ssl = true;
                proxyProtocol = true;
              }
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
          listen = lib.mkIf proxy.public (
            lib.concatMap (
              addr:
              [
                {
                  inherit addr;
                  port = config.services.nginx.defaultHTTPListenPort;
                  ssl = false;
                }
              ]
              ++ lib.optional acmeEnabled {
                inherit addr;
                port = config.services.nginx.defaultSSLListenPort;
                ssl = true;
              }
            ) config.services.nginx.defaultListenAddresses
            ++ lib.optionals acmeEnabled [
              {
                addr = "127.0.0.1";
                port = cfg.proxyProtocolPort;
                ssl = true;
                proxyProtocol = true;
              }
              {
                addr = "[::1]";
                port = cfg.proxyProtocolPort;
                ssl = true;
                proxyProtocol = true;
              }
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
                ${lib.optionalString (proxy.extraConfig != "") proxy.extraConfig}
              '';
            };
          };
        }
      ) cfg.proxies;
    };

    networking = {
      firewall.allowedTCPPorts = lib.mkIf cfg.openFirewall [
        80
        443
      ];
      hosts = lib.mkIf hasPublicProxies {
        "127.0.0.1" = publicDomains;
        "::1" = publicDomains;
      };
    };

    sebastianrasor.acme = {
      inherit (config.services.nginx) group;
      extraDomainNames = publicCertDomains;
      extraCerts = lib.mkIf hasWildcardProxies {
        ${cfg.baseDomainName}.domain = "*.${cfg.baseDomainName}";
      };
    };
  };
}
