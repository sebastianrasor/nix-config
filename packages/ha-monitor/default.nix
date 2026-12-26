{
  lib,
  python3Packages,
}:
python3Packages.buildPythonApplication {
  pname = "ha-monitor";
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

  dependencies = [ python3Packages.aiohttp ];

  doCheck = true;

  checkPhase = ''
    runHook preCheck
    python3 -m unittest discover -s tests -v
    runHook postCheck
  '';

  meta = {
    description = "Two-tier event-driven Home Assistant anomaly monitoring daemon";
    mainProgram = "ha-monitor";
    platforms = [ "x86_64-linux" ];
  };
}
