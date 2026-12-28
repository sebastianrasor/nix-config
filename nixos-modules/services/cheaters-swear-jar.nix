_:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.sebastianrasor.cheaters-swear-jar;
in
{
  options.sebastianrasor.cheaters-swear-jar = {
    enable = lib.mkEnableOption "cheaters-swear-jar";
  };

  config = lib.mkIf cfg.enable {
    systemd.services.cheaters-swear-jar = {
      description = "Discord bot";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        CapabilityBoundingSet = "";
        DynamicUser = true;
        Environment = [
          "DISCORD_TOKEN_PATH=%d/discordToken"
          "LAYA_MODEL_DIR=%S/cheaters-swear-jar"
        ];
        ExecStart = "${lib.getExe pkgs.cheaters-swear-jar}";
        LoadCredential = [
          "discordToken:${config.sops.secrets."discord/tokens/cheatersSwearJar".path}"
        ];
        LockPersonality = true;
        # ONNX Runtime requires W+X memory (same as wyoming.nix / llama-cpp.nix).
        MemoryDenyWriteExecute = false;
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
        StateDirectory = "cheaters-swear-jar";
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
