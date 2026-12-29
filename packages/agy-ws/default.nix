{
  craneLib,
  git,
  jujutsu,
  lib,
  makeWrapper,
  sqlite,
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
      jujutsu
      sqlite
    ];
    preCheck = ''
      export HOME="$(mktemp -d)"
    '';
  };
in
craneLib.buildPackage (
  packageArgs
  // {
    nativeBuildInputs = [ makeWrapper ];

    postInstall = ''
      wrapProgram "$out/bin/agy-ws" \
        --prefix PATH : "${
          lib.makeBinPath [
            git
            jujutsu
            sqlite
          ]
        }"
    '';

    passthru.checks = {
      clippy = craneLib.cargoClippy (
        packageArgs
        // {
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        }
      );
      rustfmt = craneLib.cargoFmt { inherit src; };
    };

    meta = {
      description = "Automatic Jujutsu workspace pool and Antigravity lifecycle hooks for concurrent sessions";
      mainProgram = "agy-ws";
      platforms = [ "x86_64-linux" ];
    };
  }
)
