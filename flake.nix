{
  description = "iroh-direct-browser: serve web apps over iroh into GeckoView";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    android-nixpkgs = {
      url = "github:tadfisher/android-nixpkgs";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-utils.follows = "flake-utils";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      android-nixpkgs,
    }:
    flake-utils.lib.eachSystem [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
          # Mozilla's binary release is unfree only because of the trademark.
          config.allowUnfreePredicate =
            pkg:
            builtins.elem (nixpkgs.lib.getName pkg) [
              "firefox-bin"
              "firefox-bin-unwrapped"
            ];
        };
        inherit (pkgs) lib stdenv;

        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        # Keep in sync with android/app/build.gradle.kts (AGP can't download
        # into the read-only store).
        ndkVersion = "29.0.14206865";
        androidSdk = android-nixpkgs.sdk.${system} (
          s: with s; [
            cmdline-tools-latest
            platform-tools
            build-tools-37-0-0
            platforms-android-37-2
            ndk-29-0-14206865
          ]
        );
        androidHome = "${androidSdk}/share/android-sdk";

        # The emulator and its system image (a few GB), kept out of the dev
        # shell. Same platform-tools as androidSdk, so either adb works. The
        # image has 16 KB pages, like recent phones, so it also checks our
        # libraries' alignment. Apple Silicon only: the image is arm64.
        systemImage =
          android-nixpkgs.packages.${system}.system-images-android-37-2-google-apis-ps16k-arm64-v8a;
        emulatorSdk = android-nixpkgs.sdk.${system} (
          s: with s; [
            cmdline-tools-latest
            platform-tools
            emulator
            systemImage
          ]
        );

        # Host binaries: the tunnel CLI and the spike test app.
        tunnel = rustPlatform.buildRustPackage {
          pname = "iroh-direct-browser";
          version = "0.1.0";
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [
            "-p"
            "tunnel-cli"
            "-p"
            "testapp"
          ];
          cargoTestFlags = [ "--workspace" ];
        };

        firefoxBin =
          if stdenv.hostPlatform.isDarwin then
            "${pkgs.firefox-bin-unwrapped}/Applications/Firefox.app/Contents/MacOS/firefox"
          else
            "${pkgs.firefox}/bin/firefox";

        checkPython = pkgs.python3.withPackages (ps: [ ps.selenium ]);

        # Spike check runner (spike/check.py): the test app and SOCKS proxy run
        # here; the browser is desktop Firefox or the app on a USB device.
        # dumbpipe is the iroh server for `--iroh` runs.
        desktopCheck = pkgs.writeShellApplication {
          name = "desktop-check";
          runtimeInputs = [
            tunnel
            pkgs.dumbpipe
            pkgs.geckodriver
          ];
          text = ''
            exec ${checkPython}/bin/python3 -I ${./spike/check.py} desktop \
              --extension ${./extension} \
              --firefox "''${FIREFOX:-${firefoxBin}}" \
              "$@"
          '';
        };
        deviceCheck = pkgs.writeShellApplication {
          name = "device-check";
          # Same SDK as the dev shell, so adb client and server versions match.
          runtimeInputs = [
            tunnel
            pkgs.dumbpipe
            androidSdk
          ];
          text = ''
            exec ${checkPython}/bin/python3 -I ${./spike/check.py} device "$@"
          '';
        };
        # `nix run .#emulator`: boots the AVD in .emulator/ (spike/emulator.sh).
        # Google's signature (which Hypervisor.framework needs) survives
        # packaging, so the emulator runs from the store as it is.
        emulatorApp = pkgs.writeShellApplication {
          name = "kith-emulator";
          runtimeInputs = [
            emulatorSdk
            pkgs.git
          ];
          text = ''
            export ANDROID_SDK_ROOT=${emulatorSdk}/share/android-sdk
            export ANDROID_HOME=$ANDROID_SDK_ROOT
            export KITH_SYSTEM_IMAGE='${systemImage.id}'
            ${builtins.readFile ./spike/emulator.sh}
          '';
        };
      in
      {
        packages = {
          default = tunnel;
          inherit tunnel;
          desktop-check = desktopCheck;
          device-check = deviceCheck;
        }
        // lib.optionalAttrs (system == "aarch64-darwin") {
          emulator = emulatorApp;
        };

        apps = {
          desktop-check = flake-utils.lib.mkApp { drv = desktopCheck; };
          device-check = flake-utils.lib.mkApp { drv = deviceCheck; };
          testapp = flake-utils.lib.mkApp {
            drv = tunnel;
            exePath = "/bin/testapp";
          };
          tunnel = flake-utils.lib.mkApp {
            drv = tunnel;
            exePath = "/bin/tunnel";
          };
        }
        // lib.optionalAttrs (system == "aarch64-darwin") {
          emulator = flake-utils.lib.mkApp { drv = emulatorApp; };
        };

        checks.tunnel = tunnel;

        devShells.default = pkgs.mkShell {
          packages = [
            rustToolchain
            pkgs.cargo-ndk
            androidSdk
            pkgs.jdk21
            pkgs.geckodriver
            pkgs.dumbpipe
            checkPython
            pkgs.curl
            pkgs.websocat
            pkgs.nixfmt
          ];

          ANDROID_HOME = androidHome;
          ANDROID_SDK_ROOT = androidHome;
          ANDROID_NDK_HOME = "${androidHome}/ndk/${ndkVersion}";
          JAVA_HOME = pkgs.jdk21.home;
          FIREFOX = firefoxBin;

          shellHook = ''
            echo "iroh-direct-browser dev shell: rust $(rustc --version | cut -d' ' -f2), NDK ${ndkVersion}"
          '';
        };
      }
    );
}
