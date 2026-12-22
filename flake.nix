{
  description = "music-cat: a music player for the files you own";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: rec {
        music-cat = pkgs.callPackage ./nix/package.nix {
          commit = self.shortRev or self.dirtyShortRev or "";
          sourceDate = self.lastModified or null;
        };
        default = music-cat;
      });

      overlays.default = final: _: {
        music-cat = final.callPackage ./nix/package.nix { };
      };

      nixosModules.default = import ./nix/nixos-module.nix self;
      homeModules.default = import ./nix/hm-module.nix self;
      # The name older home-manager releases look for.
      homeManagerModules = self.homeModules;

      devShells = forAll (pkgs: {
        default = import ./shell.nix { inherit pkgs; };
      });

      checks = forAll (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        nixos-module =
          (nixpkgs.lib.nixosSystem {
            inherit (pkgs.stdenv.hostPlatform) system;
            modules = [
              self.nixosModules.default
              {
                programs.music-cat.enable = true;
                fileSystems."/" = {
                  device = "none";
                  fsType = "tmpfs";
                };
                boot.loader.grub.enable = false;
                system.stateVersion = "26.11";
              }
            ];
          }).config.system.build.etc;
      });

      formatter = forAll (pkgs: pkgs.nixfmt);
    };
}
