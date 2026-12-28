_: _final: prev:
let
  inherit (prev) lib;
  # Workaround for nixpkgs llama-cpp-vulkan 1.2.0 missing GGML_VULKAN_SHADERC_SOURCE_DIR,
  # causing CMake FetchContent to fail in the sandbox when downloading Shaderc v2026.4.
  # Revisions match upstream ggml/src/ggml-vulkan/cmake/shaderc/sources.json (inlined to
  # avoid IFD). Drop once nixpkgs passes GGML_VULKAN_SHADERC_SOURCE_DIR itself.
  shadercArchives = lib.mapAttrs (_: prev.fetchurl) {
    shaderc = {
      url = "https://codeload.github.com/google/shaderc/tar.gz/b64fd42c4a2a9d501c47aca5d3571f7673a5e9cc";
      sha256 = "b0f73c2f50df5f24e78fae6d04f1e95131c65ea3ea13fd8998a317a5d632a51f";
    };
    glslang = {
      url = "https://codeload.github.com/KhronosGroup/glslang/tar.gz/e1b562a8bed273a02f30b59b66a5d499793cede5";
      sha256 = "907174a24713c6202c146f164bf81783f1fbc79c8cb821a30f18f159eb980312";
    };
    spirv-tools = {
      url = "https://codeload.github.com/KhronosGroup/SPIRV-Tools/tar.gz/ef96ed763b43b59b33b31b362f09a02b729fa1c9";
      sha256 = "82c62146083fd558735a3171cf97cfc47903ca7d368482e87f94bd44883c0f00";
    };
    spirv-headers = {
      url = "https://codeload.github.com/KhronosGroup/SPIRV-Headers/tar.gz/04fd3caa1e8267e4d95c806cad901181728e1006";
      sha256 = "392f4801409aad9c4f1b77745f179952fd6264e4c8bd0fc1bc45dfa6807bf6d0";
    };
  };
  shadercSources = prev.runCommand "ggml-vulkan-shaderc-sources" { } ''
    unpack() {
      mkdir -p "$2"
      tar -xzf "$1" --strip-components=1 -C "$2"
    }
    unpack ${shadercArchives.shaderc} "$out"
    unpack ${shadercArchives.glslang} "$out/third_party/glslang"
    unpack ${shadercArchives.spirv-tools} "$out/third_party/spirv-tools"
    unpack ${shadercArchives.spirv-headers} "$out/third_party/spirv-headers"
  '';
in
{
  llama-cpp-vulkan = prev.llama-cpp-vulkan.overrideAttrs (old: {
    nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [
      prev.git
      prev.python3
    ];
    cmakeFlags =
      assert !(lib.any (lib.hasInfix "GGML_VULKAN_SHADERC_SOURCE_DIR") (old.cmakeFlags or [ ]));
      (old.cmakeFlags or [ ])
      ++ [
        (lib.cmakeFeature "GGML_VULKAN_SHADERC_SOURCE_DIR" "${shadercSources}")
      ];
  });
}
