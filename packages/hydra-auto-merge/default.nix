{
  cargo,
  craneLib,
  git,
  github-app-token,
  lib,
  makeWrapper,
  openssh,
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
    nativeCheckInputs = [
      git
      openssh
    ];
    preCheck = ''
      export HOME="$(mktemp -d)"
    '';
  };

  updateScript = writeShellApplication {
    name = "update-hydra-auto-merge";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/hydra-auto-merge/Cargo.toml"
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
    nativeBuildInputs = [ makeWrapper ];

    postInstall = ''
      wrapProgram "$out/bin/hydra-auto-merge" \
        --prefix PATH : "${
          lib.makeBinPath [
            git
            github-app-token
            openssh
          ]
        }"
    '';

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
      description = "Auto-fast-forward YubiKey-signed single-commit PRs after Hydra required checks pass";
      mainProgram = "hydra-auto-merge";
      platforms = [ "x86_64-linux" ];
    };
  }
)
