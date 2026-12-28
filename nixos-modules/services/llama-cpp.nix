_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.llama-cpp;
  proxyHost =
    if cfg.host == "0.0.0.0" || cfg.host == "::" then
      "127.0.0.1"
    else if lib.hasInfix ":" cfg.host && !(lib.hasPrefix "[" cfg.host) then
      "[${cfg.host}]"
    else
      cfg.host;
in
{
  options.sebastianrasor.llama-cpp = {
    enable = lib.mkEnableOption "llama.cpp local LLM server";

    host = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = "IP address on which llama-server listens.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 11435;
      description = "TCP port on which llama-server listens.";
    };

    hfRepo = lib.mkOption {
      type = lib.types.str;
      default = "unsloth/gemma-4-26B-A4B-it-GGUF:UD-IQ4_XS";
      description = "Hugging Face repository and quantization tag passed via --hf-repo.";
    };

    ctxSize = lib.mkOption {
      type = lib.types.ints.positive;
      default = 24576;
      description = "Context window size in tokens.";
    };

    extraSettings = lib.mkOption {
      type = lib.types.attrsOf lib.types.anything;
      default = { };
      description = "Extra CLI flags merged into services.llama-cpp.settings.";
    };
  };

  config = lib.mkIf cfg.enable {
    services.llama-cpp = {
      enable = true;
      package = pkgs.llama-cpp-vulkan;
      openFirewall = false;
      settings = {
        inherit (cfg) host port;
        hf-repo = cfg.hfRepo;
        ctx-size = cfg.ctxSize;
        no-mmproj = true;
        fit = "on";
        fit-target = 1536;
        flash-attn = "on";
        jinja = true;
        reasoning = "off";
        reasoning-format = "deepseek";
        cache-type-k = "q8_0";
        cache-type-v = "q8_0";
        cache-ram = 8192;
        no-cache-idle-slots = true;
        parallel = 3;
        temp = 1.0;
        top-k = 64;
        top-p = 0.95;
      }
      // cfg.extraSettings;
    };

    sebastianrasor.reverse-proxy.proxies."llama" = {
      target = "http://${proxyHost}:${toString cfg.port}";
      proxyBuffering = false;
      timeout = "300s";
    };

    boot.kernel.sysctl =
      let
        isIPv6 = lib.hasInfix ":" cfg.host;
      in
      {
        "net.ipv4.ip_nonlocal_bind" = lib.mkIf (
          !isIPv6 && cfg.host != "127.0.0.1" && cfg.host != "0.0.0.0"
        ) (lib.mkDefault true);
        "net.ipv6.ip_nonlocal_bind" = lib.mkIf (isIPv6 && cfg.host != "::1" && cfg.host != "::") (
          lib.mkDefault true
        );
      };

    systemd.services.llama-cpp = {
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        SupplementaryGroups = [
          "render"
          "video"
        ];
        PrivateUsers = lib.mkForce false;
        MemoryDenyWriteExecute = lib.mkForce false;
        Environment = lib.mkForce [ "LLAMA_CACHE=/var/lib/llama-cpp" ];
        RestartSec = lib.mkForce 15;
      };
    };
  };
}
