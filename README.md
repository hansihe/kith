# Kith

Kith an app onto your phone or mac with a single command.

Make a web app, host it on any machine or laptop, get it on your device immediately
and privately with an invite link or QR code.

It uses [iroh](https://iroh.computer) to make a direct tunnel from your phone
or computer to the host.

* On Android: Add your web apps as self-contained shortcuts in your app list,
  they look and behave like a regular app.
* On Mac: Add your web apps as first class apps in your dock.
* On the host: Use the `kith serve` CLI to set up a reverse proxy or pull the
  Kith crate directly into your Rust codebase.

Behind the scenes, Kith tracks and dials your backends through its public key,
functionality which is provided by Iroh. Iroh makes your connection peer-to-peer
when possible (NAT traversal included), falling back to a relay when needed.

## Status

Alpha. I use it myself, but the protocol or functionality is still subject to
change depending on what I need.

## Getting started

1. Download the client as an Android APK or a Mac app from the [releases page](https://github.com/hansihe/kith/releases)
2. Serve using the CLI `kith serve --upstream 127.0.0.1:3000 --state ./state --invite`.
3. Use the invite link / QR code this prints on your device to add the app.
   The invite is single-use, see `kith --help` for details on how to add more.

No backend, just pages? `kith share ./dist` puts a built web app on your
device from your machine: scan the code to install it, run it again to update
([how](docs/web-apps.md#from-your-own-machine-kith-share)).

### Embedding in your Rust app

[`crates/kith-server`](crates/kith-server) can also be embedded directly into your
Rust app to serve tunnels, manage invites, etc.

See [the README](crates/kith-server/README.md) or [examples directory](crates/kith-server/examples) for examples.

## Repository layout

| Path | What |
|---|---|
| [`android/`](android) | The Android app (Kotlin, Compose, GeckoView 158). Gradle builds the Rust library, generates its bindings and bundles `extension/`. |
| [`macos/`](macos) | The Mac app (Swift, AppKit, WebKit): Kith.app, the agent that hosts the tunnel, and a generated app bundle per Kith app. Xcode builds the Rust library and its bindings. |
| [`extension/`](extension) | The built-in WebExtension: proxies `*.alt` (failing closed until configured), refuses cross-app requests, provides `window.kith`, sets Gecko prefs. |
| [`extension-test/`](extension-test) | The extension's unit tests (Node's test runner). |
| [`crates/kith-proto`](crates/kith-proto) | Wire format of paired mode, invite tokens, `kith://add` links, phone-side pairing, signed manifests. |
| [`crates/kith-server`](crates/kith-server) | Server SDK: allowed phones and invites, axum integration, `proxy_to_tcp`, QR codes. |
| [`crates/tunnel-core`](crates/tunnel-core) | Phone side: the SOCKS5 proxy, the iroh connector with per-server connection state, and the signed apps' store, updates and file server. |
| [`crates/tunnel-ffi`](crates/tunnel-ffi) | The apps' native core, as uniffi bindings: the tunnel; the app list with its manifests and icons; what pages see as `window.kith`; where an app window may go. |
| [`crates/tunnel-cli`](crates/tunnel-cli) | The `kith` binary: `kith serve`, `kith socks`, `kith sign` and `kith bundle` for signed apps, and `kith share`. |
| [`crates/testapp`](crates/testapp) | The test app the e2e checks load. |
| [`crates/uniffi-bindgen`](crates/uniffi-bindgen) | uniffi-bindgen built from the workspace, so versions match. |
| [`web/kith.d.ts`](web/kith.d.ts) | The page API, `window.kith`: types and contract. |
| [`e2e/`](e2e) | The end-to-end check runner and the emulator script. |
| [`scripts/`](scripts) | Reproducibility check, licence notice generation. |
| [`design/`](design) | The logo and its generator. |
| [`docs/`](docs) | Design, protocol, guides. |

## Building and testing

- [docs/building.md](docs/building.md): Nix dev shells, building without
  Nix, the APK, the CLI.
- [docs/testing.md](docs/testing.md): Rust tests, the end-to-end checks in
  desktop Firefox and on a device or emulator.
- [docs/releasing.md](docs/releasing.md): signing, reproducible builds,
  licence notices.
- [CONTRIBUTING.md](CONTRIBUTING.md): what to run before a pull request.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
