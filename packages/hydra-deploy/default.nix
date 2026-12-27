{
  cacert,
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
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources ./.)
      ./templates
    ];
  };

  cargoArtifacts = craneLib.buildDepsOnly {
    inherit src;
    strictDeps = true;
  };

  packageArgs = {
    inherit src cargoArtifacts;
    strictDeps = true;
    nativeCheckInputs = [
      cacert
      git
      openssh
    ];
    preCheck = ''
      export HOME="$(mktemp -d)"
      export SSL_CERT_FILE="${cacert}/etc/ssl/certs/ca-bundle.crt"
    '';
  };

  updateScript = writeShellApplication {
    name = "update-hydra-deploy";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/hydra-deploy/Cargo.toml"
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
      wrapProgram "$out/bin/hydra-deploy" \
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
      description = "Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS";
      mainProgram = "hydra-deploy";
      platforms = [ "x86_64-linux" ];
    };
  }
)
