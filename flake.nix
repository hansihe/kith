{
  description = "Kith: serve web apps over iroh into GeckoView";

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
        # adb alone, for the device checks: the same platform-tools as
        # androidSdk (so adb's client and server versions match), without
        # the NDK and build tools.
        platformTools = android-nixpkgs.packages.${system}.platform-tools;

        # The emulator and its system image (a few GB), kept out of the dev
        # shell. Same platform-tools as androidSdk, so either adb works. The
        # image has 16 KB pages, like recent phones, so it also checks our
        # libraries' alignment. Apple Silicon (arm64) and x86_64 Linux with
        # KVM (CI's emulator job): the image is the host's architecture.
        hasEmulator = system == "aarch64-darwin" || system == "x86_64-linux";
        systemImage =
          android-nixpkgs.packages.${system}.${
            if system == "x86_64-linux" then
              "system-images-android-37-2-google-apis-ps16k-x86-64"
            else
              "system-images-android-37-2-google-apis-ps16k-arm64-v8a"
          };
        emulatorSdk = android-nixpkgs.sdk.${system} (
          s: with s; [
            cmdline-tools-latest
            platform-tools
            emulator
            systemImage
          ]
        );

        # Host binaries: the kith CLI and the test app.
        kith = rustPlatform.buildRustPackage {
          pname = "kith";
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
          # The binaries name the toolchain's std sources in panic
          # locations; that string would make the whole toolchain (some
          # GB) part of their closure.
          nativeBuildInputs = [ pkgs.removeReferencesTo ];
          postFixup = ''
            remove-references-to -t ${rustToolchain} $out/bin/*
          '';
          disallowedReferences = [ rustToolchain ];
        };

        firefoxBin =
          if stdenv.hostPlatform.isDarwin then
            "${pkgs.firefox-bin-unwrapped}/Applications/Firefox.app/Contents/MacOS/firefox"
          else
            "${pkgs.firefox}/bin/firefox";

        # The app's build: Gradle runs cargo-ndk and uniffi-bindgen. git: the
        # system one (an xcrun shim on macOS) doesn't work in the shell.
        androidPackages = [
          rustToolchain
          pkgs.cargo-ndk
          androidSdk
          pkgs.jdk21
          pkgs.git
        ];
        androidEnv = {
          ANDROID_HOME = androidHome;
          ANDROID_SDK_ROOT = androidHome;
          ANDROID_NDK_HOME = "${androidHome}/ndk/${ndkVersion}";
          JAVA_HOME = pkgs.jdk21.home;
        };

        # scripts/update-licenses.sh, besides the app's build: cargo-about
        # for the Rust crates' licence files, and the SPDX licence texts.
        licensePackages = [
          pkgs.cargo-about
          pkgs.python3
        ];
        licenseEnv = {
          SPDX_LICENSE_TEXTS = "${pkgs.spdx-license-list-data.text}/text";
        };

        # The device UI checks' driver, not in nixpkgs: its wheel, which
        # carries the server it pushes to the device (u2.jar).
        uiautomator2 =
          ps:
          ps.buildPythonPackage rec {
            pname = "uiautomator2";
            version = "3.7.1";
            format = "wheel";
            src = ps.fetchPypi {
              inherit pname version format;
              dist = "py3";
              python = "py3";
              hash = "sha256-VczBb3xS0wNdvBThQAUk52UQ3DU/n8Sgv6hb9YxRzGc=";
            };
            dependencies = with ps; [
              adbutils
              click
              lxml
              pillow
              requests
              retry2
            ];
            pythonImportsCheck = [ "uiautomator2" ];
          };
        checkPython = pkgs.python3.withPackages (ps: [
          ps.selenium
          ps.pytest
          (uiautomator2 ps)
        ]);

        # Check runner (e2e/check.py, pytest): the test app and SOCKS proxy
        # run here; the browser is desktop Firefox or the app on a device.
        # dumbpipe is the iroh server for `--open` runs.
        desktopCheck = pkgs.writeShellApplication {
          name = "desktop-check";
          runtimeInputs = [
            kith
            pkgs.dumbpipe
            pkgs.geckodriver
            # certutil: the test profile trusts kith socks' CA.
            pkgs.nss.tools
          ];
          text = ''
            exec ${checkPython}/bin/python3 -I ${./e2e}/check.py desktop \
              --extension ${./extension} \
              --signed-app ${./e2e/signed-app} \
              --firefox "''${FIREFOX:-${firefoxBin}}" \
              "$@"
          '';
        };
        deviceCheck = pkgs.writeShellApplication {
          name = "device-check";
          runtimeInputs = [
            kith
            pkgs.dumbpipe
          ];
          # adb is at the package's top, not in bin/.
          text = ''
            export PATH="${platformTools}:$PATH"
            exec ${checkPython}/bin/python3 -I ${./e2e}/check.py device \
              --signed-app ${./e2e/signed-app} \
              "$@"
          '';
        };
        # `nix run .#emulator`: boots the AVD in .emulator/ (e2e/emulator.sh).
        # On macOS, Google's signature (which Hypervisor.framework needs)
        # survives packaging, so the emulator runs from the store as it is.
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
            ${builtins.readFile ./e2e/emulator.sh}
          '';
        };
      in
      {
        packages = {
          default = kith;
          inherit kith;
          desktop-check = desktopCheck;
          device-check = deviceCheck;
        }
        // lib.optionalAttrs hasEmulator {
          emulator = emulatorApp;
        };

        apps = {
          desktop-check = flake-utils.lib.mkApp { drv = desktopCheck; };
          device-check = flake-utils.lib.mkApp { drv = deviceCheck; };
          testapp = flake-utils.lib.mkApp {
            drv = kith;
            exePath = "/bin/testapp";
          };
          kith = flake-utils.lib.mkApp {
            drv = kith;
            exePath = "/bin/kith";
          };
        }
        // lib.optionalAttrs hasEmulator {
          emulator = flake-utils.lib.mkApp { drv = emulatorApp; };
        };

        checks.kith = kith;
        # The extension's unit tests (Node's own runner, no dependencies).
        checks.extension =
          pkgs.runCommand "extension-tests"
            {
              nativeBuildInputs = [ pkgs.nodejs ];
              src = lib.fileset.toSource {
                root = ./.;
                fileset = lib.fileset.unions [
                  ./extension
                  ./extension-test
                ];
              };
            }
            ''
              cd "$src"
              node --test extension-test/*.test.js
              touch "$out"
            '';

        devShells = {
          default = pkgs.mkShell (
            androidEnv
            // licenseEnv
            // {
              packages = androidPackages ++ [
                pkgs.cargo-about
                pkgs.geckodriver
                pkgs.nss.tools
                pkgs.dumbpipe
                checkPython
                pkgs.curl
                pkgs.nodejs
                pkgs.websocat
                pkgs.nixfmt
                pkgs.rcodesign
              ];

              FIREFOX = firefoxBin;

              shellHook = ''
                echo "kith dev shell: rust $(rustc --version | cut -d' ' -f2), NDK ${ndkVersion}"
              '';
            }
          );

          # Just what the app's build needs (CI, scripts/check-reproducible.sh).
          android = pkgs.mkShell (androidEnv // { packages = androidPackages; });

          # The toolchain alone, for host cargo (CI's fmt and clippy): a far
          # smaller closure to cache than the Android SDK's.
          rust = pkgs.mkShell { packages = [ rustToolchain ]; };

          # Signing the Mac app (macos/release.sh).
          mac-release = pkgs.mkShell { packages = [ pkgs.rcodesign ]; };

          # The app's build plus what scripts/update-licenses.sh needs (CI).
          licenses = pkgs.mkShell (
            androidEnv // licenseEnv // { packages = androidPackages ++ licensePackages; }
          );
        };
      }
    );
}
