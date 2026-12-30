{
  constants,
  ...
}:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.headscale;
  oidcIssuer = "https://authentik.${constants.domain}/application/o/headscale/";
  carbonProxyDomains = lib.pipe config.sebastianrasor.reverse-proxy.proxies [
    builtins.attrValues
    (lib.concatMap (p: [ p.domain ] ++ p.aliases))
    (lib.filter (lib.hasSuffix ".ts.${constants.domain}"))
    lib.unique
  ];
in
{
  options.sebastianrasor.headscale = {
    enable = lib.mkEnableOption "Headscale";

    proxyAddress = lib.mkOption {
      type = lib.types.str;
      default = "100.64.0.3";
      description = "Tailnet IPv4 address for reverse-proxy extra DNS records.";
    };

    homeAssistantAddress = lib.mkOption {
      type = lib.types.str;
      default = "100.64.0.6";
      description = "Tailnet IPv4 address for the homeassistant extra DNS record.";
    };
  };

  config = lib.mkIf cfg.enable {
    sops.secrets."oidc/clientSecrets/headscale" = lib.mkIf config.sebastianrasor.secrets.enable {
      owner = config.systemd.services.headscale.serviceConfig.User;
    };
    systemd.services.headscale = {
      after = [
        "authentik.service"
        "nginx.service"
      ];
      # Bypass cgo/nss-resolve so Go resolves local /etc/hosts entries (such as
      # authentik.<domain>) directly via files,dns without stalling on
      # systemd-resolved during networkd/tailscaled transitions.
      environment.GODEBUG = "netdns=go";
      preStart = lib.mkIf config.sebastianrasor.secrets.enable ''
        url=${lib.escapeShellArg "${oidcIssuer}.well-known/openid-configuration"}
        resolve=${lib.escapeShellArg "authentik.${constants.domain}:443:127.0.0.1,::1"}
        deadline=$((SECONDS + 15))
        while ((SECONDS < deadline)); do
          if ${lib.getExe pkgs.curl} --silent --fail --connect-timeout 2 --max-time 4 --resolve "$resolve" --output /dev/null "$url"; then
            exit 0
          fi
          ${lib.getExe' pkgs.coreutils "sleep"} 1
        done
        if ! diag=$(${lib.getExe pkgs.curl} --silent --show-error --fail --connect-timeout 2 --max-time 4 --write-out 'http_code=%{http_code} remote_ip=%{remote_ip} ssl_verify=%{ssl_verify_result}' --resolve "$resolve" --output /dev/null "$url" 2>&1); then
          echo "Warning: Headscale OIDC discovery endpoint not ready after 15s ($diag); continuing with only_start_if_oidc_is_available=false: $url" >&2
        fi
      '';
      serviceConfig.TimeoutStartSec = lib.mkIf config.sebastianrasor.secrets.enable "90s";
    };
    services.headscale = {
      enable = true;
      settings = {
        server_url = "https://headscale.${constants.domain}";
        oidc = lib.mkIf config.sebastianrasor.secrets.enable {
          issuer = oidcIssuer;
          client_id = "t5tdQYkn2zReh1DCHhTwMNiZnSIq5nvLMjsT13nQ";
          client_secret_path = config.sops.secrets."oidc/clientSecrets/headscale".path;
          # Existing tailnet nodes authenticate via Noise keys; do not crash the
          # control plane / embedded DERP relay (or trigger a carbon rollback) if
          # Authentik OIDC discovery is transiently unavailable during switch/boot.
          only_start_if_oidc_is_available = false;
        };
        derp.urls = [ ];
        derp.server = {
          enabled = true;
          verify_clients = true;
          # Headscale requires stun_listen_addr when derp.server.enabled is true and
          # uses its port to advertise STUNPort = 3478 on headscale.rasor.us; public
          # UDP/3478 STUN is answered at the edge on nephele by tailscale-stun.
          stun_listen_addr = "127.0.0.1:3478";
          region_id = 999;
          region_code = "headscale";
          region_name = "Headscale Embedded DERP";
        };
        dns = {
          magic_dns = true;
          # https://github.com/juanfont/headscale/blob/3123d5286bbeb1d4958cec3c92d5a0969b201a9b/hscontrol/types/config_test.go#L414
          base_domain = "ts.${constants.domain}";
          override_local_dns = false;
          # eventually I'd like to set these to CNAMES to the magic dns records
          # for the respective nodes on the tailnet. that's not currently
          # possible, though. :(
          extra_records =
            map (name: {
              inherit name;
              type = "A";
              value = cfg.proxyAddress;
            }) carbonProxyDomains
            ++ [
              {
                name = "homeassistant.ts.${constants.domain}";
                type = "A";
                value = cfg.homeAssistantAddress;
              }
            ];
        };
      };
    };

    sebastianrasor = {
      persistence.directories = [
        {
          directory = "/var/lib/headscale";
          inherit (config.services.headscale) user group;
          mode = "0750";
        }
      ];

      reverse-proxy.proxies."headscale.${constants.domain}" = {
        public = true;
        target = "http://127.0.0.1:${toString config.services.headscale.port}";
        proxyBuffering = false;
        timeout = "600s";
      };
    };

    systemd.tmpfiles.rules = [
      "Z /var/lib/headscale 0750 ${config.services.headscale.user} ${config.services.headscale.group} -"
    ];
  };
}
