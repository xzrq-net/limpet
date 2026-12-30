# The server: runs limpet's gate for one user.
self: {
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.limpet-gate;
in {
  options.services.limpet-gate = {
    enable = lib.mkEnableOption "limpet's gate, which accepts connections and runs shells";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalMD "this flake's package";
      description = "The limpet package.";
    };
    user = lib.mkOption {
      type = lib.types.str;
      description = "The user whose shells to serve. Gets lingering, so that shells outlive the ssh login.";
    };
    port = lib.mkOption {
      type = lib.types.port;
      default = 4404;
      description = "UDP port to listen on.";
    };
    ticketSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 20 * 60 * 60;
      description = "How long a laptop may connect after authenticating with ssh.";
    };
    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether to open the port in the firewall. Not needed over a VPN whose traffic is let through anyway, such as Tailscale.";
    };
  };

  config = lib.mkIf cfg.enable {
    # ssh runs `limpet enroll` by name.
    environment.systemPackages = [cfg.package pkgs.ghostty.terminfo];
    networking.firewall.allowedUDPPorts = lib.mkIf cfg.openFirewall [cfg.port];
    users.users.${cfg.user}.linger = true;

    systemd.user.services.limpet-gate = {
      description = "limpet gate";
      wantedBy = ["default.target"];
      unitConfig.ConditionUser = cfg.user;
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/limpet gate --listen [::]:${toString cfg.port} --ticket-seconds ${toString cfg.ticketSeconds}";
        Restart = "on-failure";
        # Shells live in this unit and outlive its main process.
        KillMode = "process";
        OOMPolicy = "continue";
        TasksMax = "infinity";
      };
    };
  };
}
