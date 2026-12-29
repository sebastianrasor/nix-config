{ constants, ... }:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.pam;
in
{
  options.sebastianrasor.pam = {
    enable = lib.mkEnableOption "PAM";

    u2f.enable = lib.mkOption {
      type = lib.types.bool;
      default = config.sebastianrasor.yubikey.enable;
      description = "Whether to enable PAM U2F authentication.";
    };
  };

  config = lib.mkIf cfg.enable {
    security.pam = {
      services = {
        # With unixAuth disabled and root locked, hosts without pam.u2f.enable
        # (e.g. nephele) have no local console login and require out-of-band
        # recovery if remote access (Tailscale/WireGuard) fails.
        login.unixAuth = false;
        sudo.unixAuth = false;
        sudo.rssh = true;
      };

      u2f = lib.mkIf cfg.u2f.enable {
        enable = true;
        settings = {
          origin = "pam://sebastianrasor";
          appid = "pam://sebastianrasor";
          authfile = lib.mkDefault (
            builtins.toFile "u2f_mappings" (
              lib.concatMapStringsSep "\n" (user: lib.concatStringsSep ":" ([ user ] ++ constants.u2fKeys)) [
                "sebastian"
                # more users if needed
              ]
            )
          );
          cue = true;
          pinverification = 1;
        };
      };

      rssh = lib.mkIf config.sebastianrasor.sshd.enable {
        enable = true;
        settings = {
          auth_key_file = "/etc/ssh/authorized_keys.d/$ruser";
          #cue = true;
        };
      };
    };
  };
}
