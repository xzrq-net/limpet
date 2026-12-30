# Seamless remote shell

## User rules (do not change, advice welcome)

-

## Key inter-session context, maintained by agents

- `docs/design.md` is the spec. Settle changes of behaviour there first.
- `src/session.rs` decides what a reconnecting window is sent. It does no IO and
  is tested against a second libghostty terminal; keep it that way.
- Build and test in the dev shell: `nix develop -c cargo test`. Clippy and
  rustfmt stay clean. `nix flake check` adds a two-machine VM test with real
  systemd and ssh.
- link and gate may run different builds. Change `wire::PROTOCOL` whenever a
  message between them changes.
