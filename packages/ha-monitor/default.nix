{
  cargo,
  craneLib,
  rustc,
  writeShellApplication,
}:
let
  src = craneLib.cleanCargoSource ./.;

  cargoArtifacts = craneLib.buildDepsOnly {
    inherit src;
    strictDeps = true;
  };

  packageArgs = {
    inherit src cargoArtifacts;
    strictDeps = true;
  };

  updateScript = writeShellApplication {
    name = "update-ha-monitor";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/ha-monitor/Cargo.toml"
      if [ ! -f "$manifest" ]; then
        echo "Run from the repository root containing $manifest" >&2
        exit 1
      fi

      cargo update --manifest-path "$manifest"
    '';
  };
in
craneLib.buildPackage (
  packageArgs
  // {
    passthru = {
      inherit updateScript;
      checks = {
        clippy = craneLib.cargoClippy (
          packageArgs
          // {
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
          }
        );
        rustfmt = craneLib.cargoFmt { inherit src; };
      };
    };

    meta = {
      description = "Two-tier event-driven Home Assistant anomaly monitoring daemon";
      mainProgram = "ha-monitor";
      platforms = [ "x86_64-linux" ];
    };
  }
)
