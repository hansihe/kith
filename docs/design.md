# Design

How Kith works and why. The wire format is in [protocol.md](protocol.md),
the page-facing API in [`web/kith.d.ts`](../web/kith.d.ts), and what isn't
built yet in [roadmap.md](roadmap.md).

```
 Phone (Kith app)                                       Server machine
┌──────────────────────────────────────────┐          ┌──────────────────────────┐
│ App window: GeckoView, http://<id>.alt   │          │ kith serve (or your own  │
│        │ every request to *.alt          │          │ app using kith-server)   │
│        ▼                                 │  iroh    │        │                 │
│ Built-in WebExtension: proxy to SOCKS5   │  QUIC    │        ▼                 │
│        ▼                                 │ ───────► │ 127.0.0.1:3000           │
│ Tunnel (Rust): SOCKS5 on 127.0.0.1,      │ direct   │ (or axum, no TCP port)   │
│ one iroh endpoint per server             │ or relay │                          │
└──────────────────────────────────────────┘          └──────────────────────────┘
```

The tunnel doesn't parse HTTP. Each browser TCP connection becomes one QUIC
stream carrying raw bytes, so request bodies, WebSockets, server-sent events
and streaming responses need no special handling. iroh encrypts and
authenticates both ends, so there is no TLS inside: the browser speaks plain
`http://`, and a Gecko pref makes those hosts secure contexts.

## Apps and origins

- **An app is one iroh endpoint**, loaded at `http://<endpoint id>.alt`. The
  id is written in z-base-32 (the encoding pkarr uses): 52 characters, which
  fits in a DNS label. Hex (64 characters) wouldn't.
- **`.alt`** is reserved by RFC 9476 for names that aren't resolved through
  DNS, so it can never become a real top-level domain. The suffix is part of
  every origin, so changing it would wipe all app data.
- The origin keys cookies, storage and service workers, so it comes from the
  server's identity:
  - Renaming an app doesn't wipe its data: the display name is never the
    hostname.
  - Two servers that both call themselves "notes" don't share storage.
  - A server with a new key is a different server and gets fresh storage.
