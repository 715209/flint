self:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.flint;
  tomlFormat = pkgs.formats.toml { };
in
{
  options.programs.flint = {
    enable = lib.mkEnableOption "flint, a Spotlight-style application launcher for Wayland";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "flint.packages.\${pkgs.stdenv.hostPlatform.system}.default";
      description = "The flint package to use.";
    };

    settings = lib.mkOption {
      inherit (tomlFormat) type;
      default = { };
      example = lib.literalExpression ''
        {
          theme = "auto";
          accent = "#7fc8ff";
          width = 640;
          max_results = 8;
          animations = true;
          terminal = "alacritty -e";
        }
      '';
      description = ''
        Configuration written to {file}`$XDG_CONFIG_HOME/flint/config.toml`.
        See `config.example.toml` in the flint repository for the options.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];

    xdg.configFile."flint/config.toml" = lib.mkIf (cfg.settings != { }) {
      source = tomlFormat.generate "flint-config.toml" cfg.settings;
    };

    systemd.user.services.flint = {
      Unit = {
        Description = "flint application launcher";
        PartOf = [ "graphical-session.target" ];
        After = [ "graphical-session.target" ];
      };
      Service = {
        ExecStart = "${lib.getExe cfg.package} daemon";
        Restart = "on-failure";
        # Launched apps stay in this unit's cgroup; do not kill them with the daemon.
        KillMode = "process";
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };
  };
}
