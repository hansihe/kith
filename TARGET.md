# Target state

The project is called **Kith** ("kith and kin": apps from people you know).
It's built on iroh but doesn't use the name, which is n0's brand.

Where we're heading, as agreed on 2026-10-19. Not all of it is built; the
[last section](#sequence) says what comes when. [brief.md](brief.md) has the
original design and [e2e/FINDINGS.md](e2e/FINDINGS.md) has what has been
proven so far.

## Apps and origins

- **An app is one iroh endpoint**, loaded at `http://<endpoint id>.alt`. The
  id is written in z-base-32, the encoding pkarr uses: 52 characters, which
  fits a DNS label. Hex (64 characters) wouldn't.
- **`.alt`** is reserved by RFC 9476 for names that aren't resolved through
  DNS, so it can never become a real top-level domain (a made-up suffix
  could, through ICANN's new application rounds). The suffix is part of every
  origin, so changing it later would wipe all app data.
- The origin keys cookies, storage and service workers, so it has to come from
  the server's identity:
  - Renaming an app must not wipe its data, so the display name is never the
    hostname.
  - Two servers that both call themselves "notes" must not share storage.
  - A server with a new key is a different server, and gets fresh storage.
- Users never see the hostname (there's no URL bar), so its length doesn't
  matter. Hosts are added to `dom.securecontext.allowlist` at runtime.
- **No brand label between the id and `.alt`.** Browsers treat an unknown
  top-level domain as a public suffix, so each `<id>.alt` is its own site.
  With `<id>.kith.alt`, every app would share the site `kith.alt`, so apps
  could set each other's cookies and SameSite would stop separating them.
- **One app per node.** Follow-up: subdomains of a node
  (`notes.<id>.alt`, `chat.<id>.alt`) as separate origins under one key,
  all within the node's own site.
  Our protocol's stream header leaves room for this.

## Two server modes

The protocol is chosen by ALPN when connecting, so one server can offer both.

| | Open | Paired |
|---|---|---|
| Protocol | dumbpipe's (`DUMBPIPEV0`) | ours (`kith/0`, pairing on `kith-pair/0`) |
| Server | `dumbpipe listen-tcp --host localhost:3000`, nothing from us | our Rust crate, or `kith serve` wrapping it |
| Who gets in | anyone with the endpoint id | phones on the server's allowed list |
| Connections | one QUIC connection per browser TCP connection (dumbpipe accepts one stream per connection) | one long-lived connection, a stream per browser connection |
| Use | demos, LAN, things that are fine to be public | anything with users |

**Paired mode** adds three things on top of a bare ticket:

1. **Invites.** `kith serve invite` prints a QR code with the endpoint id,
   its relay URL and a one-time token. The phone presents the token on its first connection and
   the server adds the phone's identity to its allowed list. After that the
   phone just connects; iroh authenticates both ends on every connection.
   Revoking a phone means removing it from the list. The explicit list is a
   feature in its own right: the operator can see who has access.
2. **A separate phone identity per server**, derived from one master secret
   plus the server's endpoint id, so servers can't tell they're talking to the
   same phone.
3. **The phone's identity for the app.** Apps using the crate get it as a
   typed value on each request; `kith serve` in front of a plain HTTP app
   can add an `Iroh-Client-Id` header (removing any the browser sent). This
   one is optional.

**Adding an app:** `kith://add?ticket=<ticket>[&invite=<token>]`, as a QR
code or pasted. The ticket carries the endpoint id and relay URL only, so the
code stays small and a shared link doesn't reveal the server's LAN, VPN or
IPv6 addresses; the phone comes in through the relay and moves to a direct
path from there, so adding an app needs internet. Direct addresses go in on
request (`--full`, `LinkStyle::Full`), for phones on the same network
without internet. With an invite we pair; without one the phone offers both
`kith/0` and `DUMBPIPEV0` in a single connection attempt and the server picks.
A bare dumbpipe ticket pastes too.

### Paired-mode protocol

- **Pairing (`kith-pair/0`):** one stream. The phone sends the invite token;
  the server checks and consumes it in one atomic step, adds the phone's id to
  the allowed list, and replies OK or the reason it failed.
- **Normal traffic (`kith/0`):** one long-lived connection per app.
  - An allowed phone gets a short welcome message (protocol version; later,
    the app names for subdomains). The phone treats the connection as ready
    only once it arrives, which costs one round trip per connection, not per
    request.
  - A phone that isn't allowed has the connection closed with a specific
    error code, so the app can say "not paired".
  - Each browser connection is one stream: a small header (version, optional
    app name reserved for subdomains), then raw bytes.
- Keeping pairing on its own ALPN means `kith/0` never deals with phones that
  aren't allowed yet.

### Phone identity

An iroh endpoint has one key, so a separate identity per server means **one
endpoint per server on the phone**. Each is created while its app is open or
loading and shut down after it has been idle a while; the phone only connects
out, so its endpoints never need to be reachable. Keys are derived from the
phone's master secret and the server's endpoint id.

## Rust crates

- `kith-proto`: ALPNs, stream header, welcome message, invite token, add-link
  format. Shared by both sides.
- `kith-server` (the SDK, below).
- Client side in `tunnel-core`: paired mode in `IrohConnector` (one cached
  connection per app, reconnecting) and `pair()`.
- `kith` CLI: `kith serve --upstream 127.0.0.1:3000 --state ./state
  [--invite]` (`--invite` prints one at startup; invites are valid for a day
  unless `--expires` says otherwise, e.g. `never`),
  `kith serve invite [--label] [--expires] [--uses] [--full] [--qr [--light]]`, `kith serve clients`, `kith serve remove`, and `kith socks --add <link> --identity <file>`.

The ALPNs and the link scheme are constants in `kith-proto`, so they are a
one-line change until the first release. The Android application id is
`com.bukholm.kith`.

### kith-server (paired mode, server side)

- **Plugs into the app's own iroh endpoint** as a protocol handler, so an app
  can run other iroh protocols on the same node.
- **Feeds connections straight to axum/hyper**, with no local TCP port. The
  phone's verified identity is available per request. (Check that axum 0.8's
  `Listener` trait allows this.)
- **The app decides who gets in.** The crate asks it to approve new phone
  identities and tells it when an invite is used, so it can link the phone to
  its own user account. The built-in allowed list is the default.
- **Persistence:**

  | Data | Side | Notes |
  |---|---|---|
  | Server secret key | server | **The key is the origin.** Lose or rotate it and every phone sees a new app with empty storage and no pairing. The crate must make storing it hard to forget. |
  | Allowed phones | server | id, label, added, last seen |
  | Invites | server | token hash (not the token), expiry, uses left; redeeming is one atomic check-and-consume; deleted a week after they expire or are used up |
  | Phone master secret | phone | encrypted with the Android Keystore; per-server identities are derived from it |
  | App list, cached manifests | phone | ordinary app storage |

  A small storage trait with an in-memory version (tests) and a JSON file
  version (default). Apps with a database implement their own. The file
  version does a locked read-modify-write per operation, so `kith serve
  invite` (a separate process) can add invites while the server runs.
- `load_or_create_secret_key(path)`: writes the key file readable only by
  its owner.
- **Invite QR rendering** in the crate if it's trivial, for TUIs.
- **Out of scope for now:** server key rotation; moving a phone's identity to
  a new phone (re-pairing works; moving the master secret is a future option).

## Phone app

### App list (home screen)

Native UI, not a page in Gecko.

- Each entry: name, icon, status or "last seen".
- Name, icon and colours come from the app's web app manifest, fetched over
  the tunnel when the app is added and cached so the list works offline. Fall
  back to "App" plus the fingerprint and an icon generated from the endpoint
  id. A name the user typed when adding the app beats the manifest's.
- Adding: from a QR code scanned by the system camera (the link opens us),
  or pasted. An in-app scanner is optional; avoid Google's barcode library so
  phones without Google services work.
- Confirm before adding: name plus a short fingerprint of the endpoint id.
- Removing: delete the entry, clear the origin's data
  (`StorageController.clearDataFromHost`) and rebuild the allowlist. Prefs
  persist, so we always send the full host list.

### Home screen shortcuts

- Pinned shortcuts (`ShortcutManager.requestPinShortcut`) with the manifest
  icon, plus recently used apps on long-press of our icon.
- Each app opens as its own task (`FLAG_ACTIVITY_NEW_DOCUMENT`) with
  `setTaskDescription(name, icon, colour)`, so it's a separate card in
  Recents.
- Not a separately installed app (that would mean an APK per app). Most
  launchers badge pinned shortcuts with our icon.
- Removing an app disables its pinned shortcuts (Android can't remove them)
  and drops its recent one; a stale launch shows "This app was removed".

### Chrome

Apps choose with the manifest's standard `display` member (and
`display_override` for fallbacks):

| `display` | What we show |
|---|---|
| `fullscreen` | nothing; system bars hidden too |
| `standalone` | nothing; the app handles navigation |
| `minimal-ui` | a slim bar: back, forward, reload, title, status, menu |
| `browser` | same as `minimal-ui` (we don't offer a URL bar) |

- The spec's default is `browser`, so **an app without a manifest gets the
  bar** and an app that declares `standalone` gets the whole screen. Something
  served through dumbpipe that was never built for us (a router page, Jupyter)
  gets navigation.
- The user can override it per app ("Show navigation bar").
- **The window never leaves the app's origin.** That's what makes no URL bar
  safe. Links to normal sites open in the default browser; links to another
  installed `.alt` app open that app; an unknown `.alt` host offers to add
  it. This holds in every mode.
- **Nor do its requests.** The tunnel attaches the phone's identity for an
  app to every request to it, so only that app's own pages (and its
  workers) may send it any: requests from another app's page, its frames
  or workers, or a page outside `.alt`, are refused, redirects included.
- Status bar colour from `theme_color`; handle edge-to-edge insets.
- System back goes back in the page's history; at the start page it returns
  to the list.
- In `standalone`, the menu (reload, info, clear data, remove) lives in the
  status pill's sheet and on long-press in the list. The menu's
  "Connection" item opens the window with that sheet when there is no
  pill, i.e. when all is well.

Other manifest members we honour: `name`, `short_name`, `icons`,
`background_color` (connecting and offline screens), `start_url` (same
origin only), `scope` (stored, not enforced: the window never leaves the
origin anyway), `orientation`. Server settings (mode, identity header) live in the server's
config, not the manifest. We'd only add our own manifest section once an app
needs something the standard can't express.

### Connecting and offline

The other end being offline is the normal case, not an edge case: a typical
server is a laptop or home machine.

- **Don't make loading wait for a connection.** An app with a service worker
  can render from cache while its server is offline. So load the page at once,
  and only show "Connecting to X…" (icon on `background_color`) if nothing has
  painted after about 500 ms; if the tunnel already knows the server is
  unreachable or refuses this phone, it says that instead.
- **Main document fails:** our own offline screen instead of Gecko's error
  page, with name, icon, last seen, retry and automatic retry.
- **App already open:** a small pill while that app's connection is
  reconnecting or down, delayed so blips don't flash it. Tapping it shows the
  status (direct or relayed) and reload. Relayed but working isn't a
  problem: no pill.
- **Fail fast:** once a server is known to be unreachable, new requests fail
  immediately instead of each waiting for the 30 s CONNECT timeout.
- **Retry** with backoff, and at once on network change or when the app comes
  to the foreground. One loop: the tunnel's background dialling; windows
  follow its state and reload when the server is back.
- The Rust side reports connection state per server.
- Server side: make `kith serve` easy to run as a background service.

### Browser features we still have to provide

File picker (`PromptDelegate.onFilePrompt`), alert/confirm/prompt, permission
prompts (camera, microphone, location, notifications), downloads, the
long-press menu on links and images, and full-screen video.

## Sequence

1. **Phase 2, step 1: dumbpipe mode** (done, see FINDINGS): iroh connector,
   `kith socks --dumbpipe`, checks pass through iroh on desktop and phone.
2. **Design discussion: the crate and its storage**, before step 2.
3. **Phase 2, step 2: paired mode** (done; desktop 18/18, phone 20/20):
   our protocol, invites, per-server phone identities, `kith serve` and
   `kith serve invite`.
4. **Phase 3, first usable version** (done; phone suites 20/20 and a
   37-step scripted UI check): iroh in the app, app list, add by paste or
   link, endpoint-id origins, no chrome with outside links going to the
   default browser, web dialogs and file picker, offline and not-paired
   screens with retry.
5. **Manifests, chrome and shortcuts** (done; emulator suites 20/20 and a
   56-step scripted UI check): manifest name, icon, colours, `display`
   (bar, standalone, fullscreen) with a per-app "Show navigation bar",
   `start_url` and `orientation`, cached for offline; Recents task
   descriptions; pinned and recent shortcuts, disabled when an app is
   removed.
6. **Connection status** (done; emulator suites 20/20, `--ui` 56/56 and
   a scripted network check, `--network`): the tunnel tracks each
   server's state, remembers direct addresses and fails fast (part A);
   the pill, the bar's dot and the connection sheet in app windows, status
   and last seen on the list, one retry loop (the tunnel's) behind the
   offline screen (part B).
7. **Next**: in-app scanner, identity header.
8. **Later**: permission prompts, downloads, notifications.

Follow-ups: subdomain origins; upstream bug for the form-submission check
ignoring the allowlist; possibly an upstream `*.alt` suffix pref.
