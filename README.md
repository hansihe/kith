| `design/` | The logo: `logo.py` writes `kith-icon.svg`, `kith-mark.svg` and the Android launcher icon layers (run `python3 design/logo.py` after changing it). |
# iroh-direct-browser

Load web apps in GeckoView at `http://<name>.alt`, with all traffic carried
over iroh. See [brief.md](brief.md) for the original design,
[TARGET.md](TARGET.md) for where we're heading and
[spike/FINDINGS.md](spike/FINDINGS.md) for what the spikes have shown so far.

## Layout

| Path | What |
|---|---|
| `crates/tunnel-core` | Loopback SOCKS5 server (`CONNECT` + domain only, user/pass auth) with a pluggable `Connector`: `IrohConnector` (`<endpoint id>.alt` over iroh, dumbpipe protocol so far) or `DirectConnector` (plain TCP, for testing the browser side alone). `IrohConnector` speaks Kith paired mode, dumbpipe, or picks automatically, with a separate phone identity per server; it tracks each server's connection state, fails fast for unreachable ones and remembers their direct addresses. |
| `crates/kith-proto` | Kith paired mode wire format, invite tokens, `kith://add` links, phone-side `pair`/`connect`. |
| `crates/kith-server` | Server SDK for paired mode: allowed phones and invites (memory or JSON file), iroh protocol handlers, an axum listener exposing the phone's id, forwarding to a TCP port, invite links and QR codes. Examples in `examples/`: `axum.rs` (an axum app that greets the phone by id) and `proxy.rs` (a local web app behind Kith). |
| `crates/tunnel-cli` | `tunnel` binary: `tunnel socks` (browser-side proxy: `--add <kith link>`, `--dumbpipe <ticket>` or `--map host=addr`) and `tunnel serve` (paired-mode server in front of a local port, `--invite` to print one at startup, plus `invite`, `clients`, `remove`). |
| `crates/tunnel-ffi` | uniffi bindings for Android: `Tunnel` runs the SOCKS proxy and iroh in the app (`addLink`, `proxyConfig`, `networkChanged`, per-app connection `state` with a listener, `retry`), logs to logcat. |
| `crates/uniffi-bindgen` | Bindgen built from the workspace, so its version always matches. |
| `crates/testapp` | Server for the check page (run it and open `/`). Results are also logged to stdout. |
| `extension/` | Built-in WebExtension: routes `*.alt` to the SOCKS proxy (fails closed until configured) and sets Gecko prefs through a privileged experiment API. |
| `spike/check.py` | Check runner. `desktop` mode: Firefox + real extension (Phase 1A). `device` mode: the app on a USB phone via `adb reverse` (Phase 1B). `--iroh` puts `dumbpipe listen-tcp` endpoints in front of the test app (Phase 2). `--ui` drives the app's own screens; `--network` checks the connection status while it breaks the device's network (and restores it). |
| `android/` | GeckoView 158 app. Gradle builds the Rust library with cargo-ndk, generates the Kotlin bindings, and bundles `extension/` into assets. |

## Serving an app

Put a local web app on phones with one command. Once the server is
reachable it prints a QR code and `kith://add` link (one phone, valid for a
day) and keeps serving; scan it with the phone or paste the link into the
app. Keep `./state`: its key is the app's identity.

```sh
tunnel serve --upstream 127.0.0.1:3000 --state ./state --invite
```

(`tunnel` is `nix run .#tunnel --` or `cargo run -p tunnel-cli --`.) More
invites while it runs: `tunnel serve invite --state ./state --qr`. Both take
`--label`, `--expires 12h`, `--uses 3`, `--light` (QR code for dark text on a
light background) and `--full`. Links carry only the server's id and relay,
so phones need internet to add the app; `--full` adds the server's direct
addresses for phones on the same network without internet, at the cost of a
bigger code that shows those addresses. `tunnel serve clients` and `tunnel
serve remove` manage paired phones.

Apps written in Rust can embed the server instead
([`crates/kith-server`](crates/kith-server/src/lib.rs), see its
[examples](crates/kith-server/examples)):

```sh
cargo run -p kith-server --features qr --example axum -- ./state-axum
cargo run -p kith-server --features qr --example proxy -- 127.0.0.1:3000 ./state-proxy
```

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
nix run .#device-check -- --paired --in-app       # the phone runs the tunnel itself
nix run .#desktop-check -- --paired --pref security.warn_submit_secure_to_insecure=false

# Android without the phone: an emulator (Apple Silicon only; state in .emulator/).
nix run .#emulator                   # boots headless, prints emulator-5554
adb -s emulator-5554 install -r android/app/build/outputs/apk/debug/app-debug.apk
nix run .#device-check -- --serial emulator-5554 --paired --in-app
nix run .#device-check -- --serial emulator-5554 --ui
nix run .#device-check -- --serial emulator-5554 --network   # servers killed, airplane mode, Wi-Fi off, not paired
nix run .#emulator -- --window       # visible window (stop it first if running)
nix run .#emulator -- stop           # or: status; start --wipe resets the data

# Serve a local web app in paired mode and pair a proxy with it by hand.
cargo run -p tunnel-cli -- serve --upstream 127.0.0.1:3000 --state ./state --invite
cargo run -p tunnel-cli -- serve invite --state ./state --qr   # another kith://add link
cargo run -p tunnel-cli -- socks --identity ./phone.key --data-dir ./phone-data --add '<link>'

# Browse any app served by dumbpipe through the proxy by hand.
dumbpipe listen-tcp --host 127.0.0.1:3000         # prints a ticket
cargo run -p tunnel-cli -- socks --no-auth --dumbpipe <ticket>   # prints port + host
curl --socks5-hostname 127.0.0.1:<port> http://<host>/
```

Note that flakes only see files tracked by git, so `git add` new files before
using `nix run`/`nix build`.
