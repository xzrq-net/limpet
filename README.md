# limpet

A remote shell for [ghostty](https://ghostty.org) that feels like a local one.

    ghostty --command="limpet myserver"

Every window, tab and split you open from there is another shell on `myserver`,
in the directory of the one you came from. Close it and the shell is gone. Close
the laptop, change networks or let your credentials expire, and it carries on
where it was.

ssh is used once a day, to authenticate. When that runs out, the tabs ask you to
press Enter, and one renewal brings all of them back.

[docs/design.md](docs/design.md) explains how it works.

## Setup

Linux on both sides, with systemd. The server must be reachable over UDP at the
address ssh connects to, so a host that needs `ProxyJump` will not work.

As a flake input, `limpet` needs a nixpkgs with `libghostty-vt` 1.0 or later if
you override the one it pins.

**Server**, in NixOS:

```nix
{
  imports = [inputs.limpet.nixosModules.default];
  services.limpet-gate = {
    enable = true;
    user = "me"; # will linger, so that shells outlive the ssh login
    # openFirewall = true; # unless laptops connect over Tailscale, which lets them through
  };
}
```

**Laptop**, in home-manager:

```nix
{
  imports = [inputs.limpet.homeModules.default];
  services.limpet-link.enable = true;
}
```

**Shell integration.** ghostty injects this into local shells only. Without it,
ghostty asks for confirmation whenever you close a tab. In the server's zsh
configuration (home-manager's `programs.zsh.initContent`):

```nix
''
  if [[ $TERM == xterm-ghostty ]]; then
    source ${pkgs.ghostty.shell_integration}/zsh/ghostty-integration
  fi
''
```

## Good to know

- **A red bar along the top** means that the host is out of reach. Keep typing if
  you like: it is all delivered on reconnect, unless the ticket expires first.
- **Upgrading.** Restarting `limpet-link` closes every tab, so a configuration
  switch leaves the old one running, and new tabs match it. Restart it when it
  suits you: `systemctl --user restart limpet-link`. `limpet-gate` can restart at
  any time. If tabs say that the host runs a different version, upgrade both
  sides and restart `limpet-link`.
- **Laptops need different host names**, or set `services.limpet-link.laptop`.
  The server ends shells that a laptop no longer has open, and tells laptops
  apart by name.
- **A laptop that never comes back** leaves its shells running until the server
  reboots. They are in `systemctl --user status limpet-gate`.
- **When something will not connect**, `journalctl --user -u limpet-link` says
  why.
