{
  description = "Fast Spotlight-style application launcher for Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        flint = pkgs.callPackage ./nix/package.nix { };
        default = flint;
      });

      apps = forAllSystems (pkgs: rec {
        flint = {
          type = "app";
          program = lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.flint;
          meta.description = "Run the flint launcher";
        };
        default = flint;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.flint ];
          packages = with pkgs; [
            rust-analyzer
            clippy
            rustfmt
          ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          LD_LIBRARY_PATH = lib.makeLibraryPath (
            self.packages.${pkgs.stdenv.hostPlatform.system}.flint.runtimeLibs
          );
        };
      });

      overlays.default = final: _prev: {
        flint = final.callPackage ./nix/package.nix { };
      };

      homeManagerModules = rec {
        flint = import ./nix/hm-module.nix self;
        default = flint;
      };

      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);

      checks = forAllSystems (pkgs: {
        inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) flint;
      });
    };
}
