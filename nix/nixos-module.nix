# NixOS module: programs.music-cat. Settings are per user, in
# ~/.config/music-cat/config.toml or through the home-manager module.
flake:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.music-cat;
in
{
  options.programs.music-cat = {
    enable = lib.mkEnableOption "music-cat, a music player for the files you own";

    package = lib.mkOption {
      type = lib.types.package;
      default = flake.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "music-cat.packages.\${system}.default";
      description = "The music-cat package.";
    };

    startAtLogin = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Start the daemon, mcatd, when any user logs in.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    systemd.packages = [ cfg.package ];
    systemd.user.services.mcatd.wantedBy = lib.mkIf cfg.startAtLogin [ "default.target" ];
  };
}
