{
  lib,
  git,
  github-app-token,
  natscli,
  openssh,
  python3Packages,
}:
python3Packages.buildPythonApplication {
  pname = "hydra-deploy";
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
    natscli
    openssh
  ];

  makeWrapperArgs = [
    "--prefix"
    "PATH"
    ":"
    (lib.makeBinPath [
      git
      github-app-token
      natscli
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
    description = "Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS";
    mainProgram = "hydra-deploy";
    platforms = [ "x86_64-linux" ];
  };
}