- Users never see the hostname (there's no URL bar), so its length doesn't
  matter.
- **No brand label between the id and `.alt`.** Browsers treat an unknown
  top-level domain as a public suffix, so each `<id>.alt` is its own site.
  With `<id>.kith.alt`, every app would share the site `kith.alt`: apps could
  set each other's cookies and SameSite would stop separating them.
- **Or a signed app**: static files signed by a publisher key, at
  `http://<publisher key>.alt`. The phone fetches them from an https host
  or takes them from a `.kith` bundle file, verifies them and serves them
  itself (see [apps-and-backends.md](apps-and-backends.md#signed-apps)).
- **One app per endpoint.** The subdomain level is for an app's backends
  (`<backend id>.<app id>.alt`, see
  [apps-and-backends.md](apps-and-backends.md)), not for several apps under
  one key.

## Two server modes

The ALPN chosen when connecting picks the protocol, so one endpoint can offer
Kith's protocols next to other iroh protocols.

| | Open | Paired |
|---|---|---|
| Protocol | dumbpipe's (`DUMBPIPEV0`) | Kith's (`kith/0`; pairing on `kith-pair/0`) |
| Server | `dumbpipe listen-tcp --host 127.0.0.1:3000`, nothing from Kith | `kith serve`, or an app embedding `kith-server` |
| Who gets in | anyone who knows the endpoint id | phones on the server's allowed list |
| Connections | one QUIC connection per browser TCP connection (dumbpipe accepts one stream per connection) | one long-lived connection per app, a stream per browser connection |
| Phone's identity for the app | not used | verified, per request (`ClientInfo`) |
| Use | demos, a LAN, things that are fine to be public | anything with users |

### Adding an app

`kith://add?ticket=<ticket>[&invite=<token>]`, as a QR code (the system
camera opens Kith) or pasted into the app. The app also accepts a bare
endpoint ticket (what `dumbpipe` prints), an endpoint id or an `<id>.alt`
host.

By default the ticket carries the endpoint id and relay URL only, so the
code stays small and a shared link doesn't reveal the server's LAN, VPN or
IPv6 addresses. The phone comes in through the relay and moves to a direct
path from there, so adding an app this way needs internet. `--full`
(`LinkStyle::Full`) adds the direct addresses, for phones on the same
network without internet.

With an invite, the phone pairs first. Without one, it offers both `kith/0`
and `DUMBPIPEV0` in one connection attempt and the server picks; what it
picked is remembered.

Before adding, the app shows the name (editable) and a short fingerprint of
the endpoint id, and probes the server when there is no invite.

### Paired mode

1. **Invites.** `kith serve invite` (or `KithServer::invite`) makes a link
   with a one-time token. The phone presents it on its first connection and
   the server adds the phone's identity to its allowed list. After that the
   phone just connects; iroh authenticates both ends on every connection.
   Removing a phone from the list revokes it, and the list shows the
   operator who has access. Invites default to one use and one day.
2. **A separate phone identity per server**, derived from one master secret
   and the server's endpoint id, so servers can't tell they are talking to
   the same phone.
3. **The phone's identity for the app.** Apps that embed `kith-server` get
   it as a typed value with each stream (`ClientInfo`, also axum
   `ConnectInfo`). `kith serve` in front of a plain HTTP app doesn't pass it
   on: the upstream app only sees connections from `kith serve`. An identity
   header for upstream apps is on the [roadmap](roadmap.md).

### Phone identity

An iroh endpoint has one key, so a separate identity per server means one
endpoint per server on the phone. Each is created when its app is first
used and closed after five minutes without open streams. The phone only
connects out, so its endpoints never need to be reachable.

The master secret is 32 random bytes, generated on first run and stored
encrypted (AES-GCM) with a key in the Android Keystore. It is excluded from
backups and device transfer, since the Keystore key can't be restored; the
app list and site data are excluded too, as they would point at pairings
that no longer exist. Clearing Kith's data or uninstalling it means pairing
with every server again.

## The tunnel (phone side)

`tunnel-core`, wrapped for Android by `tunnel-ffi` (uniffi). It runs a
SOCKS5 server on 127.0.0.1 that accepts only `CONNECT` to a domain name,
with a random username and password that only the extension knows, and an
`IrohConnector` that maps `<id>.alt` to an endpoint id. Only hosts that were
added are dialled. In front of it, `AppRouter` answers a signed app's
`<key>.alt` from `SignedApps`, a small HTTP server over the files on the
phone, and sends everything else (its backends too) to iroh.

### Connection state

Each server has a state, which the app shows (status pill, list) and pages
see as `window.kith.connection`:

| State | Meaning |
|---|---|
| `Idle` | No connection and nothing failing: not used yet, or closed after five minutes without open streams. The next request dials. |
| `Connecting` | A dial is in flight, or a lost connection is being dialled again. Requests wait for it. |
| `Connected { path, rtt }` | `path` is `Direct` or `Relay` (the selected path), published again when it changes. |
| `Unreachable { since, error }` | The last dial failed: no answer within 15 s, no path, or a connection that kept closing right after it opened. |
| `NotPaired { since }` | The server answered and refused this phone, at connect or by closing a live connection. |

- **Fail fast.** While a server is `Unreachable`, new requests fail at once
  ("host unreachable") instead of each waiting for a dial. A background
  dialler tries again after 2 s, doubling to 30 s, at once on a network
  change, and when the app asks (`retry`: Try again, a window coming to the
  foreground). It stops after five minutes without use; the next request
  then dials itself. `NotPaired` fails requests at once for three minutes,
  or until `retry` or pairing again.
- **Dead connections.** A watcher closes a paired-mode connection and dials
  again when its selected path hears nothing for 8 s (iroh and the server
  send keep-alives every 5 s, so a working path is never that quiet), or
  when a new stream isn't acknowledged within 3 s (or three round trips).
  iroh's own limits are 15 s for a direct path and 30 s for the connection,
  which kept a crashed server looking alive and left streams on a lost path
  stuck. The cost: a stream survives a gap of at most 8 s.
- **Short-lived connections.** A connection that ends within 10 s of being
  established is dialled again at once the first time (a server restart
  looks like this); from the second in a row the server counts as
  unreachable and gets the backoff, so a server that accepts and then drops
  the phone isn't redialled in a tight loop.
- **Remembered direct addresses.** When a connection's selected path is
  direct, up to four of its IP addresses are saved per server
  (`direct-addrs` in the app's no-backup storage) and given to the next dial
  as hints, next to the relay URL. A phone that starts fresh then connects
  directly in milliseconds instead of going through the relay first, and
  links stay short. They help where a cold direct dial gets through (same
  LAN, a VPN, IPv6 without a stateful firewall); behind NAT the relay still
  goes first.
- **Generation.** Each new paired-mode connection to a server increments its
  generation; moving between direct and relay paths doesn't. Whenever the
  state stops being `Connected` or the generation changes, the connection
  before has been closed already, so every stream on it has failed by the
  time anyone hears about the change.
- **Network changes.** The app passes Android's default-network changes to
  every open endpoint (`Endpoint::network_change`) and to the background
  dialler.
- **Timeouts.** Dials give up after 15 s (iroh alone keeps trying for about
  a minute); the SOCKS `CONNECT` as a whole after 30 s.

Open-mode servers have a connection per stream, so their `Connected` is a
snapshot of the last connection and their generation stays 0.

## The built-in extension

`extension/` is bundled in the APK and installed with
`WebExtensionController.ensureBuiltIn`. It talks to the app over native
messaging.

- **Proxying.** `proxy.onRequest` sends every `*://*.alt/*` request to the
  tunnel's SOCKS5 proxy with `proxyDNS`, so `.alt` names never reach DNS.
  Everything else goes direct.
- **Fail closed.** Until the app has sent its config (proxy port,
  credentials, prefs), `.alt` requests wait up to 10 s and then go to a dead
  proxy (port 1). An exception in the filter does the same. A request to
  `.alt` must never fall through to a direct connection.
- **Cross-app refusal.** The tunnel attaches the phone's identity for an app
  to every stream to it, so only that app's own pages may send it requests.
  An app is one site: `<X>.alt` and its backends `<B>.<X>.alt`. A request to
  either goes out only if its top-level document is on that site (for
  workers and service workers, their own origin). Backend hosts are never
  documents: not top level, not in frames. Top-level
  loads are allowed unless another page started them; requests without a
  document only from Gecko itself (the app's manifest and icon fetches).
  Requests from another app's pages, its frames or workers, or a page
  outside `.alt` are refused, redirects included. It's checked twice:
  `webRequest.onBeforeRequest` cancels, and the proxy filter sends refused
  requests to the dead proxy (in GeckoView 158 the proxy filter alone missed
  some redirects that a service worker passed on). App windows also refuse
  to show another app in a frame.
- **`window.kith`.** The app pushes every host's connection state and each
  app's backends. For each app's origin, a `contentScripts.register` entry
  carries the app's current view (its own connection and its backends) into
  a `document_start` content script (`page.js`) that builds `window.kith` in
  the page's compartment; live updates arrive over a port.
  `kith.addBackend(link)` goes from the page through the background script
  to the app, which asks the user in the app's window (only while it is
  visible, one request per app at a time) and answers after the new
  backend's state has gone out. See [web-apps.md](web-apps.md).
- **Prefs.** GeckoView has no API for arbitrary prefs, so a privileged
  experiment API (`kithPrefs`, allowed for built-in extensions only) sets
  the prefs below. It accepts only those four names.

### Gecko prefs

| Pref | Value | Why |
|---|---|---|
| `dom.securecontext.allowlist` | every saved app's host, comma-separated | Makes `http://<id>.alt` a secure context (service workers, WebCrypto, `Secure` cookies). Exact host match, no wildcards; re-read on change, so no restart. Prefs persist in the profile, so the app always sends the full list. |
| `security.warn_submit_secure_to_insecure` | `false` | Gecko's insecure-form warning ignores the allowlist, so it would show for every form an app posts to its own origin. |
| `browser.fixup.fallback-to-https` | `false` | When an http load is refused (e.g. not paired), Gecko would try `https://<id>.alt`, which doesn't exist. |
| `network.http.max-persistent-connections-per-server` | `32` | Through a SOCKS proxy the per-host limit applies (6 by default), so a few long-lived streams (EventSource, long polls) would hold up an app's other requests. Each connection is a cheap stream here. |

GeckoView 158 is the minimum: it is the first release with the fix for bug
1918915 (mixed-content upgrades on allowlisted hosts broke images). The
runtime is created with `allowInsecureConnections(ALLOW_ALL)` so `http://` is
never upgraded.

## The phone app

### App list

Native UI (Compose), not a page in Gecko. Each entry shows the app's name,
icon and status or "last seen". Saved apps live in `files/apps.json`
(without their invites) with each app's cached manifest and icons, so the
list works offline. Long-press or ⋮ gives the app's menu: Connection, App
info, Show navigation bar, Add to home screen, Clear data, Remove.

Names: the name the user typed when adding (if they changed the default),
else the manifest's `name`, else `short_name`, else "App" plus a
fingerprint of the endpoint id. Without a manifest icon, the app gets a
generated monogram.

Removing an app deletes its entry and icons, clears the origin's data
(`StorageController.clearDataFromHost`), sends the extension the new host
list, disables its pinned shortcuts (Android can't remove them) and drops
its recent one.

### App windows

- **One window per app**, in its own task (`documentLaunchMode=
  "intoExisting"`, keyed by `kith-app://<host>`), so each app is a separate
  card in Recents with the app's name, icon and theme colour. Opening the
  app again, from the list or a shortcut, returns to that task.
- **The window never leaves the app's origin**, which is what makes having
  no URL bar safe. Links to other `.alt` apps open that app's window; an
  unknown `.alt` host offers to add it; `.alt` URLs with any scheme but
  `http` are dropped. Links to anything else (https sites, `mailto:`,
  `tel:`, other apps' schemes) are handed to Android, which opens the
  default browser or the app that handles them. Schemes that would reach
  Kith's own files or pick a component (`file:`, `content:`, `intent:`,
  `android-app:` and similar) are never handed out.
- **Chrome** follows the manifest's `display_override` (first supported
  mode) or `display`:

  | Display | What the window shows |
  |---|---|
  | `fullscreen` | nothing; system bars hidden (a swipe shows them) |
  | `standalone` | nothing; the app handles navigation |
  | `minimal-ui` | a bar: back, forward, reload, title, status dot, menu |
  | `browser` (the default) | same as `minimal-ui` (there's no URL bar) |

  So an app without a manifest gets the bar, and an app served through
  dumbpipe that was never built for Kith (a router page, Jupyter) gets
  navigation. The user can override it per app ("Show navigation bar"). In
  `standalone` and `fullscreen`, the app's menu is in the connection sheet,
  reached from the status pill or the list's menu.
- `theme_color` colours the status bar area and the bar; `background_color`
  is behind the connecting and offline screens and the navigation bar
  area. `orientation` is honoured. The window is edge to edge and pads the
  page for system bars, cutout and keyboard.
- System back goes back in the page's history; at its start it shows the
  list.
- The window survives configuration changes without reloading, and reopens
  its session when Android kills the content process or the app's process
  in the background.

### Manifests

Kith reads the web app manifest two ways, both through the tunnel: Gecko
reports the manifest of every page it loads (`onWebAppManifest`), and Kith
fetches it itself (`GET /`, the first `<link rel="manifest">`, then the
manifest and its icons) when an app is added, when Gecko's version changes
and once per app per process. The second path is needed because Gecko's
processed manifest drops `display_override`. What Kith uses and how it
validates it is in [web-apps.md](web-apps.md#manifests).

### Shortcuts

- **Pinned shortcuts** (Add to home screen) open the app's window directly.
  Their icons are adaptive: the maskable icon, else the "any" icon on
  `background_color`, else the monogram.
- **Recent apps** are dynamic shortcuts, shown on long-press of Kith's icon.
- Label or icon changes update both. A removed app's pinned shortcut is
  disabled ("Removed from Kith"); a stale launch shows "This app was
  removed". Adding the app again re-enables it.

### Connecting and offline

A typical server is a laptop or a home machine, so the server being offline
is the normal case.

- **Loading doesn't wait for a connection.** An app with a service worker
  can render from cache while its server is offline. The page loads at once;
  a "Connecting to X…" screen (icon on `background_color`) appears only if
  nothing has painted after 500 ms, and says "Can't reach" or "not paired"
  straight away if the tunnel already knows.
- **The main document fails:** Kith's offline screen replaces Gecko's error
  page, with the reason, last seen and "Try again". The tunnel's background
  dialler is the only retry loop; the window reloads when the state is
  `Connected` again. While the offline screen is in the foreground it keeps
  the server in use so the dialler doesn't stop. If the server answers but
  the page still fails (e.g. the upstream app is down), the window reloads
  after 5 s, doubling to 60 s.
- **App already open:** a pill ("Reconnecting…", "Offline · last seen …",
  "Not paired") shows after a problem has lasted 1.5 s; the bar shows a dot.
  Relayed but working is not a problem and shows nothing. Tapping the pill
  opens the connection sheet: status, path and round trip, last seen, Retry
  and Reload.
- **Last seen** is saved in `apps.json` at most every 15 s, and every five
  minutes while connected.

### Web features

Provided: `alert`/`confirm`/`prompt`, `<select>`, date and time inputs,
before-unload and repost confirmations, the file picker (picked files are
copied into the cache, as Fenix does), and popups (which follow the
window's navigation rule). Not provided yet: permission prompts (camera,
microphone, location, notifications), downloads, Web Share, colour picker,
HTTP authentication, saved logins and autofill, the long-press menu on links
and images, and element fullscreen. See [roadmap.md](roadmap.md).

## Server side

### kith-server

The SDK an app embeds (see [its README](../crates/kith-server/README.md)).

- **Plugs into the app's own iroh endpoint** as two protocol handlers
  (`kith/0`, `kith-pair/0`), so the app can run other iroh protocols on the
  same endpoint.
- **Serves axum directly** (`KithListener` is an `axum::serve::Listener`),
  with no local TCP port, and the phone's verified id as connect info. Or
  `proxy_to_tcp` forwards each stream to a local port.
- **The app can decide who gets in.** `Hooks::authorize` is asked before the
  store for every connection; `Hooks::paired` is called when a phone
  redeems an invite, e.g. to link it to a user account.
- **Removing a phone** (`KithServer::remove_client`) closes its live
  connections with "not paired". A removal through the store from another
  process takes effect at `KithServer::revalidate`, which `kith serve` runs
  every 3 s.

### Persistence

| Data | Side | Notes |
|---|---|---|
| Server secret key | server | **The key is the origin.** Lose or replace it and every phone sees a new app with empty storage and no pairing. `load_or_create_secret_key` writes it owner-only and never overwrites it. |
| Allowed phones | server | id, label, added, last seen |
| Invites | server | token hash (not the token), label, expiry, uses left; redeeming is one atomic check-and-consume; deleted a week after they expire or are used up |
| Phone master secret | phone | encrypted with an Android Keystore key, not backed up; per-server identities are derived from it |
| App list, manifests, icons, direct addresses, last seen | phone | app-private storage, not backed up |

The `Store` trait has an in-memory version (tests) and a JSON file version
(`FileStore`, the default). `FileStore` takes a lock and reads the file for
every operation, and writes changes to a temporary file that it renames into
place, so `kith serve invite` (a separate process) can add invites while
`kith serve` runs. Apps with a database can implement `Store` themselves.

Out of scope for now: rotating a server's key, and moving a phone's identity
to a new phone (pairing the new phone works).

### kith serve

`kith serve` is `kith-server` with `proxy_to_tcp` and a `FileStore` in one
state directory:

| File | What |
|---|---|
| `secret.key` | the server's key (its identity and the apps' origin) |
| `store.json` | allowed phones and invites |
| `addr` | the server's current address as a ticket, kept up to date so `kith serve invite` can print a link |

It uses n0's public relays and address lookup (iroh's `presets::N0`), as
does the phone.
