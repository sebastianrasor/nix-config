_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.cheaters-swear-jar;
  llamaCfg = config.sebastianrasor.llama-cpp;
  llamaHost =
    if llamaCfg.host == "0.0.0.0" || llamaCfg.host == "::" then
      "127.0.0.1"
    else if lib.hasInfix ":" llamaCfg.host && !(lib.hasPrefix "[" llamaCfg.host) then
      "[${llamaCfg.host}]"
    else
      llamaCfg.host;
in
{
  options.sebastianrasor.cheaters-swear-jar = {
    enable = lib.mkEnableOption "cheaters-swear-jar";

    llamaUrl = lib.mkOption {
      type = lib.types.str;
      default = "http://${llamaHost}:${toString llamaCfg.port}";
      description = "Base URL of the local llama-server instance used for swear classification.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.cheaters-swear-jar = {
      description = "Discord bot";
      after = [ "network-online.target" ] ++ lib.optional llamaCfg.enable "llama-cpp.service";
      wants = [ "network-online.target" ] ++ lib.optional llamaCfg.enable "llama-cpp.service";
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        CapabilityBoundingSet = "";
        DynamicUser = true;
        Environment = [
          "DISCORD_TOKEN_PATH=%d/discordToken"
          "LLAMA_URL=${cfg.llamaUrl}"
        ];
        ExecStart = "${lib.getExe pkgs.cheaters-swear-jar}";
        LoadCredential = [
          "discordToken:${config.sops.secrets."discord/tokens/cheatersSwearJar".path}"
        ];
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        ProtectControlGroups = true;
        ProtectHome = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectSystem = "strict";
        Restart = "on-failure";
        RestartSec = 5;
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
          "~@resources"
        ];
        UMask = "0077";
      };
    };

    sops.secrets = {
      "discord/tokens/cheatersSwearJar" = { };
    };
  };
}
