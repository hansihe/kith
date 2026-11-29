# Kith

Kith puts web apps that run on your own machines onto Android phones, without
DNS, open ports or certificates. A server is reached by its public key over
[iroh](https://iroh.computer) (QUIC, peer to peer, with NAT traversal and
relays as a fallback). On the phone, the Kith app shows each server's web
app in its own window, loaded at `https://<endpoint id>.alt`.

A phone gets access by pairing: the server prints an invite as a QR code or
`kith://add` link, the phone opens it, and from then on the server knows that
phone by a key of its own. Or, in open mode, the phone adds any
[dumbpipe](https://github.com/n0-computer/dumbpipe) listener by its ticket.

An app's pages can also come without a server of their own: a **signed
app** is a static build signed by its publisher's key, which the phone
fetches from any https host (GitHub Releases, say) or opens as a `.kith`
file, checks, keeps updated and serves itself at `https://<key>.alt`. Its
pages then talk to iroh servers the user adds to that app as **backends**.

The page runs in GeckoView (Firefox's engine) as on a normal secure origin:
service workers, WebCrypto, `Secure` cookies, WebSockets and request bodies
all work, with every request carried over iroh. The name is from "kith and
kin": apps from people you know.

```
 Phone                                                Your machine
┌───────────────────────────────────┐               ┌──────────────────────┐
│ Kith app (GeckoView)              │   iroh: QUIC, │ kith serve           │
│   https://<id>.alt ─► built-in     │   direct or   │   ─► 127.0.0.1:3000  │
│   extension ─► tunnel (SOCKS5) ───┼──── relayed ─►│ or your Rust app     │
└───────────────────────────────────┘               │ with kith-server     │
                                                    └──────────────────────┘
```

## Status

Pre-alpha. The APIs, the protocol and the link format may still change, and
a change to the link format or hostnames can mean adding apps again. The app
runs on Android 8.0 or later on arm64 and x86_64 devices; 32-bit ARM isn't
supported. See [docs/roadmap.md](docs/roadmap.md) for what's missing.

## Quick start

### 1. Install the app

APKs will be published on [GitHub Releases](https://github.com/hansihe/kith/releases).
Until there is one, build it from source ([docs/building.md](docs/building.md)):

```sh
nix develop
cd android && ./gradlew installDebug
```

The debug build is debuggable (over adb, its data can be read and it logs
page URLs) and has test hooks for the e2e checks. For everyday use, build a
release APK signed with your own key
([docs/releasing.md](docs/releasing.md#signing-locally)).

### 2. Serve a web app

Run your web app on a local port, then put Kith in front of it:

```sh
kith serve --upstream 127.0.0.1:3000 --state ./state --invite
```

`kith` is `nix run .#kith --`, `cargo run -p tunnel-cli --`, or installed
with `cargo install --locked --path crates/tunnel-cli`.

Once the server is reachable it prints a QR code and a link on stderr, and
keeps serving:

```
█████████████████████████████████████████
████ ▄▄▄▄▄ ██ ▀▄▀▄█▀ ▀▄▄█▀█▀ ▄▀▀▄ ▄ ▀▀▀ ...
...
Invite (1 use, expires 2026-10-21 09:00Z): scan the code, or open the link on the phone:
kith://add?ticket=endpoint...&invite=...
```

On stdout it prints the server's id and the app's host as one JSON line.

### 3. Add it on the phone

Scan the QR code with the phone's camera app and open the link, or copy the
link and paste it into Kith (Add app). Kith shows the app's name and a
fingerprint; confirm, and the app opens.

- **Keep `./state`.** Its `secret.key` is the app's identity and its origin
  on the phone: lose it and every phone has to be invited again, with empty
  storage.
- An invite works for one phone for a day by default. More:
  `kith serve invite --state ./state --qr` while the server runs, with
  `--uses 3`, `--expires 12h` (or `never`), `--label "Anna's phone"`, and
  `--light` for a QR code on a light terminal.
- Links carry only the server's id and relay URL, so adding needs internet.
  `--full` adds the server's direct addresses, for phones on the same
  network without internet; it makes the code bigger and shows those
  addresses to whoever sees it.
- `kith serve clients --state ./state` lists paired phones;
  `kith serve remove --state ./state <id>` removes one (a running server
  disconnects it within seconds).
- Your app gets requests with `Host: <id>.alt` (and
  `<id>.<app id>.alt` when it is another app's backend). Frameworks that
  check the host must accept it. See [docs/web-apps.md](docs/web-apps.md) for what
  else matters to web apps.

### Embedding the server in a Rust app

[`crates/kith-server`](crates/kith-server) is the server side as a library:
it plugs into your own iroh endpoint, serves an axum app without a TCP
port, and tells each request which phone sent it. Its
[README](crates/kith-server/README.md) has an example, and
[`examples/`](crates/kith-server/examples) has two complete ones:

```sh
cargo run -p kith-server --features qr --example axum -- ./state-axum
cargo run -p kith-server --features qr --example proxy -- 127.0.0.1:3000 ./state-proxy
```

### Open mode with dumbpipe

Anything [dumbpipe](https://github.com/n0-computer/dumbpipe) serves can be
added without pairing:

```sh
dumbpipe listen-tcp --host 127.0.0.1:3000
```

Paste the ticket it prints into Kith (Add app). There's no access control:
anyone with the ticket or endpoint id can connect. Use it for demos and
things that are fine to be public.

### A signed app

A static build needs no server for its pages:

```sh
kith sign dist --key notes.key --new-key --fallback /index.html --src https://example.com/notes/
```

`--new-key` makes the publisher key, the first time only: the key is the
app, so keep it (outside `dist/`) and sign every later version with it.

Upload `dist/` with `kith.manifest` last and share the `kith://add` link it
prints, or pack it with `kith bundle dist notes.kith` and open the file on
the phone. [docs/web-apps.md](docs/web-apps.md#signed-apps-no-server-for-the-pages)
has the rest, including releases from GitHub Actions.

## How it works

Kith's built-in WebExtension sends every request for `*.alt` to a SOCKS5
proxy inside the app. The proxy (Rust) carries each TCP connection as a QUIC
stream to the server whose public key is in the hostname, using a separate
iroh endpoint and key for each server. It doesn't parse HTTP. Apps are
ordinary https origins: the proxy ends TLS with a local CA, limited to
`.alt`, that only Kith's browser trusts; iroh encrypts the rest of the way.
The tunnel tracks each server's connection, fails fast when a server is
offline and redials in the background, and pages can follow it through
`window.kith`. A signed app's own host is answered by the tunnel from the
verified files on the phone.

More: [docs/design.md](docs/design.md) (design), [docs/protocol.md](docs/protocol.md)
(wire format), [docs/web-apps.md](docs/web-apps.md) (for web app authors).

## Security model

- **The phone's identity.** Each phone has one master secret, kept
  encrypted with an Android Keystore key and never backed up. Its key for a
  server is derived from that secret and the server's id, so different
  servers can't tell they're talking to the same phone. A paired server
  sees that key, verified by iroh on every connection; it identifies the
  phone (an install of Kith), not a person. Clearing Kith's data means
  pairing again.
- **Who gets in.** In paired mode, only phones that redeemed an invite (one
  use and one day by default; only a hash is stored) are allowed, and the
  server's list shows them. In open mode, anyone who knows the endpoint id.
- **Apps can't use each other's identity.** The phone's identity goes with
  every request to a server, so the extension refuses requests to an app
  unless the page on top is that app's: other apps' pages and their
  frames, and pages outside `.alt`, can't reach it, redirects included.
  Each app is its own origin and site, so cookies and storage are separate.
- **Servers should still check `Origin`** on state-changing requests, as
  for CSRF in any web app: frames from other sites that an app's own pages
  embed can send requests too, and other clients, such as `kith socks` on
  a desktop, don't refuse cross-site requests.
- **Pages can leave the app.** The window never navigates away from its
  app, but links to other sites, `mailto:`, `tel:` and other apps' links are
  handed to Android, which opens the browser or the app that handles them.
  Kith asks first when a page does this without a tap (a script, a
  redirect).
- **Relays** (n0's public iroh relays by default) forward end-to-end
  encrypted QUIC packets. They see the endpoint ids, IP addresses, timing
  and volume, not the content.
- **The server's key is the app.** Whoever has `secret.key` can act as the
  app to every paired phone. Keep the state directory private.
- **So is a publisher's key.** A signed app's files are checked against a
  manifest signed by its key, so the host they come from can't change
  them, but whoever has the key can ship code to every phone that has the
  app. Each backend gets an identity of the phone for that app alone.

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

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
| [`crates/tunnel-cli`](crates/tunnel-cli) | The `kith` binary: `kith serve`, `kith socks`, and `kith sign` and `kith bundle` for signed apps. |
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
