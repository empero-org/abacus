{
  description = "A fast, focused terminal coding agent";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            inherit system;
            pkgs = nixpkgs.legacyPackages.${system};
          }
        );
    in
    {
      overlays.default = final: _prev: {
        abacus = final.callPackage ./package.nix { };
      };

      packages = forAllSystems (
        { pkgs, ... }:
        let
          abacus = pkgs.callPackage ./package.nix { };
        in
        {
          inherit abacus;
          default = abacus;
        }
      );

      devShells = forAllSystems (
        { pkgs, system }:
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.abacus ];
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.rust-analyzer
              pkgs.rustc
              pkgs.rustfmt
            ];
            env = {
              ABACUS_NO_ACTIVITY = "1";
              RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
            };
          };
        }
      );

      checks = forAllSystems (
        { system, ... }:
        {
          abacus = self.packages.${system}.abacus.overrideAttrs (_: {
            doCheck = true;
          });
        }
      );
    };
}
