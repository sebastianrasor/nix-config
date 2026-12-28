_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.jujutsu;
  jjSignPr = pkgs.writeShellApplication {
    name = "jj-sign-pr";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.gh
      pkgs.git
      pkgs.gnugrep
      pkgs.jq
      pkgs.jujutsu
      pkgs.openssh
    ];
    text = builtins.readFile ./jj-sign-pr.sh;
  };
in
{
  options.sebastianrasor.jujutsu = {
    enable = lib.mkEnableOption "Jujutsu";
  };

  config = lib.mkIf cfg.enable {
    packages = [
      pkgs.gh
      pkgs.jujutsu
      jjSignPr
    ];

    xdg.config.files."jj/config.toml".source = ./config.toml;
  };
}
