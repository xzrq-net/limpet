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
- `src/input.rs` decides what becomes of typed input. It does no IO either and is
  tested against a model.
- link and gate may run different builds. Any edit to `src/wire.rs` changes
  `wire::PROTOCOL`, and both machines need the new build before they connect.
- `SEED=N cargo test --test e2e shells_live` tries other random histories. Run
  some after changing how tabs, link or gate come and go.
