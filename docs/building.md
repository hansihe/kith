# Building

The Nix flake pins every tool (Rust 1.99.1, Android SDK platform 37.2 with
build-tools 37.0.0, NDK r29, JDK 21, cargo-ndk, Firefox, geckodriver,
dumbpipe, rcodesign). It supports `aarch64-darwin`, `x86_64-linux` and `aarch64-linux`.
Building without Nix works too; see
[Without Nix](#without-nix).

## With Nix

```sh
nix develop            # or `direnv allow` (.envrc uses the flake)
```

| Dev shell | What it has | Used by |
|---|---|---|
| `default` | everything below, plus cargo-about, geckodriver, dumbpipe, Python with Selenium, curl, websocat, nixfmt; `$FIREFOX` points at Firefox | day-to-day work |
| `android` | what the app's build needs: Rust, cargo-ndk, Android SDK and NDK, JDK 21, git | CI, `scripts/check-reproducible.sh` |
| `rust` | the Rust toolchain alone | CI's `cargo fmt` and `cargo clippy` |
| `licenses` | `android` plus cargo-about, Python and the SPDX licence texts | `scripts/update-licenses.sh` |
| `mac-release` | rcodesign | `macos/release.sh` |

Run a command in a shell without entering it:
`nix develop .#android -c ./gradlew assembleRelease`.

Flake outputs:

| Output | What |
|---|---|
| `nix build .#kith` (default package) | the `kith` and `testapp` binaries (runs the workspace tests while building) |
| `nix run .#kith -- <args>` | the `kith` CLI |
| `nix run .#testapp` | the e2e test app on 127.0.0.1:3000 |
| `nix run .#desktop-check`, `nix run .#device-check` | the e2e checks, see [testing.md](testing.md) |
| `nix run .#emulator` | the Android emulator (Apple Silicon, x86_64 Linux with KVM), see [testing.md](testing.md#emulator) |

Flakes only see files tracked by git: `git add` new files before using
`nix build` or `nix run`.

## Without Nix

The app's build needs JDK 21, the Android SDK and NDK, rustup and
cargo-ndk; [releasing.md](releasing.md#building-without-nix) lists the
exact versions and how Gradle finds them. The Rust crates and the CLI need
only [rustup](https://rustup.rs) (`rust-toolchain.toml` pins the toolchain)
and a C compiler.

## The Android app

```sh
cd android
./gradlew assembleDebug        # app/build/outputs/apk/debug/app-debug.apk
./gradlew installDebug         # build and install on the connected device
./gradlew assembleRelease      # app/build/outputs/apk/release/app-release-unsigned.apk
```

Gradle builds the Rust library (`crates/tunnel-ffi`) with cargo-ndk for
`arm64-v8a` and `x86_64`, generates its Kotlin bindings with the
workspace's `uniffi-bindgen`, and copies `extension/` into the APK's assets.
32-bit ARM isn't built. The app needs Android 8.0 (API 26) or later.

Debug builds are debuggable and add what the e2e checks use: a test browser
activity and an alias of the app window that only adb may start, verbose
logs (with page URLs and titles, prompt text and answers, picked files'
names), remote debugging and `about:config`. Release
builds have none of them; signing them is described in
[releasing.md](releasing.md#signing-locally).

Logs: `adb logcat -s Kith KithTunnel`. The tunnel's log filter can be set
with `adb shell setprop debug.kith.log 'info,tunnel_core=debug'` (then
restart the app).

### NixOS

AGP downloads its own `aapt2` from Google's Maven repository, a generic
Linux binary that NixOS can't run without nix-ld. Pointing AGP at the SDK's
copy may work but is untested:

```sh
./gradlew -Pandroid.aapt2FromMavenOverride="$ANDROID_HOME/build-tools/37.0.0/aapt2" assembleDebug
```

Other Linux distributions (and CI, on Ubuntu with Nix) are fine.

## The Mac app

Needs Xcode (macOS 14 or later to run it) and rustup; not built in Nix.

```sh
macos/build.sh             # Debug: macos/build/Build/Products/Debug/Kith.app
macos/build.sh Release     # Release, Apple Silicon only for now
```

Or open `macos/Kith.xcodeproj` and run the `Kith` scheme. Either way a build
phase (`macos/TunnelFFI/build-rust.sh`) builds `crates/tunnel-ffi` as a
static library with rustup's cargo, in `target/xcode/` (so it doesn't
invalidate builds in the Nix shell), and generates its Swift bindings into
`macos/TunnelFFI/Generated/`. `build.sh` clears what the Nix shell sets, so
it can be run from there. Builds are signed ad-hoc ("Sign to Run Locally").

`macos/release.sh` builds a signed release zip; see
[releasing.md](releasing.md#the-mac-app).

Debug builds are another app (`com.bukholm.kith.debug`, with their own
agent, data and `~/Applications/Kith Debug Apps/`), and add what the e2e
checks use: a `kith://debug-backend?app=<host>&link=<link>` link that adds
a backend, `KITH_TEST_UNTHROTTLED=1` (WebKit doesn't throttle a window
that isn't in front), and `kill -USR1 <window pid>`, which logs the page's
text.

Logs: `log stream --info --predicate 'subsystem == "com.bukholm.kith"'`.

## The CLI

```sh
cargo build --release -p tunnel-cli       # target/release/kith
cargo install --locked --path crates/tunnel-cli
nix build .#kith                          # result/bin/kith
```

`kith --help` lists the commands: `kith serve` (a paired-mode server in
front of a local web app, with `invite`, `clients` and `remove`) and `kith
socks` (the phone's proxy, for testing on a desktop).

## Rust checks

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

CI runs these (the tests through `nix flake check`). The tests run iroh
locally (without a relay, or with a local one) and don't need internet.

## Other

- `python3 design/logo.py` regenerates the logo SVGs and the launcher icon
  layers after changing it.
- `scripts/update-licenses.sh` regenerates the licence notices the APK
  ships; see [releasing.md](releasing.md#licence-notices).
