_: _final: prev: {
  # Workaround for nixpkgs cosmic-ext-ctl 1.6.0 unit tests failing under Cargo 1.100+:
  # Cargo's build-dir layout breaks assert_cmd 2.2's Command::cargo_bin("cosmic-ctl")
  # path heuristic in unit tests where CARGO_BIN_EXE_cosmic-ctl is unset. Pass it via
  # `env` (bash forbids hyphens in export names) so all 21 CLI tests still run.
  # Drop once nixpkgs updates or fixes cosmic-ext-ctl.
  cosmic-ext-ctl = prev.cosmic-ext-ctl.overrideAttrs (old: {
    checkPhase =
      assert old.version == "1.6.0";
      ''
        runHook preCheck
        env \
          "RUST_TEST_THREADS=$NIX_BUILD_CORES" \
          "CARGO_BIN_EXE_cosmic-ctl=$PWD/target/${prev.stdenv.hostPlatform.rust.rustcTargetSpec}/release/cosmic-ctl" \
          cargo test -j "$NIX_BUILD_CORES" --profile release --target ${prev.stdenv.hostPlatform.rust.rustcTargetSpec} --offline
        runHook postCheck
      '';
  });
}
