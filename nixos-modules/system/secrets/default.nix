{ sops-nix, ... }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.secrets;

  # Trust model: tpmAgeKey is a TPM-sealed handle bound to this host's physical TPM2
  # (unusable off-host). Placing it in /nix/store and keeping sebastian in `tss`
  # (alongside wheel / trusted-users) is intentional for this single-user system.
  hostKeyFile = if cfg.tpmAgeKey != null then builtins.toFile "key.txt" cfg.tpmAgeKey else null;
in
{
  options.sebastianrasor.secrets = {
    enable = lib.mkEnableOption "secrets";

    tpmAgeKey = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
    };
  };

  imports = [ sops-nix.nixosModules.sops ];

  config = lib.mkIf cfg.enable {
    sops = {
      defaultSopsFile = ./secrets.yaml;

      age =
        if cfg.tpmAgeKey != null then
          {
            plugins = with pkgs; [
              age-plugin-tpm
            ];
            sshKeyPaths = lib.mkForce [ ];
            keyFile = "/var/lib/sops-nix/key.txt";
            generateKey = false;
          }
        else
          {
            sshKeyPaths = [ "/etc/ssh/ssh_host_ed25519_key" ];
            keyFile = "/var/lib/sops-nix/key.txt";
            generateKey = true;
          };

      secrets = lib.mkMerge (
        lib.mapAttrsToList (
          username: userCfg:
          lib.mkIf userCfg.enable (
            lib.mapAttrs (_: _: {
              owner = username;
            }) userCfg.sebastianrasor.secrets
          )
        ) config.hjem.users
      );
    };

    system.activationScripts = lib.mkIf (hostKeyFile != null) {
      setupSecrets.deps = [ "install-age-key" ];
      install-age-key =
        let
          escapedHostFile = lib.escapeShellArg hostKeyFile;
          escapedKeyFile = lib.escapeShellArg config.sops.age.keyFile;
        in
        lib.stringAfter [ ] ''
          if [[ ! -f ${escapedKeyFile} ]] || ! ${pkgs.diffutils}/bin/cmp -s ${escapedHostFile} ${escapedKeyFile}; then
            echo installing tpm age key
            key_dir="$(${pkgs.coreutils}/bin/dirname ${escapedKeyFile})"
            ${pkgs.coreutils}/bin/mkdir -p "$key_dir"
            tmp_key="$(${pkgs.coreutils}/bin/mktemp "$key_dir/.key.txt.XXXXXX")"
            if ! (${pkgs.coreutils}/bin/install -m0600 ${escapedHostFile} "$tmp_key" && ${pkgs.coreutils}/bin/mv -f "$tmp_key" ${escapedKeyFile}); then
              ${pkgs.coreutils}/bin/rm -f "$tmp_key"
              exit 1
            fi
          fi
        '';
    };
  };
}
