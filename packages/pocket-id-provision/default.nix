{
  cargo,
  craneLib,
  lib,
  pocket-id,
  rustc,
  unzip,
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
    name = "update-pocket-id-provision";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/pocket-id-provision/Cargo.toml"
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
        live = craneLib.cargoTest (
          packageArgs
          // {
            pnameSuffix = "-live";
            nativeCheckInputs = [
              pocket-id
              unzip
            ];
            POCKET_ID_BIN = lib.getExe pocket-id;
            cargoTestExtraArgs = "--test live_pocket_id -- --ignored";
          }
        );
      };
    };

    meta = {
      description = "Idempotently reconcile Pocket ID users, groups, and OIDC clients via the admin API";
      mainProgram = "pocket-id-provision";
      platforms = [ "x86_64-linux" ];
    };
  }
)
