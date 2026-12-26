_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.intel-arc;
in
{
  options.sebastianrasor.intel-arc = {
    enable = lib.mkEnableOption "Intel Arc GPU";
  };

  config = lib.mkIf cfg.enable {
    environment.sessionVariables = {
      LIBVA_DRIVER_NAME = "iHD";
    };

    hardware = {
      enableAllFirmware = true;
      enableRedistributableFirmware = true;
      graphics = {
        enable = true;
        extraPackages = with pkgs; [
          intel-media-driver # VA-API (iHD) userspace
          vpl-gpu-rt # oneVPL (QSV) runtime
          intel-compute-runtime # OpenCL (NEO) + Level Zero for Arc/Xe
        ];
      };
    };
  };
}
