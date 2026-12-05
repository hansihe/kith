# Roadmap and known limitations

Kith is pre-alpha. This lists what's missing and what's known to be wrong,
in no particular order within each group.

## Servers and app authors

- **Identity header for upstream apps.** `kith serve` doesn't tell the app
  behind it which phone sent a request. Planned: an optional header with the
  phone's id (removing any the browser sent). Apps embedding `kith-server`
  already get it.
- **A CORS layer in `kith-server`** that allows exactly the calling app's
  origin (`ClientInfo::from`), so backends needn't configure CORS by hand.
- **Exposed hosts**: a server exposes other things on its machine (a dev
  server's port) at `<label>-<app id>.alt`, a site of its own, for the
  app's pages to frame
  ([design.md](design.md#exposed-hosts)). In order:
  1. ~~the hostname, the stream header and `Welcome` field, and
     `KithServer::expose` with raw TCP targets~~ (built; the tunnel routes
     them, no window loads them);
  2. ~~the `Sec-Fetch-Site` check in `kith-server`, before any shell
     frames an exposed host~~ (built: `cross_site_guard`; `kith serve`'s
     comes with step 4, as it can't expose anything before);
  3. ~~framing: `frame_allowed`, the extension's two rules, WebKit's rule
     list and navigation checks, clearing exposed hosts' data with the
     app~~ (built; check 15). WebKit's rule list is untried on macOS 14
     and 15: where it doesn't compile, exposed frames stay refused;
  4. HTTP handling for targets (`Host` and `Origin` rewriting, framing
     headers removed) and `kith serve --expose`, with the cross-site check
     in front of `kith serve`'s upstream.

  Later: from a signed app's default backend.
- **npm package for [`web/kith.d.ts`](../web/kith.d.ts)**, so apps don't
  have to copy it.
- Running `kith serve` as a background service could be easier.
- Rotating a server's key, and moving a phone's identity to a new phone,
  aren't supported (pairing the new phone works). Neither is rotating a
  publisher key: a new key is a new app.

## Signed apps and backends

- **Sharing from your own machine** (`kith share`): an app onto your
  phone by scanning a code, and updated by running the same command
  again. Signed apps with the computer as their source, over iroh,
  behind an install secret; with `--upstream`, its default backend too
  ([design.md](design.md#sharing-from-your-own-machine)). The
  computer's side and the phones' are built; `--upstream` is next, after
  the default backend.
- **A default backend for signed apps**: one server at the app's own
  origin, for data only, chosen by the user and switched from app info,
  so a signed app with one server needs no Kith API; links that carry
  pages and default backend in one
  ([design.md](design.md#the-default-backend-planned)).

- **Open-mode (dumbpipe) servers as backends.** Probably possible; they
  have no phone identity to derive.
- **Response headers from the manifest** (`Content-Security-Policy` and
  others).
- **Range requests to signed apps' files**, for media: Kith serves whole
  files only.
- **Large apps**: fetching files on first use instead of at install.
- **Moving an app between an iroh server and signed files** under the same
  key ([design.md](design.md#same-key-two-sources)). A `.kith` file whose
  key is a saved iroh app's is refused for now.
- **Sharing a `.kith` file to Kith** (`SEND`), besides opening it.

## Phone app

- **In-app QR scanner.** Adding an app needs the system camera app (which
  opens `kith://add` links) or pasting. A built-in scanner shouldn't depend
  on Google's barcode library, so phones without Google services keep
  working.
- **Browser features:** permission prompts (camera, microphone, location,
  notifications), downloads (the Mac app has them), Web Share, the colour picker, HTTP
  authentication, the long-press menu on links and images, element
  fullscreen.
- **32-bit ARM** (`armeabi-v7a`) isn't built; only `arm64-v8a` and
  `x86_64`.
- **No minification** (R8) of the app's code yet.
- UI strings are in the Kotlin code rather than in resources, so the app
  can't be translated yet.
- In dark mode, launching shows a light flash before the first frame.
- An app's icon isn't refreshed when the app changes the image but keeps
  its URL.
- Once the user has typed a name for an app, the manifest's name never
  replaces it, and there's no way to rename an app after adding it.
- After process death, a window's restored session can be up to 10 s
  behind (GeckoView saves session state at most every 10 s).
- Recovery after a server comes back waits for the tunnel's next background
  dial (up to 30 s apart). "Not paired" is only checked again on Try again,
  every four minutes while the offline screen is showing, or when the
  tunnel's three-minute cache runs out.
- The status pill covers a strip at the top of the page while shown.

## Known issues

- **Server restarts:** for about 2 s after a server restarts, page loads
  can fail, because the old server refuses the phone's immediate redial.
- **Unpaired peers make the server read its store.** Every connection is
  checked against the store (a file read with `FileStore`), including from
  phones that aren't paired. A cache and a cap on pairing connections are
  planned.
- Rare races: removing an app and adding it again quickly; a "last seen"
  time can be lost; an add link that was already used can be handled again
  when its task is restored from Recents after a reboot.

## Upstream

- **iroh on Android notices network changes late.** iroh's netwatch can't
  open a netlink socket in an Android app ("Permission denied"), so it never
  sees a default route and waits its full 5 s before telling QUIC about a
  network change. Kith's own watcher works around it (3 s or 8 s, see
  [design.md](design.md#connection-state)). A fix would read the default
  network from `ConnectivityManager`. Worth reporting.
- **iroh can fail to rebind after a network change** (`EADDRINUSE` when
  netwatch rebinds the same port), leaving that endpoint unable to send
  until the next major network change. Worth reporting; Kith could also
  replace an endpoint whose dials fail after a network change.
- dumbpipe accepts only one stream per connection, so open mode costs a
  QUIC connection per browser connection. Accepting several would be
  backwards compatible.

## Mac app

The agent, the per-app bundles and the windows' engine work
([design.md](design.md#the-mac-app)); missing for a first version:

- **In app windows:** the leave confirmation for leaves no tap started,
  a list of downloads, `window-controls-overlay` (WebKit has no
  `titlebar-area-*`).
- **Kith.app's UI:** removing a backend, updating a signed app from a link
  or file in Get Info, adding an unknown `.alt` app from a link.
- **Distribution:** releases are self-signed, not notarized (Gatekeeper
  asks on each download; see [releasing.md](releasing.md#the-mac-app)): a
  Developer ID and notarization would end that. An updater, Intel Macs
  (x86_64).
- **WebKit gaps:** six connections per host; no `setAppBadge` or Push API.

## Distribution

- **F-Droid** is blocked: GeckoView comes prebuilt from maven.mozilla.org,
  and it pulls in Google Play services libraries.
- **Release builds differ between macOS and Linux** in the Rust library's
  symbol order (same contents). Releases are built on x86_64 Linux; verify
  them there.

## Build and tests

- On NixOS, AGP's downloaded `aapt2` doesn't run (see
  [building.md](building.md#nixos)).
- Test gaps: the SOCKS server's handshake timeout, non-UTF-8 hostnames and
  commands other than `CONNECT`; a server whose phone stalls before sending
  the stream header or the pairing request.
- The `--network` suite has run only on the emulator, not over real
  networks (Wi-Fi to cellular handover, NAT traversal, relay paths).
