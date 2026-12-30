# The laptop: installs limpet and runs its link service.
self: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.limpet-link;
in {
  options.services.limpet-link = {
    enable = lib.mkEnableOption "limpet's link, which connects this machine's tabs to remote shells";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalMD "this flake's package";
      description = "The limpet package.";
    };
    laptop = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Name that tells this machine from others using the same servers. Defaults to the host name.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [cfg.package];

    systemd.user.services.limpet-link = {
      Unit = {
        Description = "limpet link";
        # Restarting it closes every tab.
        X-SwitchMethod = "keep-old";
      };
      Service = {
        ExecStart = lib.escapeShellArgs (
          ["${cfg.package}/bin/limpet" "link"] ++ lib.optionals (cfg.laptop != null) ["--laptop" cfg.laptop]
        );
        # It asks ssh for host names, and ssh may run commands from the user's configuration.
        Environment = "PATH=${lib.makeBinPath [pkgs.openssh]}:${config.home.profileDirectory}/bin:/run/current-system/sw/bin:/usr/bin:/bin";
        Restart = "on-failure";
      };
      Install.WantedBy = ["default.target"];
    };
  };
}
