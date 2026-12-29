{
  lib,
  stdenv,
  autoPatchelfHook,
  bashNonInteractive,
  cacert,
  cargo,
  cmake,
  coreutils,
  craneLib,
  esphome,
  esptool,
  fetchFromGitHub,
  fetchurl,
  git,
  glibc,
  libxml2,
  makeWrapper,
  ncurses5,
  ninja,
  platformio,
  platformio-core,
  python3,
  python3Packages,
  runCommand,
  rustc,
  writeShellApplication,
  zlib,
}:
let
  espIdfVersion = "6.1.1";

  espIdf = stdenv.mkDerivation {
    pname = "esp-idf";
    version = espIdfVersion;

    src = fetchurl {
      url = "https://github.com/esphome-libs/esp-idf/releases/download/v${espIdfVersion}/esp-idf-v${espIdfVersion}.tar.xz";
      sha256 = "dd764fe097feeb76f89cbc300d9b6821c18c3514c5b18f84e317e24a5114aac6";
    };

    dontBuild = true;
    dontFixup = true;

    installPhase = ''
      mkdir -p "$out"
      cp -a . "$out/"
      if [ ! -f "$out/version.txt" ]; then
        printf 'v%s\n' "${espIdfVersion}" > "$out/version.txt"
      fi
    '';
  };

  mkIdfTool =
    {
      pname,
      version,
      url,
      sha256,
      isElfToolchain ? true,
    }:
    stdenv.mkDerivation {
      inherit pname version;
      src = fetchurl { inherit url sha256; };

      nativeBuildInputs = lib.optionals isElfToolchain [ autoPatchelfHook ];
      buildInputs = lib.optionals isElfToolchain [
        glibc
        libxml2
        ncurses5
        python3
        stdenv.cc.cc.lib
        zlib
      ];
      autoPatchelfIgnoreMissingDeps = lib.optionals isElfToolchain [
        "libpython3.6.so.1.0"
        "libpython3.7.so.1.0"
        "libpython3.8.so.1.0"
        "libpython3.9.so.1.0"
        "libpython3.10.so.1.0"
        "libpython3.11.so.1.0"
        "libpython3.12.so.1.0"
        "libpython3.13.so.1.0"
      ];

      dontBuild = true;
      dontStrip = true;
      dontFixup = !isElfToolchain;

      unpackPhase = lib.optionalString (!isElfToolchain) ''
        mkdir -p "$out"
        tar -xf "$src" -C "$out"
      '';

      installPhase =
        if isElfToolchain then
          ''
            mkdir -p "$out"
            cp -a . "$out/"
          ''
        else
          ":";
    };

  xtensaEspElf = mkIdfTool {
    pname = "xtensa-esp-elf";
    version = "esp-15.2.0_20251204";
    url = "https://github.com/espressif/crosstool-NG/releases/download/esp-15.2.0_20251204/xtensa-esp-elf-15.2.0_20251204-x86_64-linux-gnu.tar.xz";
    sha256 = "3d50f5cd5f173acfd524e07c1cd69bc99585731a415ca2e5bce879997fe602b8";
  };

  riscv32EspElf = mkIdfTool {
    pname = "riscv32-esp-elf";
    version = "esp-15.2.0_20251204";
    url = "https://github.com/espressif/crosstool-NG/releases/download/esp-15.2.0_20251204/riscv32-esp-elf-15.2.0_20251204-x86_64-linux-gnu.tar.xz";
    sha256 = "ace5aae6afe98f754947be043d40173e2e22ace57754b11a394b7238eefa01cf";
  };

  esp32ulpElf = mkIdfTool {
    pname = "esp32ulp-elf";
    version = "2.38_20240113";
    url = "https://github.com/espressif/binutils-gdb/releases/download/esp32ulp-elf-2.38_20240113/esp32ulp-elf-2.38_20240113-linux-amd64.tar.gz";
    sha256 = "d13a808365b78465fa6591636dfbbb9604d9d15a397c3d9cd22626d54828ac2c";
  };

  espRomElfs = mkIdfTool {
    pname = "esp-rom-elfs";
    version = "20260528";
    url = "https://github.com/espressif/esp-rom-elfs/releases/download/20260528/esp-rom-elfs-20260528.tar.gz";
    sha256 = "caa463d3cbef2430a5a35847c1d9f2f152403b17a802050927ff60c8da54fe46";
    isElfToolchain = false;
  };

  extraPython = import ./python-packages.nix {
    inherit fetchFromGitHub pythonPackages;
  };
  pythonPackages = python3Packages;

  idfPython = python3.withPackages (ps: [
    (ps.toPythonModule esptool)
    extraPython.esp-idf-kconfig
    extraPython.idf-component-manager
    ps.argcomplete
    ps.bitstring
    ps.click
    ps.construct
    ps.cryptography
    ps.esp-idf-size
    ps.intelhex
    ps.packaging
    ps.psutil
    ps.pyelftools
    ps.pyparsing
    ps.pyserial
    ps.pyyaml
    ps.reedsolo
    ps.rich
    ps.rich-click
    ps.ruamel-yaml
    ps.setuptools
  ]);

  idfCatalog = builtins.fromJSON (builtins.readFile ./idf-components.json);

  idfComponentMirror = runCommand "esp-idf-component-mirror" { } (
    ''
      mkdir -p "$out"
    ''
    + lib.concatMapStringsSep "\n" (
      comp:
      let
        indexJson = builtins.toJSON {
          inherit (comp) namespace name;
          versions = map (
            v:
            builtins.removeAttrs v [
              "zipSha256"
              "checksumsSha256"
            ]
            // {
              examples = v.examples or [ ];
            }
          ) comp.versions;
        };
        indexFile = builtins.toFile "${comp.namespace}__${comp.name}.json" indexJson;
      in
      ''
        mkdir -p "$out/components/${comp.namespace}"
        ln -s ${indexFile} "$out/components/${comp.namespace}/${comp.name}.json"
      ''
      + lib.concatMapStringsSep "\n" (
        ver:
        let
          zip = fetchurl {
            url = "${idfCatalog.baseUrl}/${ver.url}";
            sha256 = ver.zipSha256;
          };
          checksums = fetchurl {
            url = "${idfCatalog.baseUrl}/${ver.checksums}";
            sha256 = ver.checksumsSha256;
          };
        in
        ''
          mkdir -p "$out/$(dirname "${ver.url}")"
          ln -s ${zip} "$out/${ver.url}"
          mkdir -p "$out/$(dirname "${ver.checksums}")"
          ln -s ${checksums} "$out/${ver.checksums}"
        ''
      ) comp.versions
    ) idfCatalog.components
  );

  # Workaround for nixpkgs platformio-core 6.2.0 pinning marshmallow 3.26.1,
  # whose pyproject.toml caps flit_core<4 against nixpkgs flit-core 4.2.0.
  # Tracked in WORKAROUNDS.md (esphome-platformio-marshmallow-flit-core).
  python3RelaxedMarshmallow =
    assert platformio-core.version == "6.2.0";
    python3
    // {
      override =
        args:
        python3.override (
          args
          // {
            packageOverrides = lib.composeExtensions (args.packageOverrides or (_: _: { })) (
              _self: super: {
                marshmallow = super.marshmallow.overridePythonAttrs (old: {
                  postPatch = (old.postPatch or "") + ''
                    substituteInPlace pyproject.toml \
                      --replace-fail 'requires = ["flit_core<4"]' 'requires = ["flit_core"]'
                  '';
                });
              }
            );
          }
        );
    };

  platformioCoreFixed = platformio-core.override { python3 = python3RelaxedMarshmallow; };
  platformioFixed = platformio.override { platformio-core = platformioCoreFixed; };

  # Patch ESPHome so generated ESPHOME_BUILD_TIME / ESPHOME_BUILD_TIME_STR honor SOURCE_DATE_EPOCH.
  esphomePinned =
    (esphome.override {
      platformio = platformioFixed;
      platformio-core = platformioCoreFixed;
      python3Packages = python3Packages // {
        python = python3RelaxedMarshmallow;
      };
    }).overrideAttrs
      (old: {
        patches = (old.patches or [ ]) ++ [ ./esphome-source-date-epoch.patch ];
        # Nix sets SOURCE_DATE_EPOCH=315619200 during checks, which our patch intentionally honors.
        preCheck = (old.preCheck or "") + ''
          unset SOURCE_DATE_EPOCH
        '';
      });

  emporiaVueSrc = fetchFromGitHub {
    owner = "emporia-vue-local";
    repo = "esphome";
    rev = "79e2747371b70370b96ef919f7c1e556f461344a";
    hash = "sha256-w1L/dxx3bpi///HORFu1rgNyZPVlg6cjT9gW3FvlcnM=";
  };

  isrgRootsPem = runCommand "isrg-roots.pem" { nativeBuildInputs = [ python3 ]; } ''
    python3 - "${cacert}/etc/ssl/certs/ca-bundle.crt" "$out" <<'EOF'
    import re, sys
    src, dst = sys.argv[1], sys.argv[2]
    text = open(src, encoding="utf-8").read()
    blocks = []
    for label in ("ISRG Root X1", "ISRG Root X2"):
        m = re.search(
            rf"^{re.escape(label)}\s*\n(-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----)",
            text,
            re.DOTALL | re.MULTILINE,
        )
        if not m:
            raise SystemExit(f"Missing CA block for {label}")
        blocks.append(f"# {label}\n{m.group(1)}\n")
    with open(dst, "w", encoding="utf-8") as fh:
        fh.write("\n".join(blocks))
    EOF
  '';

  toolchainId = builtins.hashString "sha256" (
    builtins.concatStringsSep "\n" [
      "${esphomePinned}"
      "${espIdf}"
      "${idfComponentMirror}"
      "${emporiaVueSrc}"
      "${isrgRootsPem}"
      "${xtensaEspElf}"
      "${riscv32EspElf}"
      "${esp32ulpElf}"
      "${espRomElfs}"
      "${idfPython}"
    ]
  );

  toolchainBinPath = lib.makeBinPath [
    idfPython
    xtensaEspElf
    riscv32EspElf
    esp32ulpElf
    cmake
    ninja
    git
    esphomePinned
    coreutils
    bashNonInteractive
  ];

  wrapperEnvArgs = [
    "--set"
    "IDF_PATH"
    "${espIdf}"
    "--set"
    "ESP_ROM_ELF_DIR"
    "${espRomElfs}/"
    "--set"
    "IDF_COMPONENT_LOCAL_STORAGE_URL"
    "file://${idfComponentMirror}"
    "--set"
    "IDF_COMPONENT_CHECK_NEW_VERSION"
    "0"
    "--set"
    "IDF_CCACHE_ENABLE"
    "0"
    "--set"
    "ESPHOME_CA_CERT_PATH"
    "${isrgRootsPem}"
    "--set"
    "ESPHOME_EMPORIA_VUE_COMPONENTS_DIR"
    "${emporiaVueSrc}/esphome/components"
    "--set"
    "ESPHOME_TOOLCHAIN_ID"
    toolchainId
    "--prefix"
    "PATH"
    ":"
    toolchainBinPath
  ];

  esphomeConfigSrc = lib.fileset.toSource {
    root = ../../esphome;
    fileset = ../../esphome;
  };

  deviceNames = [
    "bedroom-2-bluetooth-proxy"
    "closet-1-rack-sensor"
    "garage-door"
    "garage-power-monitor"
  ];

  mkCompileCheck =
    finalPkg: device:
    runCommand "check-esphome-compile-${device}"
      {
        nativeBuildInputs = [
          finalPkg
          coreutils
          python3
        ];
      }
      ''
        cat > secrets.json <<'EOF'
        {
          "api_encryption_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
          "wifi_ssid": "test-ssid",
          "wifi_password": "test-password",
          "thread_tlv": "0e080000000000010000000300000f35060004001fffe00208dead00beef00cafe0708fddead00beef0000051000112233445566778899aabbccddeeff03084f70656e546872656102100102030405060708090a0b0c0d0e0f0c0402a0f7f8"
        }
        EOF
        printf 'ci-dummy-token\n' > token

        esphome-builder \
          --config-dir ${esphomeConfigSrc} \
          --secrets-file ./secrets.json \
          --token-file ./token \
          --base-url https://esphome.lan.example.test:8443 \
          --output-dir "$TMPDIR/out" \
          --work-dir "$TMPDIR/work" \
          --device ${device} \
          --jobs "''${NIX_BUILD_CORES:-1}"

        python3 - "$TMPDIR/out/ci-dummy-token/${device}" <<'EOF'
        import hashlib, json, re, sys
        from pathlib import Path

        d = Path(sys.argv[1])
        fw = d / "firmware.ota.bin"
        manifest = json.loads((d / "manifest.json").read_text(encoding="utf-8"))
        version = (d / "version.txt").read_text(encoding="utf-8").strip()

        assert fw.is_file() and fw.stat().st_size > 0, "firmware.ota.bin missing or empty"
        assert re.fullmatch(r"sha-[0-9a-f]{8}", version), f"bad version: {version}"
        assert manifest["version"] == version
        build = manifest["builds"][0]
        assert build["chipFamily"] in ("ESP32", "ESP32-C6"), f"unexpected chipFamily: {build['chipFamily']}"
        assert build["ota"]["path"] == "firmware.ota.bin"
        actual_md5 = hashlib.md5(fw.read_bytes()).hexdigest()
        assert build["ota"]["md5"] == actual_md5, f"md5 mismatch: {build['ota']['md5']} != {actual_md5}"
        print(f"Verified {d.name}: {version}, {build['chipFamily']}, {fw.stat().st_size} bytes, md5={actual_md5}")
        EOF

        touch "$out"
      '';
  src = craneLib.cleanCargoSource ./.;

  cargoArtifacts = craneLib.buildDepsOnly {
    inherit src;
    strictDeps = true;
  };

  packageArgs = {
    inherit src cargoArtifacts;
    strictDeps = true;
  };

  updateScript = writeShellApplication {
    name = "update-esphome-builder";
    runtimeInputs = [
      cargo
      rustc
    ];
    text = ''
      manifest="packages/esphome-builder/Cargo.toml"
      if [ ! -f "$manifest" ]; then
        echo "Run from the repository root containing $manifest" >&2
        exit 1
      fi

      cargo update --manifest-path "$manifest"
    '';
  };

  finalPackage = craneLib.buildPackage (
    packageArgs
    // {
      pname = "esphome-builder";
      version = "${esphomePinned.version}-idf${espIdfVersion}";

      nativeBuildInputs = [ makeWrapper ];

      postInstall = ''
            wrapProgram "$out/bin/esphome-builder" \
              --set ESPHOME_BIN "$out/bin/esphome" \
              ${lib.escapeShellArgs wrapperEnvArgs}

            # esphome's nixpkgs wrapper prepends bare python3/bin ahead of our PATH; re-prepend
            # idfPython + toolchains right before exec so ESP-IDF CMake resolves idfPython.
            cp "${lib.getExe esphomePinned}" "$out/bin/.esphome-inner"
            chmod 0755 "$out/bin/.esphome-inner"
            substituteInPlace "$out/bin/.esphome-inner" \
              --replace-fail 'exec -a "$0"' 'export PATH=${lib.escapeShellArg toolchainBinPath}:"$PATH"
        exec -a "$0"'

            makeWrapper "$out/bin/.esphome-inner" "$out/bin/esphome" \
              ${lib.escapeShellArgs wrapperEnvArgs}
      '';

      passthru = {
        inherit
          emporiaVueSrc
          espIdf
          esphomePinned
          idfComponentMirror
          idfPython
          isrgRootsPem
          toolchainId
          updateScript
          ;
        checks = {
          clippy = craneLib.cargoClippy (
            packageArgs
            // {
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );
          rustfmt = craneLib.cargoFmt { inherit src; };
        }
        // lib.listToAttrs (
          map (device: {
            name = "compile-${device}";
            value = mkCompileCheck finalPackage device;
          }) deviceNames
        );
      };

      meta = {
        description = "Reproducible offline ESPHome + ESP-IDF firmware builder and OTA manifest publisher";
        mainProgram = "esphome-builder";
        platforms = [ "x86_64-linux" ];
      };
    }
  );
in
finalPackage
