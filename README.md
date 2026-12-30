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

This is a young personal project. The server side listens on the network and
hands out shells, and its security has not been audited. The transport is QUIC
with TLS 1.3, and only keys enrolled over ssh are let in.

## Setup

Linux on both sides, with systemd. The server must be reachable over UDP at the
address ssh connects to, so a host that needs `ProxyJump` will not work. Tested
with ghostty 1.4.

There are modules for NixOS and home-manager. Elsewhere, [nix/nixos.nix](nix/nixos.nix)
and [nix/home.nix](nix/home.nix) show the two user services to write. The server
also needs lingering enabled, ghostty's terminfo, and `limpet` on the `PATH` of
ssh commands.

```nix
inputs.limpet.url = "github:xzrq-net/limpet";
```

If you make it follow your own nixpkgs, that needs `libghostty-vt` 1.0 or later.
1.1 fixes a bug that lets hostile output end the shell it is printed in.

**Server**, in NixOS:

```nix
{
  imports = [inputs.limpet.nixosModules.default];
  services.limpet-gate = {
    enable = true;
    user = "me"; # will linger, so that shells outlive the ssh login
    openFirewall = true; # UDP 4404; not needed if laptops connect over Tailscale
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
ghostty asks for confirmation whenever you close a tab. For zsh, in the server's
home-manager configuration (`programs.zsh.initContent`):

```nix
''
  if [[ $TERM == xterm-ghostty ]]; then
    source ${pkgs.ghostty.shell_integration}/zsh/ghostty-integration
  fi
''
```

The same package has scripts for bash and fish.

## Good to know

- **A red bar along the top** means that the host is out of reach. Keep typing if
  you like: it is all delivered on reconnect, unless the ticket expires first.
- **Upgrading.** Restarting `limpet-link` closes every tab, so a configuration
  switch leaves the old one running, and new tabs match it. Restart it when it
  suits you: `systemctl --user restart limpet-link`. `limpet-gate` can restart at
  any time. If tabs say that the host runs a different version, upgrade both
  sides and restart `limpet-link`.
- **Taking access away.** A laptop can connect for up to 20 hours after its last
  ssh login, even if you remove its key from `authorized_keys`. To end that
  within a minute, also delete its file in `$XDG_RUNTIME_DIR/limpet/tickets` on
  the server. What it left running stays.
- **Laptops need different host names**, or set `services.limpet-link.laptop`.
  The server ends shells that a laptop no longer has open, and tells laptops
  apart by name, of at most 40 characters.
- **A laptop that never comes back** leaves its shells running until the server
  reboots. They are in `systemctl --user status limpet-gate`.
- **When something will not connect**, look at `journalctl --user -u limpet-link`
  on the laptop. If ssh worked and the tab still says "Connecting", a firewall is
  probably dropping UDP.
