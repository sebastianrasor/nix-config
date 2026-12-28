pkgs:
let
  inherit (pkgs) lib;
  packages = lib.pipe (builtins.readDir ./.) [
    (lib.filterAttrs (
      name: type:
      name != "default.nix"
      && (
        (type == "directory" && builtins.pathExists (./. + "/${name}/default.nix"))
        || (type == "regular" && lib.hasSuffix ".nix" name)
      )
    ))
    (lib.mapAttrs' (
      name: _:
      let
        pkgName = lib.removeSuffix ".nix" name;
        path = ./. + "/${name}";
      in
      lib.nameValuePair pkgName (pkgs.${pkgName} or (pkgs.callPackage path { }))
    ))
  ];
in
if pkgs ? stdenv then
  lib.filterAttrs (_: lib.meta.availableOn { inherit (pkgs.stdenv.hostPlatform) system; }) packages
else
  packages
