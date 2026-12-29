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
  pname = "nix-deploy";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      (craneLib.fileset.commonCargoSources ./.)
      ./crates/deploy-server/templates
    ];
  };

  cargoArtifacts = craneLib.buildDepsOnly {
    inherit src pname version;
    strictDeps = true;
  };

  packageArgs = {
    inherit
      src
      pname
      version
      cargoArtifacts
      ;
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

  agent = craneLib.buildPackage (
    packageArgs
    // {
      pname = "deploy-agent";
      cargoExtraArgs = "-p deploy-agent";
      doCheck = false;
      meta = {
        description = "Pull-based NixOS deployment agent over Iroh with Harmonia proxy and auto-rollback";
        mainProgram = "deploy-agent";
        platforms = [ "x86_64-linux" ];
      };
    }
  );

  initrdRecover = craneLib.buildPackage (
    packageArgs
    // {
      pname = "deploy-initrd-recover";
      cargoExtraArgs = "-p deploy-initrd-recover";
      doCheck = false;
      meta = {
        description = "Stage-1 initrd Btrfs state recovery binary";
        mainProgram = "deploy-initrd-recover";
        platforms = [ "x86_64-linux" ];
      };
    }
  );

  updateScript = writeShellApplication {
    name = "update-nix-deploy";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/nix-deploy/Cargo.toml"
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
      wrapProgram "$out/bin/deploy-server" \
        --prefix PATH : "${
          lib.makeBinPath [
            git
            github-app-token
            openssh
          ]
        }"
    '';

    passthru = {
      inherit agent initrdRecover updateScript;
      checks = {
        clippy = craneLib.cargoClippy (
          packageArgs
          // {
            cargoClippyExtraArgs = "--workspace --all-targets -- --deny warnings";
          }
        );
        rustfmt = craneLib.cargoFmt { inherit src pname version; };
      };
    };

    meta = {
      description = "Iroh-based NixOS deployment hub, agent, Harmonia proxy, and operator CLI";
      mainProgram = "deploy";
      platforms = [ "x86_64-linux" ];
    };
  }
)
