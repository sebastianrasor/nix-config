_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.plymouth;
in
{
  options.sebastianrasor.plymouth = {
    enable = lib.mkEnableOption "Plymouth";
  };

  config = lib.mkIf cfg.enable {
    boot = {
      consoleLogLevel = 0;
      loader.timeout = 0;
      plymouth.enable = true;
      kernelParams = [
        "quiet"
        "boot.shell_on_fail"
        "rd.systemd.show_status=false"
        "rd.udev.log_level=3"
        "udev.log_priority=3"
      ];
    };
  };
}
