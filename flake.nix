{
  description = "sa — daemon-first coding agent";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-linux"
        "x86_64-linux"
      ];
      each = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      devShells = each (
        pkgs:
        let
          # btls (wreq's tls) patches ciphers into BoringSSL that no released
          # BoringSSL carries, so the library has to come from the crate's own
          # source at the crate's own version. building it here, once, is the
          # point: btls-sys would otherwise compile it inside its build script
          # on every clean tree, which is the single largest cost in the build.
          btls = pkgs.fetchCrate {
            pname = "btls-sys";
            version = "0.5.6";
            sha256 = "sha256-eaDU/WSen4hqbQ73rAnoMnKlXylMnlJ+zefbsjIXDLA=";
          };

          # static, because btls-sys links `static=crypto` and `static=ssl`.
          boringssl = pkgs.boringssl.overrideAttrs (o: {
            src = "${btls}/deps/boringssl";
            # nixpkgs' patches target the revision it pins, not this one. the crate
            # carries its own set and applies them itself.
            patches = [ ];
            nativeBuildInputs = (o.nativeBuildInputs or [ ]) ++ [ pkgs.git ];
            # git apply, not nix's patch: the hunks carry offsets patch(1)
            # refuses and the crate applies them with git.
            postPatch = (o.postPatch or "") + ''
              for p in boring-pq boringssl boringssl-loongarch boringssl-windows; do
                git apply -v --whitespace=fix ${btls}/patches/$p.patch
              done
            '';
            cmakeFlags = (o.cmakeFlags or [ ]) ++ [ "-DBUILD_SHARED_LIBS=OFF" ];
          });

          # cargo-llvm-cov looks for llvm-cov/llvm-profdata in rustup's
          # llvm-tools-preview component, which nixpkgs' rustc does not carry --
          # every run bails with "failed to find llvm-tools-preview". point both
          # at rustc's own llvm, which is what the profraw format has to agree
          # with. remove once nixpkgs wraps the binary (NixOS/nixpkgs#197478).
          cargo-llvm-cov = pkgs.cargo-llvm-cov.overrideAttrs (o: {
            nativeBuildInputs = (o.nativeBuildInputs or [ ]) ++ [ pkgs.makeWrapper ];
            postFixup = (o.postFixup or "") + ''
              wrapProgram $out/bin/cargo-llvm-cov \
                --set LLVM_COV ${pkgs.rustc.llvm}/bin/llvm-cov \
                --set LLVM_PROFDATA ${pkgs.rustc.llvm}/bin/llvm-profdata
            '';
          });

          # the C dependencies the crates would otherwise compile from their
          # vendored copies. their dev outputs carry the .pc files the build
          # scripts probe for.
          systemLibs = [
            pkgs.aws-lc
            pkgs.oniguruma
            pkgs.sqlite
            pkgs.zstd
          ];
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.ast-grep
              pkgs.cargo
              pkgs.cargo-deny
              pkgs.cargo-insta
              cargo-llvm-cov
              pkgs.cargo-machete
              pkgs.cargo-mutants
              pkgs.cargo-outdated
              pkgs.clang
              pkgs.clippy
              pkgs.cmake
              pkgs.gnupg
              pkgs.llvmPackages.libclang
              pkgs.marksman
              pkgs.pkg-config
              pkgs.python3
              pkgs.rust-code-analysis
              pkgs.rustc
              pkgs.rustfmt
            ] ++ systemLibs;

            # bindgen looks for libclang itself, and clang compiles the C that is
            # left after the libraries below come from nixpkgs.
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            CC = "clang";
            CXX = "clang++";

            # each build script takes an env var over its vendored copy. they are
            # named per crate because that is the only interface any of them
            # offers. the package in ~/.dotfiles sets the identical set, so a
            # `nix develop` build and a `nix build` of the package agree.
            AWS_LC_SYS_USE_SYSTEM = "1";
            LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";
            RUSTONIG_SYSTEM_LIBONIG = "1";
            ZSTD_SYS_USE_PKG_CONFIG = "1";
            BORING_BSSL_ASSUME_PATCHED = "1";
            BORING_BSSL_INCLUDE_PATH = "${boringssl.dev}/include";
            BORING_BSSL_PATH = "${boringssl}/lib";
            PKG_CONFIG_LIBDIR = pkgs.lib.concatStringsSep ":" (
              map (p: "${p}/lib/pkgconfig") [
                pkgs.aws-lc.dev
                pkgs.oniguruma.dev
                pkgs.sqlite.dev
                pkgs.zstd.dev
              ]
            );
          };
        }
      );

      checks = each (pkgs: {
        deps = pkgs.runCommand "sa-check-deps" { nativeBuildInputs = [ pkgs.cargo pkgs.rustc ]; } ''
          cp -r ${self} src
          chmod -R u+w src
          cd src
          # the build sandbox has no network, so the lockfile's crates are fetched ahead of
          # time and cargo is pointed at them instead of the registry.
          mkdir -p .cargo
          cat > .cargo/config.toml <<EOF
          [source.crates-io]
          replace-with = "vendored-sources"

          [source.vendored-sources]
          directory = "${pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; }}"
          EOF
          export CARGO_NET_OFFLINE=true
          # named interpreter, not the script's shebang: /usr/bin/env does not exist in the
          # build sandbox, so an executed script cannot find its bash.
          bash ./ci/check-deps.sh
          touch $out
        '';
      });
    };
}
