{
  cargo,
  craneLib,
  openssl,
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
    nativeCheckInputs = [ openssl ];
  };

  updateScript = writeShellApplication {
    name = "update-github-app-token";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/github-app-token/Cargo.toml"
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
      description = "Mint and cache short-lived GitHub App installation tokens";
      mainProgram = "github-app-token";
      platforms = [ "x86_64-linux" ];
    };
  }
)
