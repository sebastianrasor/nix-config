_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.harmonia;
  proxyHost =
    if cfg.host == "0.0.0.0" || cfg.host == "::" then
      "127.0.0.1"
    else if lib.hasInfix ":" cfg.host && !(lib.hasPrefix "[" cfg.host) then
      "[${cfg.host}]"
    else
      cfg.host;
in
{
  options.sebastianrasor.harmonia = {
    enable = lib.mkEnableOption "Harmonia binary cache";

    host = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = "IP address on which Harmonia listens.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 5000;
      description = "TCP port on which Harmonia listens.";
    };
  };

  config = lib.mkIf cfg.enable {
    services.harmonia.cache = {
      enable = true;
      settings.bind = "${cfg.host}:${toString cfg.port}";
      signKeyPaths = [ config.sops.secrets."nix/binaryCacheSecretKey".path ];
    };

    sebastianrasor.reverse-proxy.proxies."cache" = {
      target = "http://${proxyHost}:${toString cfg.port}";
      proxyBuffering = false;
      timeout = "600s";
    };

    sops.secrets."nix/binaryCacheSecretKey" = { };
  };
}
