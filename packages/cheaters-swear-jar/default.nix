{
  lib,
  cargo,
  craneLib,
  rustc,
  writeShellApplication,
}:
let
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources ./.)
      ./src/gifs
      ./src/users
    ];
  };

  cargoArtifacts = craneLib.buildDepsOnly {
    inherit src;
    strictDeps = true;
  };

  packageArgs = {
    inherit src cargoArtifacts;
    strictDeps = true;
  };

  updateScript = writeShellApplication {
    name = "update-cheaters-swear-jar";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/cheaters-swear-jar/Cargo.toml"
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
      description = "Discord swear jar bot with local llama.cpp profanity detection";
      mainProgram = "cheaters-swear-jar";
      platforms = [ "x86_64-linux" ];
    };
  }
)
