# Builds slopfarm with `dx bundle`: the native server binary plus the `public/`
# directory holding the WASM dashboard. Returns { package; clippy; tests; fmt;
# dependencies; devShell; }.
{
  pkgs,
  fenix,
  crane,
  src,
}:
let
  inherit (pkgs) lib;
  fenixPkgs = fenix.packages.${pkgs.stdenv.hostPlatform.system};
  # The server links statically against musl, so that it runs on any Linux.
  musl = pkgs.pkgsStatic.stdenv;
  serverTarget = musl.hostPlatform.rust.rustcTarget;
  muslCc = "${musl.cc}/bin/${musl.cc.targetPrefix}cc";
  toolchain = fenixPkgs.combine [
    fenixPkgs.stable.rustc
    fenixPkgs.stable.cargo
    fenixPkgs.stable.clippy
    fenixPkgs.stable.rustfmt
    fenixPkgs.stable.rust-src
    fenixPkgs.targets.wasm32-unknown-unknown.stable.rust-std
    fenixPkgs.targets.${serverTarget}.stable.rust-std
  ];
  craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;

  commonArgs = {
    src = lib.fileset.toSource {
      root = src;
      fileset = lib.fileset.unions [
        (src + "/Cargo.toml")
        (src + "/Cargo.lock")
        (src + "/rustfmt.toml")
        (src + "/crates")
        # The dashboard, whose metric names a test checks.
        (src + "/grafana")
      ];
    };
    pname = "slopfarm";
    version = "0.1.0";
    strictDeps = true;
  };

  cargoArtifacts = craneLib.buildDepsOnly (
    commonArgs
    // {
      cargoExtraArgs = "--workspace --features slopfarm/server";
      doCheck = false;
    }
  );

  package = craneLib.mkCargoDerivation (
    commonArgs
    // {
      inherit cargoArtifacts;
      doInstallCargoArtifacts = false;
      nativeBuildInputs = [
        pkgs.dioxus-cli
        pkgs.binaryen
      ];
      # The C code of the server's crates, and the server itself, link against musl.
      "CC_${lib.replaceStrings [ "-" ] [ "_" ] serverTarget}" = muslCc;
      "CARGO_TARGET_${musl.hostPlatform.rust.cargoEnvVarTarget}_LINKER" = muslCc;
      # dx builds the WASM client and the server, then lays out `server` and `public/`.
      buildPhaseCargoCommand = ''
        export HOME=$TMPDIR DIOXUS_LOG=error
        mkdir bundle
        dx bundle --package slopfarm --release --offline --out-dir "$PWD/bundle" \
          @client --platform web @server --platform server --target ${serverTarget}
      '';
      installPhaseCommand = ''
        mkdir -p $out/bin
        cp -r bundle/public $out/public
        cp bundle/server $out/bin/slopfarm
        # The server looks for public/ next to its executable.
        ln -s ../public $out/bin/public
      '';
      meta = {
        description = "OpenAI-compatible LLM gateway";
        license = lib.licenses.agpl3Plus;
        mainProgram = "slopfarm";
        platforms = lib.platforms.linux;
      };
    }
  );

  clippy = craneLib.cargoClippy (
    commonArgs
    // {
      inherit cargoArtifacts;
      cargoClippyExtraArgs = "--workspace --all-targets --features slopfarm/server -- -D warnings";
    }
  );

  tests = craneLib.cargoTest (
    commonArgs
    // {
      inherit cargoArtifacts;
      cargoTestExtraArgs = "--workspace --features slopfarm/server";
    }
  );

  fmt = craneLib.cargoFmt commonArgs;

  # Dependencies that no code uses. cargo-machete reads the sources and needs no build.
  dependencies = pkgs.runCommand "slopfarm-dependencies" { } ''
    ${lib.getExe pkgs.cargo-machete} ${commonArgs.src}
    touch $out
  '';
in
{
  inherit
    package
    clippy
    tests
    fmt
    dependencies
    ;

  devShell = pkgs.mkShell {
    packages = [
      toolchain
      pkgs.dioxus-cli
      pkgs.binaryen
      pkgs.cargo-machete
    ];
  };
}
