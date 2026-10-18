# iroh-direct-browser

Load web apps in GeckoView at `http://<name>.iroh`, with all traffic carried
over iroh. See [brief.md](brief.md) for the original design,
[TARGET.md](TARGET.md) for where we're heading and
[spike/FINDINGS.md](spike/FINDINGS.md) for what the spikes have shown so far.

## Layout

| Path | What |
|---|---|
| `crates/tunnel-core` | Loopback SOCKS5 server (`CONNECT` + domain only, user/pass auth) with a pluggable `Connector`: `IrohConnector` (`<endpoint id>.iroh` over iroh, dumbpipe protocol so far) or `DirectConnector` (plain TCP, for testing the browser side alone). |
| `crates/tunnel-cli` | `tunnel` binary. `tunnel socks --dumbpipe <ticket>` or `tunnel socks --map myapp.iroh=127.0.0.1:3000` |
| `crates/tunnel-ffi` | uniffi bindings for Android (currently just `version()`). |
| `crates/uniffi-bindgen` | Bindgen built from the workspace, so its version always matches. |
| `crates/testapp` | Server for the check page (run it and open `/`). Results are also logged to stdout. |
| `extension/` | Built-in WebExtension: routes `*.iroh` to the SOCKS proxy (fails closed until configured) and sets Gecko prefs through a privileged experiment API. |
| `spike/check.py` | Check runner. `desktop` mode: Firefox + real extension (Phase 1A). `device` mode: the app on a USB phone via `adb reverse` (Phase 1B). `--iroh` puts `dumbpipe listen-tcp` endpoints in front of the test app (Phase 2). |
| `android/` | GeckoView 158 app. Gradle builds the Rust library with cargo-ndk, generates the Kotlin bindings, and bundles `extension/` into assets. |

## Usage

Everything is pinned by the flake (Rust 1.99.1, Android SDK 37.2, NDK r29,
JDK 21, Firefox 158, geckodriver, dumbpipe).

```sh
nix develop                      # or `direnv allow`
cargo test --workspace

# Run the browser check suite in desktop Firefox 158 (headless).
nix run .#desktop-check -- --pref security.warn_submit_secure_to_insecure=false
nix run .#desktop-check -- --headed --keep-open   # watch it
nix run .#desktop-check -- --no-allowlist         # negative control
nix run .#desktop-check -- --iroh --pref security.warn_submit_secure_to_insecure=false

# Android: build and install, then run the suite on a USB-connected phone.
(cd android && ./gradlew installDebug)
nix run .#device-check
nix run .#device-check -- --keep-submit-warning   # reproduce the form prompt
nix run .#device-check -- --iroh                  # through dumbpipe over iroh

# Browse any app served by dumbpipe through the proxy by hand.
dumbpipe listen-tcp --host 127.0.0.1:3000         # prints a ticket
cargo run -p tunnel-cli -- socks --no-auth --dumbpipe <ticket>   # prints port + host
curl --socks5-hostname 127.0.0.1:<port> http://<host>/
```

Note that flakes only see files tracked by git, so `git add` new files before
using `nix run`/`nix build`.
