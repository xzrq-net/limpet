{
  description = "Seamless remote shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = {
    self,
    nixpkgs,
  }: let
    forAllSystems = nixpkgs.lib.genAttrs ["x86_64-linux" "aarch64-linux"];
    pkgsFor = system: nixpkgs.legacyPackages.${system};
  in {
    packages = forAllSystems (system: {
      default = (pkgsFor system).callPackage ./nix/package.nix {};
    });

    checks = forAllSystems (system: {
      package = self.packages.${system}.default;
      vm = (pkgsFor system).testers.runNixOSTest (import ./nix/vm-test.nix self);
    });

    homeModules.default = import ./nix/home.nix self;
    nixosModules.default = import ./nix/nixos.nix self;

    devShells = forAllSystems (system: let
      pkgs = pkgsFor system;
    in {
      default = pkgs.mkShell {
        inputsFrom = [self.packages.${system}.default];
        packages = with pkgs; [clippy rustfmt rust-analyzer];
      };
    });
  };
}
