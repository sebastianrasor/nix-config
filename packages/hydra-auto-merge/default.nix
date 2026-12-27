{
  lib,
  git,
  github-app-token,
  openssh,
  python3Packages,
}:
python3Packages.buildPythonApplication {
  pname = "hydra-auto-merge";
  version = "0.1.0";
  pyproject = true;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./pyproject.toml
      ./src
      ./tests
    ];
  };

  build-system = [ python3Packages.setuptools ];

  nativeBuildInputs = [
    git
    openssh
  ];

  makeWrapperArgs = [
    "--prefix"
    "PATH"
    ":"
    (lib.makeBinPath [
      git
      github-app-token
      openssh
    ])
  ];

  doCheck = true;

  checkPhase = ''
    runHook preCheck
    python3 -m unittest discover -s tests -v
    runHook postCheck
  '';

  meta = {
    description = "Auto-fast-forward YubiKey-signed single-commit PRs after Hydra required checks pass";
    mainProgram = "hydra-auto-merge";
    platforms = [ "x86_64-linux" ];
  };
}
