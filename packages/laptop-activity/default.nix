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
      ./src
    ];
  };
  commonArgs = {
    inherit src;
    strictDeps = true;
  };
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
  updateScript = writeShellApplication {
    name = "update-laptop-activity";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/laptop-activity/Cargo.toml"
      if [ ! -f "$manifest" ]; then
        echo "Run from the repository root containing $manifest" >&2
        exit 1
      fi

      cargo update --manifest-path "$manifest"
    '';
  };
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;
    doCheck = false;
    passthru = {
      inherit updateScript;
      checks = {
        clippy = craneLib.cargoClippy (
          commonArgs
          // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
          }
        );
        test = craneLib.cargoTest (
          commonArgs
          // {
            inherit cargoArtifacts;
          }
        );
        fmt = craneLib.cargoFmt { inherit src; };
      };
    };
    meta = {
      mainProgram = (craneLib.crateNameFromCargoToml { inherit src; }).pname;
      platforms = [ "x86_64-linux" ];
    };
  }
)
