{
  description = "slopfarm — an OpenAI-compatible LLM gateway (Rust, Dioxus fullstack)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
      crane,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      slopfarmFor =
        pkgs:
        import ./nix/package.nix {
          inherit pkgs fenix crane;
          src = ./.;
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        slopfarm = (slopfarmFor pkgs).package;
        default = slopfarm;
      });

      devShells = forAllSystems (pkgs: {
        default = (slopfarmFor pkgs).devShell;
      });

      checks = forAllSystems (pkgs: {
        inherit (slopfarmFor pkgs)
          clippy
          tests
          fmt
          dependencies
          ;
        vm = pkgs.testers.runNixOSTest (import ./nix/vm-test.nix self);
      });

      nixosModules.default = import ./nix/module.nix self;

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
