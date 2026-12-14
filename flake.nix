{
  description = "canora, a small, fast Spotify client";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );

      # zgui pins a nightly; use the same one as rust-toolchain.toml.
      craneLibFor =
        pkgs:
        (crane.mkLib pkgs).overrideToolchain (p: p.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml);
    in
    {
      packages = forAllSystems (pkgs: rec {
        canora = pkgs.callPackage ./nix/package.nix { craneLib = craneLibFor pkgs; };
        default = canora;
      });

      overlays.default = final: prev: {
        canora = final.callPackage ./nix/package.nix {
          craneLib = craneLibFor (final.extend rust-overlay.overlays.default);
        };
      };

      devShells = forAllSystems (pkgs: {
        default = (craneLibFor pkgs).devShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.canora ];
          packages = [ pkgs.sqlx-cli ];
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
            with pkgs;
            [
              wayland
              libxkbcommon
              vulkan-loader
              libGL
              libx11
              libxcursor
              libxi
              libxrandr
            ]
          );
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
