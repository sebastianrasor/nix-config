{ pythonPackages, fetchFromGitHub }:
with pythonPackages;
{
  esp-idf-kconfig = buildPythonPackage (finalAttrs: {
    pname = "esp-idf-kconfig";
    version = "3.15.0";
    pyproject = true;

    src = fetchFromGitHub {
      owner = "espressif";
      repo = "esp-idf-kconfig";
      tag = "v${finalAttrs.version}";
      hash = "sha256-iotCccBj5oDT/YWApqXOg8/nc76UnAON01POgnkLuQw=";
    };

    build-system = [ setuptools ];

    dependencies = [
      esp-pylib
      pyparsing
      textual
    ]
    ++ esp-pylib.optional-dependencies.cli;

    doCheck = false;

    pythonImportsCheck = [ "esp_idf_kconfig" ];
  });

  idf-component-manager = buildPythonPackage (finalAttrs: {
    pname = "idf-component-manager";
    version = "3.1.3";
    pyproject = true;

    src = fetchFromGitHub {
      owner = "espressif";
      repo = "idf-component-manager";
      tag = "v${finalAttrs.version}";
      hash = "sha256-nFMr8UdoLOrVTfd7W3ZPbVgSbR5hr0oGrLMdwhwSFwg=";
    };

    build-system = [ setuptools ];

    dependencies = [
      esp-pylib
      jsonref
      pathvalidate
      psutil
      pydantic
      pydantic-core
      pydantic-settings
      pyparsing
      requests
      requests-file
      requests-toolbelt
      rich
      rich-click
      ruamel-yaml
      truststore
    ];

    doCheck = false;

    pythonImportsCheck = [
      "idf_component_manager"
      "idf_component_tools"
    ];
  });
}
