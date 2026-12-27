_:
{
  config,
  lib,
  ...
}:
let
  cfg = config.sebastianrasor.wyoming;
in
{
  options.sebastianrasor.wyoming = {
    enable = lib.mkEnableOption "Wyoming local voice services (STT and TTS)";

    host = lib.mkOption {
      type = lib.types.str;
      default = "0.0.0.0";
      description = "IP address on which Wyoming services listen.";
    };

    stt = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Enable Wyoming speech-to-text server.";
      };

      port = lib.mkOption {
        type = lib.types.port;
        default = 10300;
        description = "TCP port for Wyoming speech-to-text.";
      };

      library = lib.mkOption {
        type = lib.types.str;
        default = "sherpa";
        description = "STT backend library passed to services.wyoming.faster-whisper.";
      };

      model = lib.mkOption {
        type = lib.types.str;
        default = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8";
        description = "STT model identifier.";
      };

      language = lib.mkOption {
        type = lib.types.str;
        default = "en";
        description = "Primary recognition language.";
      };

      cpuThreads = lib.mkOption {
        type = lib.types.ints.positive;
        default = 8;
        description = "Number of CPU threads allocated for STT inference.";
      };
    };

    tts = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Enable Wyoming Piper text-to-speech server.";
      };

      port = lib.mkOption {
        type = lib.types.port;
        default = 10200;
        description = "TCP port for Wyoming Piper text-to-speech.";
      };

      voice = lib.mkOption {
        type = lib.types.str;
        default = "en_US-lessac-high";
        description = "Default Piper voice model.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    services.wyoming = {
      faster-whisper.servers.default = lib.mkIf cfg.stt.enable {
        enable = true;
        uri = "tcp://${cfg.host}:${toString cfg.stt.port}";
        device = "cpu";
        sttLibrary = cfg.stt.library;
        model = cfg.stt.model;
        language = cfg.stt.language;
        zeroconf.enable = false;
        extraArgs = [
          "--cpu-threads"
          (toString cfg.stt.cpuThreads)
        ];
      };

      piper.servers.default = lib.mkIf cfg.tts.enable {
        enable = true;
        uri = "tcp://${cfg.host}:${toString cfg.tts.port}";
        voice = cfg.tts.voice;
        zeroconf.enable = false;
      };
    };

    # sherpa-onnx embeds ONNX Runtime which requires W+X memory (same as piper.nix / llama-cpp.nix),
    # and keeping cache dirs under /var/lib avoids writing models to tmpfs root.
    systemd.services.wyoming-faster-whisper-default = lib.mkIf cfg.stt.enable {
      environment = {
        HF_HOME = lib.mkForce "/var/lib/wyoming/faster-whisper/huggingface";
        MODELSCOPE_CACHE = lib.mkForce "/var/lib/wyoming/faster-whisper/modelscope";
      };
      serviceConfig = {
        MemoryDenyWriteExecute = lib.mkForce false;
      };
    };
  };
}
