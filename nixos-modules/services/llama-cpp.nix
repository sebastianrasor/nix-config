_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.llama-cpp;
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
      default = "Qwen/Qwen3-8B-GGUF:Q4_K_M";
      description = "Hugging Face repository and quantization tag passed via --hf-repo.";
    };

    ctxSize = lib.mkOption {
      type = lib.types.ints.positive;
      default = 16384;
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
        n-gpu-layers = 99;
        flash-attn = "on";
        jinja = true;
        reasoning-format = "deepseek";
        reasoning-budget = 0;
        cache-ram = 2048;
        parallel = 1;
        temp = 0.2;
        top-k = 20;
        top-p = 0.8;
        no-webui = true;
      }
      // cfg.extraSettings;
    };

    boot.kernel.sysctl."net.ipv4.ip_nonlocal_bind" = lib.mkIf (
      cfg.host != "127.0.0.1" && cfg.host != "0.0.0.0"
    ) (lib.mkDefault true);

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
