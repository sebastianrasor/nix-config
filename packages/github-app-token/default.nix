{
  lib,
  openssl,
  python3Packages,
}:
python3Packages.buildPythonApplication {
  pname = "github-app-token";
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

  nativeBuildInputs = [ openssl ];

  makeWrapperArgs = [
    "--prefix"
    "PATH"
    ":"
    (lib.makeBinPath [ openssl ])
  ];

  doCheck = true;

  checkPhase = ''
    runHook preCheck
    python3 -m unittest discover -s tests -v
    runHook postCheck
  '';

  meta = {
    description = "Mint and cache short-lived GitHub App installation tokens";
    mainProgram = "github-app-token";
    platforms = [ "x86_64-linux" ];
  };
}
