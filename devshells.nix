pkgs:
let
  inherit (pkgs) lib;
  hasCustomShell = name: builtins.pathExists ./packages/${name}/shell.nix;
  isCargoPackage = name: builtins.pathExists ./packages/${name}/Cargo.toml;
in
(lib.pipe (import ./packages pkgs) [
  (lib.filterAttrs (name: _: hasCustomShell name || isCargoPackage name))
  (lib.mapAttrs' (
    name: pkg:
    lib.nameValuePair "packages/${name}" (
      if hasCustomShell name then
        import ./packages/${name}/shell.nix { inherit pkgs; }
      else
        pkgs.craneLib.devShell {
          inputsFrom = [ pkg ];
          packages = [ pkgs.rust-analyzer ];
        }
    )
  ))
])
// {
  default = import ./shell.nix { inherit pkgs; };
}
