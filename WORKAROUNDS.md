# Upstream Workarounds

Every temporary upstream workaround (overlay, `postPatch`, test override, etc.) applied in `nix-config` **must** be recorded here in the same commit, with a loud failure guard (`assert` or `--replace-fail`) where practical.

During `nix-config` updates (both autonomous scheduled runs and interactive updates), every entry under `## Active Workarounds` **must** be proactively tested against the updated inputs and removed—along with its workaround code—once resolved upstream.

## Entry Template

```markdown
### <short-id>: <brief title>
- **Added:** YYYY-MM-DD (PR #<num>)
- **Files:** `path/to/file.nix`
- **Upstream:** <package/input> <version> — <root cause / upstream link>
- **Detection / Guard:** <assert / --replace-fail / manual probe>
- **How to verify fixed:** <exact command or removal test>
- **Removal:** <exact files/hunks to delete or revert>
```

## Active Workarounds

### cosmic-ext-ctl-cargo-bin-exe: Pass `CARGO_BIN_EXE_cosmic-ctl` in `checkPhase`
- **Added:** 2026-12-28 (PR #258)
- **Files:** `overlays/cosmic-ext-ctl.nix`
- **Upstream:** `nixpkgs` `cosmic-ext-ctl` 1.6.0 — Cargo 1.100+ build-dir layout breaks `assert_cmd` 2.2's `Command::cargo_bin("cosmic-ctl")` path heuristic in unit tests where `CARGO_BIN_EXE_cosmic-ctl` is unset.
- **Detection / Guard:** `assert old.version == "1.6.0";` in `overlays/cosmic-ext-ctl.nix`.
- **How to verify fixed:** Temporarily remove `overlays/cosmic-ext-ctl.nix` and run `nix build --no-link --option allow-import-from-derivation false .#nixosConfigurations.sakura.pkgs.cosmic-ext-ctl` (or check whether the version assertion fails after `nix flake update`).
- **Removal:** Delete `overlays/cosmic-ext-ctl.nix`.

### llama-cpp-vulkan-shaderc-sources: Provide `GGML_VULKAN_SHADERC_SOURCE_DIR`
- **Added:** 2026-12-28 (PR #258)
- **Files:** `overlays/llama-cpp-vulkan.nix`
- **Upstream:** `nixpkgs` `llama-cpp-vulkan` 1.2.0 — missing `GGML_VULKAN_SHADERC_SOURCE_DIR`, causing CMake `FetchContent` to attempt downloading Shaderc v2026.4 inside the Nix build sandbox.
- **Detection / Guard:** `assert !(lib.any (lib.hasInfix "GGML_VULKAN_SHADERC_SOURCE_DIR") (old.cmakeFlags or [ ]));` in `overlays/llama-cpp-vulkan.nix`.
- **How to verify fixed:** Temporarily remove `overlays/llama-cpp-vulkan.nix` and run `nix build --no-link --option allow-import-from-derivation false .#nixosConfigurations.carbon.pkgs.llama-cpp-vulkan` (or check whether the `cmakeFlags` assertion fails after `nix flake update`).
- **Removal:** Delete `overlays/llama-cpp-vulkan.nix`.

### solaar-hid-parser-flit-core: Relax `flit_core` upper bound in `hid-parser`
- **Added:** 2026-12-28 (PR #258)
- **Files:** `overlays/solaar.nix`
- **Upstream:** `nixpkgs` `python3.14-hid-parser` 0.1.0 — `pyproject.toml` caps `flit_core <4`, failing against `flit-core` 4.2.0.
- **Detection / Guard:** `substituteInPlace pyproject.toml --replace-fail 'flit_core >=3.2,<4' 'flit_core >=3.2'` in `overlays/solaar.nix`.
- **How to verify fixed:** Temporarily remove `overlays/solaar.nix` and run `nix build --no-link --option allow-import-from-derivation false .#nixosConfigurations.sakura.pkgs.solaar` (or check whether `--replace-fail` fails after `nix flake update`).
- **Removal:** Delete `overlays/solaar.nix`.
