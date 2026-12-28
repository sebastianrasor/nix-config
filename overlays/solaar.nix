_: _final: prev: {
  # Workaround for nixpkgs python3.14-hid-parser 0.1.0 failing against flit-core 4.2.0
  # (pyproject.toml caps flit_core <4). Override only solaar's python3Packages so
  # logitech-udev-rules (= solaar.udev) also picks it up without rebuilding python3.
  # Drop once nixpkgs fixes hid-parser.
  solaar = prev.solaar.override {
    python3Packages = prev.python3Packages // {
      hid-parser = prev.python3Packages.hid-parser.overridePythonAttrs (old: {
        postPatch = (old.postPatch or "") + ''
          substituteInPlace pyproject.toml \
            --replace-fail 'flit_core >=3.2,<4' 'flit_core >=3.2'
        '';
      });
    };
  };
}
