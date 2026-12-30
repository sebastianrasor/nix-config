{
  cargo,
  craneLib,
  rustc,
  writeShellApplication,
}:
let
  src = craneLib.cleanCargoSource ./.;

  commonArgs = {
    inherit src;
    strictDeps = true;
  };

  cargoArtifacts = craneLib.buildDepsOnly commonArgs;

  packageArgs = commonArgs // {
    inherit cargoArtifacts;
  };

  updateScript = writeShellApplication {
    name = "update-iroh-ingress";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/iroh-ingress/Cargo.toml"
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
      description = "Unified SNI-routing edge and origin ingress proxy over Iroh multipath QUIC (BBRv3)";
      mainProgram = "iroh-ingress";
      platforms = [ "x86_64-linux" ];
    };
  }
)
