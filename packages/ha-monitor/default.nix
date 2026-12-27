{
  cacert,
  cargo,
  craneLib,
  pkg-config,
  rustc,
  sqlite,
  writeShellApplication,
}:
let
  src = craneLib.cleanCargoSource ./.;

  commonArgs = {
    inherit src;
    strictDeps = true;
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ sqlite ];
  };

  cargoArtifacts = craneLib.buildDepsOnly commonArgs;

  packageArgs = commonArgs // {
    inherit cargoArtifacts;
    nativeCheckInputs = [ cacert ];
    preCheck = ''
      export SSL_CERT_FILE="${cacert}/etc/ssl/certs/ca-bundle.crt"
    '';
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
