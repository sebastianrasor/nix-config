{ constants, ... }:
{ config, lib, ... }:
{
  networking.hostName = "carbon";

  # Match dahlia/sakura's restricted /boot permissions without editing hardware-configuration.nix.
  fileSystems."/boot".options = lib.mkForce [
    "fmask=0077"
    "dmask=0077"
  ];

  sebastianrasor = {
    core.enable = true;

    acme.enable = true;
    actual.enable = true;
    antigravity-sandbox = {
      enable = true;
      autoUpdate.enable = true;
      allowedTargets = [
        {
          address = "100.64.0.6";
          hostNames = [
            "fermium"
            "fermium.ts.${constants.domain}"
            "homeassistant.ts.${constants.domain}"
          ];
          ports = [ 443 ];
          viaTailscale = true;
        }
        {
          address = config.sebastianrasor.antigravity-sandbox.hostAddress;
          hostNames = [
            "deploy-logs.sandbox"
            "hydra.sandbox"
          ];
          ports = [
            config.sebastianrasor.hydra.readOnlyProxy.deployLogsPort
            config.sebastianrasor.hydra.readOnlyProxy.hydraPort
            config.sebastianrasor.llama-cpp.port
          ];
        }
      ];
      githubApp.enable = true;
      observability = {
        deployLogsUrl = "http://deploy-logs.sandbox:${toString config.sebastianrasor.hydra.readOnlyProxy.deployLogsPort}";
        hydraUrl = "http://hydra.sandbox:${toString config.sebastianrasor.hydra.readOnlyProxy.hydraPort}";
      };
      haMonitor = {
        enable = true;
        haBaseUrl = "https://homeassistant.ts.${constants.domain}";
        llamaUrl = "http://${config.sebastianrasor.antigravity-sandbox.hostAddress}:${toString config.sebastianrasor.llama-cpp.port}";
        agyProject = "workspace";
      };
      mem = 8192;
      nix = {
        enable = true;
      };
      stateVolumeSize = 65536;
      vcpu = 4;
    };
    authentik.enable = true;
    cheaters-swear-jar.enable = true;
    deploy = {
      iroh = {
        endpointId = "be5292dfbd30bfa2d2ccee2d4cdc41d32061dec759782d97191237258b02f120";
        serverEndpointId = "5fec9267e05d61a7d08e7cfaaf892a51d5d6a23714828bc92a138e8d5eb5c5d1";
      };
      rollback.confirmTimeoutSeconds = 90;
    };
    esphome.enable = true;
    harmonia.enable = true;
    headscale.enable = true;
    homebox.enable = true;
    hydra = {
      enable = true;
      autoMerge.enable = true;
      githubApp = {
        appId = "6418435";
        installationId = "198127537";
        privateKeyFile = config.sops.secrets."github/apps/merger/privateKey".path;
      };
      readOnlyProxy = {
        enable = true;
        allowedClient = config.sebastianrasor.antigravity-sandbox.guestAddress;
      };
    };
    immich.enable = true;
    intel-arc.enable = true;
    jellyfin.enable = true;
    llama-cpp = {
      enable = true;
      host = config.sebastianrasor.antigravity-sandbox.hostAddress;
    };
    pam.u2f.enable = true;
    paperless.enable = true;
    persistence.enable = true;
    pocket-id = {
      enable = true;
      users.sebastian = {
        id = "8b3c4d9e-5a12-4f6b-9c01-2d3e4f5a6b7c";
        username = "sebastian";
        email = "print@${constants.domain}";
        emailVerified = true;
        firstName = "Sebastian";
        lastName = "Rasor";
        isAdmin = true;
      };
      groups.hydra-admins = {
        friendlyName = "Hydra Admins";
        members = [ "sebastian" ];
      };
      clients = {
        actual = {
          name = "Actual Budget";
          callbackURLs = [ "https://actual.ts.${constants.domain}/openid/callback" ];
          launchURL = "https://actual.ts.${constants.domain}";
          pkceEnabled = true;
          secretFile = config.sops.secrets."oidc/clientSecrets/actual".path;
        };
        headscale = {
          name = "Headscale";
          callbackURLs = [ "https://headscale.${constants.domain}/oidc/callback" ];
          secretFile = config.sops.secrets."oidc/clientSecrets/headscale".path;
        };
        homebox = {
          name = "Homebox";
          callbackURLs = [ "https://homebox.ts.${constants.domain}/api/v1/users/login/oidc/callback" ];
          launchURL = "https://homebox.ts.${constants.domain}";
          pkceEnabled = true;
          secretFile = config.sops.secrets."oidc/clientSecrets/homebox".path;
        };
        hydra = {
          name = "Hydra";
          callbackURLs = [ "https://hydra.ts.${constants.domain}/oidc-callback/pocket-id" ];
          logoutCallbackURLs = [ "https://hydra.ts.${constants.domain}/" ];
          launchURL = "https://hydra.ts.${constants.domain}";
          secretFile = config.sops.secrets."oidc/clientSecrets/hydra".path;
        };
        immich = {
          name = "Immich";
          callbackURLs = [
            "https://immich.ts.${constants.domain}/auth/login"
            "https://immich.ts.${constants.domain}/user-settings"
            "app.immich:///oauth-callback"
          ];
          logoutCallbackURLs = [ "https://immich.ts.${constants.domain}/" ];
          launchURL = "https://immich.ts.${constants.domain}";
          pkceEnabled = true;
          secretFile = config.sops.secrets."oidc/clientSecrets/immich".path;
        };
        paperless = {
          name = "Paperless-ngx";
          callbackURLs = [
            "https://paperless.ts.${constants.domain}/accounts/oidc/pocket-id/login/callback/"
          ];
          logoutCallbackURLs = [ "https://paperless.ts.${constants.domain}/" ];
          launchURL = "https://paperless.ts.${constants.domain}";
          pkceEnabled = true;
          secretFile = config.sops.secrets."oidc/clientSecrets/paperless".path;
        };
        tranquil-pds = {
          name = "Tranquil PDS";
          callbackURLs = [ "https://tranquil.${constants.domain}/oauth/sso/callback" ];
          launchURL = "https://tranquil.${constants.domain}";
          secretFile = config.sops.secrets."oidc/clientSecrets/tranquil-pds".path;
        };
        vaultwarden = {
          name = "Vaultwarden";
          callbackURLs = [ "https://vaultwarden.ts.${constants.domain}/identity/connect/oidc-signin" ];
          launchURL = "https://vaultwarden.ts.${constants.domain}";
          pkceEnabled = true;
          secretFile = config.sops.secrets."oidc/clientSecrets/vaultwarden".path;
        };
      };
    };
    postgresql.enable = true;
    radicale.enable = true;
    reverse-proxy = {
      enable = true;
      baseDomainName = "ts.${constants.domain}";
    };
    secrets.tpmAgeKey = "AGE-PLUGIN-TPM-1QGQQQKQQYVQQKQQZQPEQQQQQZQQPJQQTQQPSQYQQYZFJSNYGX9PTKR0TZXQF4MA58ACCJN07D8Z37HQTANJ7ETCKGK6CUQPQXXCZHV32GNG22UYQVFHNJZW9XXYV0YTL7RSPSV3YCV5JNQAEGNFQQLSQYZHEQLK46XV3XLHY4AV8A5FT3WZZVE59RPCDHGP3H5UG8UGAJ5HTQQQS0W8WPFEAWUPNP7X4GJ9D90ETXH7ET7S7FTP570CP858W3M6RM8K2DS4YSUH5LUZHH4RYUXST8AHJ406M9GDNZDC658VE09JDJ4FGC7UUC9ZSQM838ZY3LGKKDEG6QY3LV6CR99NSD6YGEJH6QQ3QQZE7NA8KG5VWEG8EK3NHP53DV93WK7PYN52YPZHGMHCHV6R3S9UFEV6HW48D";
    sshd.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAGdZ/fyPx7w2GsbE337H0kNst+GWL/gN4piJizkWj/9";
    systemd-networkd.interfacesRequiredForOnline."enp10s0f0np0" = "routable";
    tailscale-golink.enable = true;
    tranquil-pds.enable = true;
    unas = {
      enable = true;
      host = "10.0.0.103";
    };
    vaultwarden.enable = true;
    www-sebastianrasor-com.enable = true;
    wyoming.enable = true;
  };

  imports = [
    ./hardware-configuration.nix
  ];

  system.stateVersion = "25.05";
}
