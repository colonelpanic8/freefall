{
  description = "Unofficial Linux, Windows, and Android WebRTC client for OpenAI Skydive";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    self,
    nixpkgs,
    fenix,
    flake-utils,
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        toolchain = fenix.packages.${system}.stable.withComponents ["cargo" "clippy" "rustc" "rustfmt"];
        rustPlatform = pkgs.makeRustPlatform {
          cargo = toolchain;
          rustc = toolchain;
        };
        manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
        runtimeTools = with pkgs; [grim wtype fuzzel pulseaudio espeak-ng];
        buildDeps = with pkgs; [libopus pipewire libxcb libglvnd libgbm libdrm];
        uiLibs = with pkgs; [
          libGL
          libxkbcommon
          wayland
          libx11
          libxcb
          libxcursor
          libxi
          libxrandr
        ];
        freefall = rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./contrib
              ./packaging/freefall.desktop
              ./packaging/freefall.png
              ./packaging/freefall.svg
              ./packaging/io.github.colonelpanic8.freefall.appdata.xml
              ./src
              ./examples
              ./tests/input.rs
              ./tests/x11_private.rs
              ./vendor/winit
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.nasm
            pkgs.pkg-config
            pkgs.makeBinaryWrapper
            pkgs.rustPlatform.bindgenHook
          ];
          buildInputs = buildDeps ++ uiLibs;
          FONTCONFIG_FILE = pkgs.makeFontsConf {fontDirectories = [pkgs.dejavu_fonts];};
          preCheck = ''
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath [pkgs.wayland]}"
          '';
          postInstall = ''
            install -Dm644 packaging/freefall.desktop "$out/share/applications/freefall.desktop"
            install -Dm644 packaging/freefall.svg "$out/share/icons/hicolor/scalable/apps/freefall.svg"
            install -Dm644 packaging/freefall.png "$out/share/icons/hicolor/256x256/apps/freefall.png"
            install -Dm644 packaging/io.github.colonelpanic8.freefall.appdata.xml \
              "$out/share/metainfo/io.github.colonelpanic8.freefall.appdata.xml"
            install -Dm644 src/brand/inter/Inter-LICENSE.txt "$out/share/licenses/freefall/Inter-LICENSE.txt"
            install -Dm644 src/ink/KaTeX-fonts-LICENSE.txt "$out/share/licenses/freefall/KaTeX-fonts-LICENSE.txt"
          '';
          postFixup = ''
            wrapProgram "$out/bin/freefall" \
              --prefix PATH : "${pkgs.lib.makeBinPath runtimeTools}" \
              --suffix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath uiLibs}"
          '';
          meta = {
            description = manifest.description;
            homepage = "https://github.com/colonelpanic8/freefall";
            license = pkgs.lib.licenses.mit;
            mainProgram = "freefall";
            platforms = pkgs.lib.platforms.linux;
          };
        };
        devPackages =
          [
            pkgs.just
            pkgs.alejandra
            toolchain
            pkgs.nasm
            pkgs.pkg-config
            pkgs.rustPlatform.bindgenHook
          ]
          ++ buildDeps
          ++ uiLibs
          ++ runtimeTools;
        shellHook = ''
          export LD_LIBRARY_PATH="''${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}${pkgs.lib.makeLibraryPath uiLibs}"
        '';
      in {
        packages.default = freefall;
        packages.freefall = freefall;
        packages.freefall-rtc = freefall // {meta = freefall.meta // {mainProgram = "freefall-rtc";};};

        devShells =
          {
            default = pkgs.mkShell {
              packages = devPackages;
              inherit shellHook;
            };
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            windows = let
              winToolchain = fenix.packages.${system}.combine [
                toolchain
                fenix.packages.${system}.targets.x86_64-pc-windows-gnu.stable.rust-std
              ];
              mingw = pkgs.pkgsCross.mingw-msvcrt-x86_64;
            in
              pkgs.mkShell {
                packages = [
                  pkgs.just
                  pkgs.alejandra
                  winToolchain
                  pkgs.nasm
                  pkgs.cmake
                  pkgs.pkg-config
                  mingw.stdenv.cc
                ];
                CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-gcc";
                CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${mingw.windows.pthreads}/lib";
                CC_x86_64_pc_windows_gnu = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-gcc";
                CXX_x86_64_pc_windows_gnu = "${mingw.stdenv.cc}/bin/x86_64-w64-mingw32-g++";
                AR_x86_64_pc_windows_gnu = "${mingw.stdenv.cc.bintools.bintools_bin}/bin/x86_64-w64-mingw32-ar";
                CMAKE_POLICY_VERSION_MINIMUM = "3.5";
              };
            headless = pkgs.mkShell {
              packages =
                devPackages
                ++ [
                  # libinput 1.32 added a scroll method missing in Sway 1.12's switch.
                  (pkgs.sway-unwrapped.overrideAttrs (old: {
                    mesonFlags = old.mesonFlags ++ ["-Dwerror=false"];
                  }))
                  pkgs.dbus
                  pkgs.mousepad
                  pkgs.galculator
                  pkgs.kdePackages.kolourpaint
                  pkgs.ffmpeg
                  pkgs.wl-clipboard
                  pkgs.source-serif-pro
                  pkgs.sox
                  (pkgs.tesseract.override {enableLanguages = ["eng"];})
                ];
              inherit shellHook;
            };
            android = let
              androidPkgs = import nixpkgs {
                inherit system;
                config = {
                  allowUnfree = true;
                  android_sdk.accept_license = true;
                };
              };
              buildToolsVersion = "37.0.0";
              cmdLineToolsVersion = "22.0";
              androidComposition = androidPkgs.androidenv.composeAndroidPackages {
                cmdLineToolsVersion = cmdLineToolsVersion;
                toolsVersion = "26.1.1";
                platformToolsVersion = "37.0.1";
                buildToolsVersions = [buildToolsVersion];
                platformVersions = ["37.1"];
                includeEmulator = false;
                includeSources = false;
                includeSystemImages = false;
                includeNDK = false;
                useGoogleAPIs = false;
                useGoogleTVAddOns = false;
              };
              androidHome = "${androidComposition.androidsdk}/libexec/android-sdk";
              aapt2 = "${androidHome}/build-tools/${buildToolsVersion}/aapt2";
            in
              androidPkgs.mkShell {
                packages = with androidPkgs; [
                  androidComposition.androidsdk
                  jdk17
                  just
                  alejandra
                ];
                ANDROID_HOME = androidHome;
                ANDROID_SDK_ROOT = androidHome;
                GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${aapt2}";
                JAVA_HOME = androidPkgs.jdk17.home;
                LC_ALL = "en_US.UTF-8";
                LANG = "en_US.UTF-8";
                shellHook = ''
                  export PATH="${androidHome}/platform-tools:${androidHome}/cmdline-tools/${cmdLineToolsVersion}/bin:$PATH"
                '';
              };
          };

        formatter = pkgs.alejandra;
      }
    );
}
