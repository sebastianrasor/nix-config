{
  pkgs ? import <nixpkgs> { },
}:
pkgs.craneLib.devShell {
  inputsFrom = [
    pkgs.laptop-activity
  ];

  packages = with pkgs; [
    rust-analyzer
  ];
}
