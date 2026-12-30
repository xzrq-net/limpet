# What the end-to-end tests cannot cover: the NixOS module, systemd user services, and real ssh between two machines.
self: {pkgs, ...}: let
  limpet = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  key = pkgs.runCommand "key" {nativeBuildInputs = [pkgs.openssh];} ''
    mkdir $out
    ssh-keygen -q -t ed25519 -N "" -f $out/id
  '';
in {
  name = "limpet";

  nodes = {
    server = {
      imports = [self.nixosModules.default];
      services.openssh.enable = true;
      services.limpet-gate = {
        enable = true;
        user = "alice";
        openFirewall = true;
      };
      users.users.alice = {
        isNormalUser = true;
        openssh.authorizedKeys.keyFiles = ["${key}/id.pub"];
      };
    };

    laptop = {
      environment.systemPackages = [limpet pkgs.tmux];
      users.users.alice = {
        isNormalUser = true;
        linger = true;
      };
      systemd.user.services.limpet-link = {
        wantedBy = ["default.target"];
        unitConfig.ConditionUser = "alice";
        path = [pkgs.openssh];
        serviceConfig.ExecStart = "${limpet}/bin/limpet link";
      };
      programs.ssh.extraConfig = ''
        Host box
          HostName server
          IdentityFile ~/.ssh/id
          StrictHostKeyChecking accept-new
      '';
    };
  };

  # tmux stands in for ghostty.
  testScript = ''
    import shlex

    def alice(command):
        # su, unlike a login, does not say where link is.
        return "su - alice -c " + shlex.quote("export XDG_RUNTIME_DIR=/run/user/1000; " + command)

    def on_screen(tab, text):
        laptop.wait_until_succeeds(alice(f"tmux capture-pane -pt {tab} | grep -F '{text}'"), timeout=30)

    def type(tab, text):
        laptop.succeed(alice(f"tmux send-keys -t {tab} '{text}' Enter"))

    def shells(n):
        server.wait_until_succeeds(f"test $(find /run/user/1000/limpet/shells -type s | wc -l) = {n}", timeout=10)

    start_all()
    server.wait_for_unit("sshd.service")
    server.wait_until_succeeds("test -e /run/user/1000/limpet/gate.json")
    laptop.wait_until_succeeds("test -e /run/user/1000/limpet/link.sock")
    laptop.succeed("install -D -o alice -m 600 ${key}/id /home/alice/.ssh/id && chown alice /home/alice/.ssh")

    laptop.succeed(alice("tmux new-session -d -s one 'limpet box; echo tab ended with $?; sleep inf'"))
    on_screen("one", "alice@server")
    type("one", "echo tty=$SSH_TTY from=$SSH_CONNECTION")
    on_screen("one", "tty=/dev/pts/")
    type("one", "echo bus=$DBUS_SESSION_BUS_ADDRESS")
    on_screen("one", "bus=unix:")

    # The ssh login that enrolled is long gone. Without lingering, logind would by now be stopping everything.
    server.wait_until_fails("pgrep -u alice sshd")
    server.succeed("sleep 12")

    type("one", "marker=kept")
    server.succeed("systemctl --user -M alice@ restart limpet-gate")
    type("one", "echo still-$marker")
    on_screen("one", "still-kept")

    # The second tab needs no ssh.
    server.succeed("systemctl stop sshd.service sshd.socket || true")
    laptop.succeed(alice("tmux new-session -d -s two 'limpet box; echo tab ended with $?; sleep inf'"))
    on_screen("two", "alice@server")

    shells(2)
    laptop.succeed(alice("tmux kill-session -t two"))
    shells(1)
  '';
}
