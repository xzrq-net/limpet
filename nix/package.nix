{
  lib,
  rustPlatform,
  pkg-config,
  aws-lc,
  libghostty-vt,
}:
rustPlatform.buildRustPackage {
  pname = "limpet";
  version = (lib.importTOML ../Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../build.rs
      ../src
      ../tests
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
  ];
  buildInputs = [aws-lc libghostty-vt];

  meta = {
    description = "Seamless remote shell for ghostty";
    license = lib.licenses.asl20;
    platforms = lib.platforms.linux;
    mainProgram = "limpet";
  };
}
