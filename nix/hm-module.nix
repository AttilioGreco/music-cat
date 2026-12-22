# home-manager module: services.music-cat.
flake:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.music-cat;
  toml = pkgs.formats.toml { };
in
{
  options.services.music-cat = {
    enable = lib.mkEnableOption "music-cat, a music player for the files you own";

    package = lib.mkOption {
      type = lib.types.package;
      default = flake.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "music-cat.packages.\${system}.default";
      description = "The music-cat package.";
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      example = lib.literalExpression ''
        {
          music_dir = "~/Music";
          musicbrainz.contact = "https://example.org";
        }
      '';
      description = ''
        Written to {file}`$XDG_CONFIG_HOME/music-cat/config.toml`. Every option is in
        <https://github.com/AttilioGreco/music-cat/blob/main/deploy/config.toml.example>.
        When empty the file is left alone, so you can still edit it by hand.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];

    xdg.configFile."music-cat/config.toml" = lib.mkIf (cfg.settings != { }) {
      source = toml.generate "music-cat-config.toml" cfg.settings;
    };

    systemd.user.services.mcatd = {
      Unit = {
        Description = "music-cat daemon (MPD-compatible music player)";
        After = [
          "network-online.target"
          "sound.target"
        ];
        X-Restart-Triggers = lib.mkIf (cfg.settings != { }) [
          config.xdg.configFile."music-cat/config.toml".source
        ];
      };
      Service = {
        ExecStart = lib.getExe' cfg.package "mcatd";
        Restart = "on-failure";
      };
      Install.WantedBy = [ "default.target" ];
    };
  };
}
