{
  description = "Sebastian Rasor's Nix configurations";

  outputs =
    inputs@{
      self,
      nixpkgs,
      ...
    }:
    let
      constants = import ./constants.nix;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      pkgsFor = nixpkgs.lib.genAttrs systems (
        system:
        import nixpkgs {
          inherit system;
          config = constants.nixConfig;
          overlays = builtins.attrValues self.overlays;
        }
      );
      inputsWithConstants = inputs // {
        inherit constants pkgsFor;
      };
      forAllSystems = f: nixpkgs.lib.mapAttrs (_: f) pkgsFor;
    in
    {
      apps = forAllSystems (pkgs: import ./apps.nix pkgs);

      checks = forAllSystems (pkgs: import ./checks.nix { inherit pkgs self; });

      devShells = forAllSystems (pkgs: import ./devshells.nix pkgs);

      formatter = forAllSystems (
        pkgs:
        pkgs.nixfmt-tree.override {
          settings.formatter.nixfmt.excludes = [ "**/hardware-configuration.nix" ];
        }
      );

      hjemConfigurations = import ./hjem-configurations inputsWithConstants;

      hjemModules = import ./hjem-modules inputsWithConstants;

      hydraJobs = import ./hydra-jobs.nix inputsWithConstants;

      nixosConfigurations = import ./nixos-configurations inputsWithConstants;

      nixosModules = import ./nixos-modules inputsWithConstants;

      overlays = import ./overlays inputs;

      packages = forAllSystems (pkgs: import ./packages pkgs);
    };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # TODO(sebastianrasor): Go back to main when this PR is merged
    nixos-hardware.url = "github:NixOS/nixos-hardware/pull/1994/head";
    authentik-nix.url = "github:nix-community/authentik-nix";
    crane.url = "github:ipetkov/crane";
    disko.url = "github:nix-community/disko";
    hjem.url = "github:feel-co/hjem";
    impermanence.url = "github:nix-community/impermanence";
    lanzaboote.url = "github:nix-community/lanzaboote/v1.2.0";
    microvm = {
      url = "github:microvm-nix/microvm.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    sops-nix.url = "github:Mic92/sops-nix";
  };
}
