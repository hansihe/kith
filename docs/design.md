# Design

How Kith works and why. The wire format is in [protocol.md](protocol.md),
the page-facing API in [`web/kith.d.ts`](../web/kith.d.ts), and what isn't
built yet in [roadmap.md](roadmap.md).

```
 Phone (Kith app)                                       Server machine
┌──────────────────────────────────────────┐          ┌──────────────────────────┐
│ App window: GeckoView, https://<id>.alt  │          │ kith serve (or your own  │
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
authenticates both ends; the tunnel still ends TLS towards the browser, with
a local CA only Kith's runtime trusts, so that every app is an ordinary
https origin ([TLS to `.alt` hosts](#tls-to-alt-hosts)). Servers never see
that TLS.

## Apps and origins

An app has one origin, `https://<app id>.alt`, and a source for its pages:

| Source | App id | Pages come from |
|---|---|---|
| an iroh server | the server's endpoint id | the server, through the tunnel |
| signed, https | the publisher's key | files a signed manifest lists, fetched over https and verified ([Signed apps](#signed-apps)) |
| signed, a file | the publisher's key | the same, from a `.kith` bundle opened on the phone |
| signed, shared | the publisher's key | the same, fetched over iroh from `kith share` on your computer ([Sharing from your own machine](#sharing-from-your-own-machine)) |

Its pages can also talk to **backends**: iroh servers the user added to
that app, each at `https://<backend id>.<app id>.alt` ([Backends](#backends)).
Its server can also expose other things on its machine for the pages to
frame, each at `https://<label>-<app id>.alt`, a site of its own
([Exposed hosts](#exposed-hosts)).

```
 Phone: one app
┌─────────────────────────────────────────────────┐
│ https://<app id>.alt          pages, from the    │◄── iroh server, or signed
│        │                     app's source       │    files fetched over https,
│        │ fetch / WebSocket                      │    or a local bundle
│        ├──► https://<B1>.<app id>.alt ───────────┼──► iroh server B1
│        └──► https://<B2>.<app id>.alt ───────────┼──► iroh server B2
└─────────────────────────────────────────────────┘
```

- **Ids** are Ed25519 public keys in z-base-32 (the encoding pkarr uses):
  52 characters, which fits in a DNS label. Hex (64 characters) wouldn't.
- **`.alt`** is reserved by RFC 9476 for names that aren't resolved through
  DNS, so it can never become a real top-level domain. The suffix is part of
  every origin, so changing it would wipe all app data.
- **The origin comes from a key**, the server's or the publisher's, because
  it keys cookies, storage and service workers:
  - Renaming an app doesn't wipe its data: the display name is never the
    hostname.
  - Two servers that both call themselves "notes" don't share storage.
  - A new key is a different app and gets fresh storage.
- **Deterministic, not random.** Hostnames follow from public ids, so they
  are the same on every phone: a backend can allowlist an app's `Origin`,
  and `Host` tells it its own id and which app is calling. Secrecy isn't
  needed, since the extension enforces who may reach a host.
- Users never see the hostname (there's no URL bar), so its length doesn't
  matter.
- **An app and its backends are one site.** Gecko treats an unknown
  top-level domain as a public suffix, so the site of
  `<backend id>.<app id>.alt` is `<app id>.alt`: inside an app, backend
  cookies are first-party and `SameSite` works normally; different apps are
  different sites. Backends are other origins, so requests to them need
  CORS.
- **No brand label between the id and `.alt`.** With `<id>.kith.alt`, every
  app would share the site `kith.alt`: apps could set each other's cookies
  and SameSite would stop separating them.
- **One app per key.** The subdomain level is for an app's backends, not
  for several apps under one key (`notes.<id>.alt` was reserved for that
  once, and dropped). Several apps from one server are several added apps.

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
host. Signed apps have their own links and files
([Adding a signed app](#adding-a-signed-app)).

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

- **For a server that is a backend of another app**, the key is derived
  from the master secret, the app's id and the backend's
  ([protocol.md](protocol.md#phone-keys)). A backend can't link the
  phone's identities across the apps that use it, or to the phone's
  identity for its own app. A phone that uses one server in two apps is two
  clients of it, paired separately.
- **For an app's own server**, the key is derived from the master secret
  and the server's id alone, so an iroh app's server is its first backend
  with nothing changed.

The master secret is 32 random bytes, generated on first run and stored
encrypted (AES-GCM) with a key in the Android Keystore. It is excluded from
backups and device transfer, since the Keystore key can't be restored; the
app list and site data are excluded too, as they would point at pairings
that no longer exist. Clearing Kith's data or uninstalling it means pairing
with every server again.

## Backends

An app's backends are iroh servers (paired or open mode) its pages use
besides its own source: for example a client built and published once by
CI, used with each user's own servers.

- **Per app.** The user adds a backend to one app. The same server added
  to two apps is two backends: separate hostnames, separate phone
  identities, separate pairings. One app has no way to use another app's
  backends, and there is no grant to share them.
- **An iroh app's own server** is listed with its backends but reached at
  the app origin, so its pages keep making same-origin requests.
- **Adding one**: from the app's menu (Servers, then Add server, with a
  `kith://add?ticket=…[&invite=…]` link) or from the page:
  `kith.addBackend(link)` opens a sheet in Kith's own UI ("Let *App*
  connect to *Server* as you?"). The page can't add one without the user
  confirming, and learns nothing unless they do. With an invite, the phone
  pairs with its identity for that app and backend.
- **Removing** a backend deletes its host's data on the phone; removing the
  app clears the whole site.
- **What the backend sees**: `Host: <backend id>.<app id>.alt`,
  `Origin: https://<app id>.alt`, and the app's id as `from` in the
  stream header ([protocol.md](protocol.md#normal-traffic-kith0)), which
  apps embedding `kith-server` get as `ClientInfo::from`. `from` is the
  phone's claim, trusted as far as the phone, and doesn't depend on the
  browser: it also holds for `kith socks` on a desktop, where no extension
  checks anything. Requests are cross-origin, so the backend answers CORS
  (`Access-Control-Allow-Origin: https://<app id>.alt`, with
  `-Allow-Credentials` for cookies) and preflights.
- **Cookies across the site.** Since the site is the unit, a backend can
  set cookies for `Domain=<app id>.alt` that the app and its other backends
  receive. Apps that add backends from parties they don't trust should use
  `__Host-` cookies or none; the phone's iroh identity already
  authenticates every request to a backend.
- **Pages** see the backends as `kith.backends`, each with its URL and a
  connection like the app's own ([web-apps.md](web-apps.md#other-servers-backends)).

### The default backend (planned)

Not built yet; see the [roadmap](roadmap.md). An app has at most one
server at its own origin. An iroh app's is its server. A signed app can
have one too: its **default backend**. Its pages then use it as an iroh
app's pages use their server (`fetch("/api/todos")`: same origin, no CORS,
no Kith API), and most apps need nothing else. Other backends stay on their
own hosts, for the apps that really use several servers.

| An app with | Default backend | Other backends |
|---|---|---|
| no backend | none | none |
| one server | yes | none |
| one server, and others the user adds | yes | `kith.addBackend` |
| only servers the user adds | none | `kith.addBackend` |

- **The app declares it**, in `kith.manifest`: `"backend": "optional"` or
  `"required"`. Without it the app has none, and Kith offers none. For a
  required one, Kith asks for a server's link when the app is added
  ("*App* needs a server"), and the window asks the same while there is
  none.
- **The user chooses it**, not the app. The add link can carry it
  (`&backend=<ticket>[&invite=<token>]`, [Links](#links)), app info has
  Server, then Change server (a link), and a link with a backend for an
  app the phone has asks "Switch *App* to *server*?". The decisions are
  `tunnel-ffi`'s, so Android and the Mac do the same.
- **At the app's origin, for data only.** For a request to a signed app's
  origin: listed files (`GET`, `HEAD`) come from the store and unlisted
  navigations get the `fallback`, as now; everything else goes to the
  default backend when its `Sec-Fetch-Dest` can't run code: `empty`
  (fetch, XHR, EventSource, beacons), `websocket`, `image`, `audio`,
  `video`, `track`, `font`. Documents, frames, scripts, workers,
  stylesheets, `object` and `embed`, and requests without Fetch Metadata,
  are refused (`404`). So everything that runs at the app's origin is
  still the publisher's signed code. The browser sets these headers, never
  the page. Kith adds `Vary: Sec-Fetch-Dest`, so the HTTP cache never
  gives a response fetched as data to a script, and `X-Content-Type-Options:
  nosniff`. A form post that navigates doesn't reach the backend; pages use
  fetch.
- **What it sees**: `Host: <app id>.alt` and same-origin requests, with
  `from` as any backend gets. The phone's identity for it is its identity
  for a backend ([Phone identity](#phone-identity)), and its cookies are
  the app origin's.
- **Switching** clears the app origin's cookies (the old server's would
  otherwise go to the new one), keeps local storage and IndexedDB (they're
  the signed code's), pairs with the new server through the link's invite
  and reloads the app's windows. Removing an optional one is the same
  without a new server.
- **Pages** see it as `kith.connection`, as an iroh app's pages see their
  server, and as `kith.server` (`id`, `name`, `connection`, or null), so a
  page can keep its caches per server. `kith.server` is an iroh app's own
  server too. Neither is on `kith.backends`.
- **Offline**: the pages load from the store, so no offline screen covers
  them. The window shows the connection as for an iroh app (the status
  pill on Android, the subtitle on the Mac), and pages get `offline` and
  `online`.
- **An iroh app** can't switch: its pages come from its server.

## Exposed hosts

Built except for `kith serve` (whose `--expose`, `Host` rewriting and
cross-site check are still to come, see the [roadmap](roadmap.md)): an
app's server can **expose**
other things running next to it, each at a host of its own, for the app's
pages to show in a frame: a dev server on a port of the machine, say, in
an app that runs coding agents there.

```
 Phone: one app's window
┌───────────────────────────────────────────────┐
│ https://<app id>.alt        the app's pages    │◄──┐
│   ┌───────────────────────────────────────┐   │   │  one connection,
│   │ <iframe>                              │   │   ├─ one phone identity:
│   │ https://<label>-<app id>.alt          │◄──┼───┘  the app's server
│   │ what the server exposed as <label>    │   │      ──► 127.0.0.1:5173
│   └───────────────────────────────────────┘   │
└───────────────────────────────────────────────┘
```

- **The host is `<label>-<app id>.alt`.** The label is 1 to 10 characters
  of `a-z0-9`: with the hyphen and the 52 characters of the id, that fills
  a DNS label (63). Ids have no hyphen, so the host's last 52 characters
  are the app and the rest the label. A page builds the URL from its own
  host and a label its server told it.
- **Another site.** `.alt` is a public suffix, so an exposed host shares
  nothing with the app or with the app's other exposed hosts: no cookies,
  no storage, no `window.kith`. What a server exposes is often code it
  didn't write (a project's dev server and its dependencies), and it
  should get no more of the app than any framed page gets.
- **The server decides, not the page and not the user.** It is the server
  the user already trusts with the app's origin, on the connection and with
  the phone identity the app has: no pairing, no sheet. The phone keeps no
  list of labels: a stream for `<label>-<app id>.alt` goes to the app's
  server with the label in its header
  ([protocol.md](protocol.md#exposed-hosts)), and the server
  resets it (code 4) when it exposes nothing by that name.
- **An iroh app's own server only**, at first, and only one that says it
  exposes hosts (`Welcome`): an older server would take the stream for one
  to the app itself. Open-mode servers have no stream header, so they
  expose nothing. A signed app's default backend can follow; other
  backends would need both ids in the host, which doesn't fit.
- **In `kith-server`**: `KithServer::expose(label, target)` and
  `unexpose(label)`, at any time. Streams for an exposed host go to its
  target: a local TCP port, by default as raw bytes, or the app's own
  listener (`ExposeTarget::Listener`), with the label in
  `ClientInfo::exposed`, for an app that serves it itself and wants to
  know the phone. Labels exposed elsewhere never reach the listener: an
  app that doesn't look at `exposed` would serve itself there, the
  confusion `Welcome`'s field avoids. For those, `cross_site_guard`
  takes the exposed host's own origin and the app's (whose pages may call
  it, not only frame it), and requests without `Origin`, as for backends:
  the frame's load is cross-site. The app's id comes from the request's
  `Host`, since streams don't carry the server's. Dev servers often refuse a `Host` they don't
  know and check `Origin` on WebSockets (Vite does both), and may forbid
  framing, so a target can ask for HTTP handling instead: `Host` and
  `Origin` rewritten to the target's, `X-Frame-Options` and CSP
  `frame-ancestors` removed from responses. That parsing is the server's;
  the tunnel passes bytes as for any host. `kith serve` gets `--expose
  <label>=<port>`.

### Framing

An exposed host is shown in a frame of its app's pages and nowhere else.
On the phone an app is one window that never leaves the app's origin, and
a frame is how apps want a preview anyway. Two rules, the tunnel's
(`tunnel-ffi`) for every shell:

1. **Only its app frames it.** `<label>-<X>.alt` loads as a frame in app
   `X`'s window, from a document of `X`'s origin (or of the exposed host
   itself, for its own frames). Never top level, never in another app's
   window, never from a framed page of another site.
2. **It reaches only itself.** A request made by an exposed host's
   document goes to that host or outside `.alt`: not to the app's origin,
   the app's backends or the app's other exposed hosts. A document counts
   as an exposed host's when it or any frame above it is on one, so the
   `about:blank`, `srcdoc`, `blob:` and `data:` frames it makes count
   too, as do its workers.

The second rule is the one that matters. A framed page's top-level
document is the app's, so the check that keeps apps apart (the target's
site is the top-level site) would pass its requests to the app's server,
and the tunnel would send them with the phone's identity: a request
forgery against a server that, in the example, can start agents on the
machine. Three layers refuse it:

- **The server**, which is the one to rely on: it works the same for
  every shell, and a page can't forge what it checks. `kith-server`'s
  `cross_site_guard` (axum middleware; `cross_site_refusal` without axum)
  refuses a request to the app's origin unless its `Sec-Fetch-Site` is
  `same-origin` or `none` (or absent: not a browser). The browser sends
  that header with every request, also those without an `Origin` (images,
  frames, no-cors fetches). A server used as a backend (`ClientInfo::from`)
  checks `Origin` instead, if there is one, against the app's, since
  WebKit calls the app's own requests to a backend `cross-site`. An app
  embedding `kith-server` applies it (the examples do); `kith serve`
  applies it in front of the upstream app once it can expose anything
  (with `--expose`), since it then parses requests anyway. Checking
  `Origin` on state-changing requests alone, as apps did before, isn't
  enough: a WebSocket handshake is a `GET`, and WebSockets have no CORS,
  so a framed page could talk to the app freely.
- **Gecko**: the extension's cross-app check
  ([The built-in extension](#the-built-in-extension)) has both rules. It
  has the requesting document and the frames above it for every request,
  so a request counts as an exposed host's when its document (a `blob:`
  URL's too) or any frame above it is on one. Those requests, and the
  frame's own load, go to the tunnel with the exposed host as their SOCKS
  username, which reaches that host alone (an app's username reaches its
  exposed hosts too, for the Mac).
- **WebKit**: a content rule list (`AppProcess.guardExposedFrames`)
  blocks requests to the app's origin and backends whose frame is on an
  exposed host (`if-frame-url`), and the navigation delegate
  (`AppWindow.exposedRefusal`) refuses exposed frames except from the
  app's own pages, and any navigation or `window.open` an exposed page
  starts to another `.alt` host (by the source frame's origin, which its
  `about:blank` and `srcdoc` frames share). The rule list is compiled in
  the background at launch; exposed frames are refused until it is in,
  and for good where WebKit can't compile it (only tried on macOS 26;
  macOS 14 and 15 have it untested). It sees a request's own frame, not
  the frames above it, so requests from an `about:blank`, `srcdoc`,
  `blob:`, `data:` or sandboxed frame inside an exposed one get past it,
  and it doesn't apply to WebSockets at all (macOS 26). Those arrive
  `cross-site`, and the server's check refuses them.

The device and desktop checks (check 15, [testing.md](testing.md))
send every kind of request from an exposed frame, its nested frames and
its workers at the app, with no server check in front: in Gecko none
arrive. On the Mac 15 of 21 ways are refused, and the other six (the
nested frames' requests and the page's WebSocket) arrive: the check
passes only if each is `cross-site`.

What is left, on the Mac only: such a nested frame can send a no-cors
`GET` (an image, say) to one of the app's other backends, which has
neither a shell rule nor an `Origin` to refuse it by, and can't read the
answer (backends shouldn't change anything on a `GET`); and an exposed
page's requests (not navigations) reach the app's other exposed hosts,
which the rule list can't tell from its own.

- **Cookies in a frame.** The exposed host is a third party in the app's
  window. Its storage is partitioned under the app's site, and its own
  `SameSite=Lax` and `Strict` cookies aren't sent, so a previewed app
  that logs in with such a cookie doesn't stay logged in. Cookies with
  `SameSite=None; Secure` work.
- **Removing the app** clears its exposed hosts' data with it: they are
  only ever third parties in its window, so what they store is
  partitioned under the app's site, and removing an app clears its whole
  site (`clearDataFromBaseDomain` on Android). The phone keeps no list
  of labels. On the Mac each app has its own data store, removed with
  its bundle.
- **Offline** and unknown labels are a failed frame load, which the app's
  page handles (it knows from its server what is exposed).

## Signed apps

A signed app is a directory of static files (a build output) with a
`kith.manifest` that lists each file's SHA-256, signed by the publisher's
key. The key is the app's id. Kith fetches the files, checks them, keeps
them on the phone and serves them itself. Pages then talk to iroh servers
as backends.

### The manifest

```
kith-manifest-v1 <publisher key> <signature>
{"version": 42, "fallback": "/index.html", "files": {"/index.html": {"sha256": "…"}}}
```

The format and its limits are in
[protocol.md](protocol.md#signed-app-manifests). Why it looks like this:

- **One file**, a header line then the JSON body, so there is no window
  where a manifest and a separate signature disagree (during a deploy, or
  in caches), and `cat` or a browser shows it as it is.
- **The signature covers the body's bytes**, every byte after the first
  `\n`. Verifying is: split, check the header, verify, and only then parse
  the JSON, so nothing needs a canonical form. The signature breaks if
  anything rewrites line endings; it's made after the build and served as
  is.
- **A context prefix** (`"kith-manifest-v1\0"`) in what is signed keeps a
  manifest signature from ever counting as something else signed by the
  same key (an iroh endpoint's TLS handshakes, its pkarr records), and
  versions the format.
- **The header carries the key**, so when an add link already gave it, a
  manifest with another key is refused before its body is read.
- **`version`** must increase: Kith never accepts one lower than or equal
  to the one it has.
- **`files`** lists every file the app may serve. **`fallback`** (optional)
  is served for navigations to unlisted paths, for client-side routing.
- **`source` and `bundle`** (optional) say where updates come from
  ([Sources](#sources)).
- **`backend`** (planned; optional): `"optional"` or `"required"`, whether
  the app takes a [default backend](#the-default-backend-planned).
- Name, icons, display mode and colours stay in the standard web app
  manifest, which Kith already reads. `kith.manifest` is only about
  identity and integrity.

### Serving

Kith doesn't proxy a signed app's pages to its source; it serves the
verified files from its store. In the tunnel, `AppRouter` answers
`<key>.alt` from `SignedApps`, a small HTTP server, instead of dialling. The
extension needs no change: it sends every `.alt` request to the tunnel
already.

- Only `GET` and `HEAD`; the query string is ignored when looking up a
  file. A path ending in `/` gets `index.html` in that directory.
- Responses carry `Content-Type` (from the file extension), `ETag` (the
  hash), `Cache-Control: no-cache` and `X-Content-Type-Options: nosniff`,
  so the browser's cache and service workers revalidate cheaply;
  `If-None-Match` gets a `304`. No range requests yet.
- Navigations (`Sec-Fetch-Mode: navigate`, or without Fetch Metadata an
  `Accept` with `text/html`) to unlisted paths get the `fallback`; other
  unlisted paths are 404 (planned: data requests go to the app's
  [default backend](#the-default-backend-planned), when it has one).
  `/kith.manifest` is the manifest, so a page can
  read its own version. The tunnel's own manifest fetch asks for the page
  as a navigation that isn't a document (`Sec-Fetch-Dest: empty`), so it
  gets the fallback but doesn't apply an update.
- The app works offline from the store, without a service worker. One
  that answers page loads from its own cache keeps updates from applying,
  since they apply when a page load reaches Kith
  ([web-apps.md](web-apps.md#signed-apps-no-server-for-the-pages)).

That's why https sources need no HTTP rewriting (`Host`, `Location`,
`Set-Cookie`): the page never talks to the static host, and Kith fetches
from it like a download.

### Sizes

Kith is for apps you chose to add, mostly your own, so it bounds what a
mistake costs rather than defending the phone's storage from a publisher:

- **Limited:** each file (256 MiB), the number of files (20,000), the
  manifest (4 MiB) and a bundle fetched from a source (1 GiB)
  ([protocol.md](protocol.md#signed-app-manifests)). A file is checked
  against its hash as it arrives, and a deflated bundle entry stops at
  the file limit, so a damaged or wrong file costs at most that much.
- **Not limited:** an app's total size. Within the limits above, an app
  can be very large (20,000 files of 256 MiB each), and adding it fills
  the phone's storage as any large download would. Remove the app to get
  the space back.
- **Memory:** a file is read whole before it is served (there are no
  range requests yet), and a bundle's list of entries is read whole when
  it is opened. A file of a few hundred MiB, such as a video, costs that
  much memory for each request for it.
- **Interrupted downloads:** a bundle or file being fetched goes to a
  `*.tmp` file in the app's directory of the store, removed when the fetch
  ends or fails; if the process is killed partway, it stays until the app
  is removed.

### Adding a signed app

```
kith://add?app=<publisher key>&src=<https base URL>
```

Kith fetches the manifest, requires its key to be the one in the link,
installs every listed file, and shows the add sheet with the name and icon
from the web app manifest, the key's fingerprint and the source's host. The
link is the trust anchor, as tickets are for iroh apps.

A `.kith` file has no link: its manifest's key is trusted on first use,
and the add sheet shows its fingerprint, version and file count. After that
the key is the app: a file signed by another key is another app. An app
from a file is saved as `kith://add?app=<key>`, which adds it on each start
from the store but can't install it: if the store is lost, only opening the
file again does.

### Links

Planned: one link names everything an app is made of, each part chosen
independently:

```
kith://add?app=<id>&src=<https base URL>                pages published on a static host
kith://add?app=<id>&share=<install secret>              pages shared from a computer
          …&backend=<ticket>[&invite=<token>]           and its default backend
```

- **Pages**: `src=`, `share=` ([Sharing from your own
  machine](#sharing-from-your-own-machine)), or none for an app
  from a file. An iroh app's link (`ticket=`) stays as it is: its server
  is its pages and its default backend at once.
- **The default backend** (`backend=`, an endpoint ticket, with an invite
  as in an iroh app's link): only for an app whose manifest takes one
  ([The default backend](#the-default-backend-planned)).
- **Adding is all or nothing**: an add whose invite is refused installs
  nothing. For an app the phone has, a link updates the pages from there
  ([Sources](#sources)) and offers to switch servers only if its backend
  is another server; a backend the phone is paired with already skips the
  invite, so a used one changes nothing.
- **Other backends** have no place in the link: the pages ask for them
  (`kith.addBackend`).

### Sources

- **A directory over https**: a base URL; the manifest is
  `<base>/kith.manifest` and each file `<base>/<path>`. `http://` is
  accepted on a loopback host only (for testing: `adb reverse` makes the
  computer's port the phone's). Redirects are followed: the hashes
  guarantee the bytes, so where they come from only matters for
  availability and privacy. TLS uses Mozilla's root store (webpki-roots),
  not the system's, so user-installed CAs don't count.
- **A bundle over https**: with `bundle` in the manifest, the source has
  the whole app as that one `.kith` file next to `kith.manifest`. That fits
  hosts with flat file lists, GitHub Releases foremost:
  `releases/latest/download/<name>` always answers with the newest
  release's file (and `latest` is the newest non-prerelease).
- **A file** on the phone ([Bundles](#bundles)): no source to check; a
  newer file of the app, opened later, updates it.
- **A computer, over iroh**: `kith share` serves the directory
  to phones with the install secret
  ([Sharing from your own machine](#sharing-from-your-own-machine)).

Which source a phone uses:

- It remembers one source per app (in the app's `source.json`): the add
  link's `src`, or none for an app from a file.
- **A manifest can name its source** (`source`), so an app from a file
  with a `source` updates from there, and a publisher can move hosting by
  shipping one version that names the new place, without sharing new
  links.
- A check asks at most two: the source the newest manifest declares, and
  the remembered one if it differs. The newest validly signed answer wins
  (the declared one on a tie), and the source that answered with a version
  at least as new as the app's becomes the remembered one. So a declared
  source takes over once it works, and a typo in `source` strands no one:
  the old source keeps answering, and the failure shows.
- **Escape hatch**: a link with the app's key and another `src`, or a
  `.kith` file, opened by the user for an app they have, updates it from
  there (`SignedApps::update_from`). The source given must answer with a
  manifest signed by the app's key, in a version no older than the
  phone's, and only then becomes the remembered one; one that doesn't
  changes nothing, not even the last check. (A mirror of an old release
  would otherwise hold the app back for good.)

### Updates

- **Installing** fetches every listed file before the app is added.
- **Checks** run when a top-level page of the app loads (at most hourly;
  every load for an app shared from a computer, one check at a time),
  on Try again, from Check for updates, and daily in the background
  ([on the phone](#updates-on-the-phone)).
- **A check is cheap**: it fetches only `kith.manifest`, with the `ETag`
  or `Last-Modified` of the last one it processed from that URL, so an
  unchanged manifest is a `304` without a body (GitHub release files,
  Pages, S3 and nginx all answer conditional requests). Validators are kept
  only once an answer is fully processed, so a failed download is retried,
  and aren't sent for a version above the app's newest (one whose files
  went missing).
- **Only a higher version downloads anything else**: from a directory, the
  files the phone lacks (files are stored by hash, so unchanged ones are
  kept); from a bundle source, the bundle, or with ranges only its new
  entries ([Ranges into a bundle](#ranges-into-a-bundle)). A bundle must
  hold the manifest the source served, byte for byte: one that doesn't is
  a release still uploading, which fails as "incomplete" and is tried
  again.
- **Staged, then applied**: the new version is used only when all its
  files are present and verified, from the next top-level page load
  (`Sec-Fetch-Dest: document`), not on a frame's or subresource's request.
  A check that a page load started applies at the load after. When a
  version is applied, files neither it nor a staged version lists are
  deleted. Hashed asset names (as bundlers emit) keep an open page working
  while its files are replaced.
- **Each check is recorded** in `source.json`: when, the result (up to
  date, staged, or failed: no answer, a release still uploading, something
  that isn't the app, no source), a warning when one source failed while
  another answered, and when a check last worked. The tunnel announces
  every change (a check, a version staged or applied) to the app
  (`Tunnel::set_signed_listener`).
- **Deploying**: upload the files first and `kith.manifest` last. A
  manifest that arrives early just fails until its files are there, and
  phones keep the version they have.

### Bundles

A `.kith` file is a zip, deflated or stored, with `kith.manifest` first
and each listed file at its path without the leading `/`
([protocol.md](protocol.md#signed-app-bundles)).

- **Files are looked up by the signed manifest's paths** and stored by
  hash, so entry names never become file system paths, and entries the
  manifest doesn't list are ignored.
- **`kith bundle <dir> <out.kith>`** packs a signed directory, checking
  every hash (so a file changed since `kith sign` is caught), reproducibly:
  no timestamps, the manifest's order.
- **Installing** (`SignedApps::add_bundle`) uses the same store and checks
  as an https source. For an app the phone has, from either source, a
  higher version is staged like an update (and the source stays); the same
  or a lower one changes nothing.

### Ranges into a bundle

A zip compresses each entry by itself and lists them at its end, so an
update needn't download the whole bundle (`tunnel_core::ranged`):

1. **The start**: `Range: bytes=0-65535` gives the file's length
   (`Content-Range`) and the manifest, which `kith bundle` writes first.
   Not a suffix range for the end (`bytes=-N`): GitHub's release files
   answer those with a `501`.
2. **The end**: the last 64 KiB, the end record and for most apps the
   whole list of entries; then the rest of the list if it is longer.
3. **The entries**: each spans from its local header to the next entry's
   (or the list), from the list alone. The manifest's entry and those of
   files the phone lacks are fetched, joined when at most 32 KiB apart, in
   at most 32 requests (the smallest gaps are joined first).

The pieces go into a sparse local copy that is then opened, compared with
the source's manifest and checked entry by entry like a whole download, so
a wrong range costs a failed update, never a wrong file. Later requests go
to the URL the first one was redirected to (a release's file, not
`latest`), and each answer must be a `206` of the same length and `ETag`.

The whole file is downloaded instead on a first install; when the first
answer is a `200` (it is kept); when the start, the end and the entries
would be over half the file; for a zip64 archive or one with bytes before
its first entry; and once when a range is answered otherwise (a capped
range, the file replaced meanwhile).

### Publishing

- **`kith sign <dir> --key <file>`** hashes a build output, writes
  `kith.manifest` and signs it; `--src <url>` writes `source` (so the add
  link's source is also where updates come from), `--bundle <name>` writes
  `bundle`. The key can come from the environment (`KITH_PUBLISHER_KEY`,
  hex), so a CI secret works as it is. A key file is made only with
  `--new-key`, so a mistyped path can't start a new app, and `kith sign`
  refuses a key inside the directory, symlinks out of it, and signing over
  a manifest of another key; hidden files (but `.well-known`) are left
  out. The version defaults to the Unix
  time in seconds, so every build is newer without keeping state. That is
  the time of signing, not of the code: signing an old commit again
  publishes it as the newest version. From CI, `--version` with the
  commit's time (`git log -1 --format=%ct`) keeps versions in commit
  order, so re-running an old workflow is refused by phones that have a
  newer one.
- **`kith manifest show <dir|url|file.kith>`** verifies and prints one.
- The key can be kept offline so that compromising the static host or CI
  alone can't ship code. Losing it means a new app: a new key is a new
  origin.
- [web-apps.md](web-apps.md#from-ci-as-github-releases) has a GitHub
  Actions workflow: build, sign, `kith bundle`, then a draft release with
  the bundle and `kith.manifest`, published once both are uploaded.

### Same key, two sources

An Ed25519 key can be both an iroh endpoint's key and a publisher key, and
the origin is the key in both cases. So an app could move from being served
by its iroh server to being a signed app (or back) and keep its origin and
storage. Kith doesn't offer that yet: a `.kith` file whose key is a saved
iroh app's is refused.

### Privacy

Each check tells the source's host the phone's IP address, at most once a
day per app from the background job, plus page loads. Publishers should
know their host sees this; users see the host in app info.

## Sharing from your own machine

Built, except `--upstream` (see the [roadmap](roadmap.md)). For an app
you just want on your phone: build it, run one command, scan the code. To update it, run
the same command again. With `--upstream`, the same command also serves
its [default backend](#the-default-backend-planned)
([With a backend](#with-a-backend)).

```
$ kith share ./dist
New app <app id>.
Signing key: kith-secret-key-…
  Anyone with this key can update the app on every device that has it.
  Without it you can never update the app: a new key is a new app.
  Saved in ~/.config/kith/keys/<app id>.key. Keep a copy in your password manager.
kith.toml has the app's id and install secret: commit it with the project.
Signed version 1764444000 (12 files, 340 KB). Scan to install or update:
█████████████████████████
…
kith://add?app=<app id>&share=<install secret>
✓ A device installed version 1764444000.
  Safe to stop (Ctrl+C), or scan the code on more devices.
```

It's a [signed app](#signed-apps) whose source is the computer running
`kith share`, reached over iroh. Signed apps already do the rest: the
key is the app and its origin, every run is a newer version, only changed
files are downloaded, and the phone serves the app itself, so the computer
can be off once the app is installed.

### Two secrets

| | What it allows | Default home |
|---|---|---|
| **Signing key** (the publisher key) | updating the app on every device that has it | the user's config directory, `keys/<app id>.key`, owner-only; printed once when made |
| **Install secret** | getting the app's files: installing it, and checking for updates | `kith.toml`, in the project |

- **The install secret keeps the source confidential.** The app's id isn't a
  secret: iroh's relays and address lookup see it, as do the phones that
  have the app. Without the secret, `kith share` answers nothing. Whoever
  can read the project can read the source anyway, so keeping the secret in
  `kith.toml` doesn't make it any less private than the source is. (A build
  that bakes in something the repository doesn't have is the exception:
  keep `kith.toml` out of a public repository then.)
- **The install secret is random**, 16 bytes as 26 characters of lowercase
  base32 (like an invite token), not derived from the signing key, so it
  can be changed without changing the app.
- **The signing key isn't in the project by default.** In the project, it
  would be committed by mistake, and `git clean -fdx` deletes it even when
  ignored. `kith.toml` may hold it (`signing-key`) for those who want one
  file; `kith share` then warns if git tracks the file.
- **The key is printed** with a prefix (`kith-secret-key-`) so that people,
  password managers and secret scanners can tell what it is.

### kith.toml

```toml
app = "<app id>"                  # the publisher key's public half
dir = "dist"                      # what to share
install-secret = "<install secret>"
# fallback = "/index.html"  # for page loads of other paths (client-side routing)
# signing-key = "kith-secret-key-…"  # optional; anyone with this file can update the app
```

- **Made on the first run**, with a new key. The only way to make a key is
  a `kith share` without a `kith.toml`, so a missing key can't silently
  start another app.
- **Later runs** find the key in this order: `--key <file>`,
  `KITH_PUBLISHER_KEY`, `signing-key`, the config directory, and otherwise
  ask for it (without echo, when there's a terminal; a key given there is
  then kept in the config directory). A key whose public half isn't `app`
  is refused.
- **On another machine**, cloning the project and pasting the key from the
  password manager is enough. Nothing about the devices is kept, so
  sharing to another device never changes `kith.toml`.

### Serving

- **The endpoint's key is the signing key**, so the app's id is also where
  its source is: the link needs no ticket, and the QR code is the same on
  every run. The phone finds the endpoint by address lookup, as it does a
  saved iroh app. This is the [same key, two sources](#same-key-two-sources)
  case; the manifest signature's context prefix keeps the two uses apart.
- **A protocol of its own** (ALPN `kith-share/0`): HTTP/1.1 on each QUIC
  stream, without TLS (iroh authenticates both ends and encrypts). It
  serves a directory source as https hosts do (`kith.manifest`, then
  files by path), so the phone's fetching, checks and conditional requests
  stay as they are and only the transport is new.
- **Every request carries the install secret** (`Authorization: Bearer
  <secret>`), compared in constant time; without it, `403`. The connection
  is authenticated to the app's key, so the secret only ever goes to the
  holder of the signing key.
- **Signing happens in memory**; nothing is written to the build
  directory. When no file changed since the last run (its manifest is kept
  next to the key), the version stays, so running it again doesn't make
  phones update for nothing. Files are read when asked for and checked
  against the manifest: one changed since is refused (`409`), so a
  rebuild while it runs means running it again.
- **Devices have no identity for the pages.** After installing or staging
  a version, the phone sends `POST /done` with the version, so `kith
  share` can say a device has it; it doesn't learn which one. Anyone with
  the secret (or the link) can install, and revoking is changing the
  secret. Only a backend pairs devices.
- **One machine at a time**: two runs with the same key compete for the
  same endpoint id.

### On the phone

The same on Android and the Mac: adding, checks and their state are
`tunnel-ffi`'s.

- **Adding**: `kith://add?app=<id>&share=<secret>` adds the app as any signed
  app's link does (the fetch goes over iroh), and remembers the secret with
  the source (`source.json`). App info shows the source as "Shared from a
  computer". A share link for an app the phone has updates it from there
  ([the escape hatch](#sources)), so scanning the code again after a run
  is one way to update.
- **Rendezvous on demand.** The computer is mostly off, so checks happen
  when someone is likely to be there: on each top-level page load of the
  app (not at most hourly, as for https: the dial goes to your own
  machine, and nothing waits on it), on Check for updates and Try again,
  and in the daily background check.
- **Not reachable is normal**: it never counts towards "Updates failing".
  App info says when the source last answered. Real failures still show:
  a `403` ("The install secret changed: scan the new code"), a bad signature,
  an incomplete download.
- **Applying**: as for every signed app, a version found by a page load is
  used from the next load, and the window offers to reload ("Version N is
  ready"). Pages can reload themselves on `updateready`.
- **Moving on**: a later version can name an https `source` (`kith sign
  --src`), and phones follow it ([Sources](#sources)) with the same key
  and data. `kith share` serves only while it runs, so publishing for
  others is still GitHub Releases or any static host.

### Changing the install secret

`kith share --new-install-secret` writes a new one to `kith.toml`. New
installs need the new link, and devices that have the app stop getting
updates ("The install secret changed") until they scan the new code. That's
the only way to revoke: there's no list of devices.

### With a backend

```toml
upstream = "127.0.0.1:3000"   # in kith.toml, or --upstream
```

`kith share` then also runs the app's default backend: `kith serve`'s
server (`kith-server` with `proxy_to_tcp`) in the same process, in front
of the upstream. The app's manifest says it takes a backend
(`"backend": "optional"`, or `"required"`).

Pairing needs state somewhere, and the backend keeps it. Getting the code
never does: the pages still come with the install secret alone, so
`kith.toml` never changes when a device is added.

- **Its own key and state**, not the signing key: a `kith serve` state
  directory (the server's key, allowed phones, invites), by default in the
  user's config directory (`backends/<app id>/`), or `--state`. So the
  backend can later move to another machine (`kith serve --state` there)
  while the signing key stays offline, and losing its state only means
  pairing the devices again: the phone's data is the app origin's, not the
  backend's.
- **One invite per run**, for any number of devices: revoked when the run
  stops, and expiring after a day at most. The code on screen works while
  it's on screen, so the QR stays the same for the run and changes on the
  next.

  ```
  kith://add?app=<app id>&share=<install secret>&backend=<ticket>&invite=<token>
  ✓ A device installed version 1764444000 and paired.
    Safe to stop (Ctrl+C), or scan the code on more devices.
  ```

  `kith serve --invite` keeps its single-use invite: it runs for months.
- **Updates and pairing are independent.** A device gets new pages with the
  install secret, paired or not. Removing a phone from the backend
  (`kith serve remove`) cuts off its data, not its code, which it has
  anyway.
- **An old code**: on a new device, an expired invite fails the add ("This
  code has expired: run `kith share` again") and installs nothing. On a
  device that has the app and is paired, scanning it only updates the
  pages.

## The tunnel (phone side)

`tunnel-core`, wrapped for Android by `tunnel-ffi` (uniffi). It runs a
SOCKS5 server on 127.0.0.1 that accepts only `CONNECT` to a domain name,
with a random password that only the extension knows, and an
`IrohConnector` that maps `<id>.alt` and `<backend id>.<app id>.alt` to an
endpoint id and the phone's key for it. Only hosts that were added are
dialled. In front of it, `AppRouter` answers a signed app's `<key>.alt`
from `SignedApps` and sends everything else (its backends too) to iroh.

The SOCKS username names the app a connection is for, as its host
`<app id>.alt`, and the tunnel only lets it reach that host and the app's
backends (`<backend id>.<app id>.alt`); anything else gets "not allowed"
before a dial. So the browser has to say, for every connection, which app
it is for, and keeping apps apart doesn't rest on the extension alone (see
[cross-app refusal](#the-built-in-extension)). A browser with no extension
(a desktop window per app) gets the same separation by giving each app's
window its own username.

### Connection state

Each server has a state, which the app shows (status pill, list) and pages
see as `window.kith.connection`:

| State | Meaning |
|---|---|
| `Idle` | No connection and nothing failing: not used yet, or closed after five minutes without open streams. The next request dials. |
| `Connecting` | A dial is in flight, or a lost connection is being dialled again. Requests wait for it. |
| `Connected { path, rtt }` | `path` is `Direct` or `Relay` (the selected path), published again when it changes. |
| `Unreachable { since, error }` | The last dial failed: no answer within 15 s (5 s when dialling again after a lost connection), no path, or a connection that kept closing right after it opened. |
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
- **Lost connections.** Dialling again after a connection was lost (its
  watcher's verdict, or the server closing it) counts the server as
  unreachable after 5 s without an answer, and CONNECTs fail at once from
  then on, those already waiting for the dial too (a browser has six
  connections per host, and a page polling its server fills them), while
  the dial itself goes on to the 15 s timeout. The endpoint
  is warm then (relay connected, addresses known): a server that is up or
  just restarted answers in well under a second, while a cold first dial,
  which may have to set up the relay, keeps the whole 15 s. So a crashed
  server shows as offline within about 3 to 13 s (the watcher, then 5 s)
  rather than 18 to 23 s.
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
- **Network changes.** The app passes Android's default-network changes
  (the Mac's agent: `NWPathMonitor`'s, when interfaces or gateways
  change) to every open endpoint (`Endpoint::network_change`) and to the
  background dialler.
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
  password, CA, prefs), `.alt` requests wait up to 10 s and then go to a dead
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
  to show another app in a frame. Behind both, the proxy filter gives every
  request the app it comes from as its SOCKS username (from the top-level
  document, not the target), and the tunnel refuses other apps' hosts for
  it: a request these checks miss, or one that keeps a proxy chosen for an
  earlier URL, still can't reach another app.
- **`window.kith`.** The tunnel builds each app's view (its own
  connection or version, and its backends: tunnel-ffi's `page_view.rs`,
  the same for every platform), and the app pushes them all to the
  extension whenever one changes. For each app's origin, a
  `contentScripts.register` entry carries the app's current view (its own
  connection or version, and its backends) into a `document_start` content
  script (`page.js`) that builds `window.kith` in the page's compartment;
  live updates arrive over a port. `kith.addBackend(link)` goes from the
  page through the background script to the app, which asks the user in
  the app's window (only while it is visible, one request per app at a
  time; the tunnel's `backend_request_refusal` has the other reasons to
  refuse) and answers after the view with the new backend has gone out. See
  [web-apps.md](web-apps.md).
- **Prefs and the CA.** GeckoView has no API for arbitrary prefs or the
  certificate database, so a privileged experiment API (`kithPrefs`,
  allowed for built-in extensions only) sets the pref below (it accepts
  only that name) and trusts the tunnel's CA. A config is only applied,
  and `.alt` requests only go out on it, once Gecko reports the CA trusted.

### Gecko prefs

| Pref | Value | Why |
|---|---|---|
| `network.http.max-persistent-connections-per-server` | `32` | Through a SOCKS proxy the per-host limit applies (6 by default), so a few long-lived streams (EventSource, long polls) would hold up an app's other requests. Each connection is a cheap stream here. |

Prefs persist in the profile. Versions that served apps over `http` also
set `dom.securecontext.allowlist` and two others; those stay set in an
existing profile, but only concern `http://<id>.alt`, which the tunnel no
longer serves.

### TLS to `.alt` hosts

Every app and backend is an https origin, `https://<id>.alt`: a secure
context by its scheme, so service workers, WebCrypto, `Secure` and
`__Host-` cookies and Fetch Metadata work as on any site, in Gecko and in
other engines alike, with no pref for each host.

- **The tunnel ends TLS** (`tunnel-core`'s `tls.rs`). It answers
  `CONNECT <host>:443` with a TLS handshake, using a leaf certificate for
  that host (made on first use, valid 90 days, replaced after 30, ALPN
  `http/1.1`), and gives the connector the plain bytes. Any other port is
  refused, so each host has exactly one origin.
- **A local CA** signs the leaves. It is made once per install (ECDSA
  P-256) and kept in the tunnel's storage (`noBackupFilesDir`, owner-only,
  not in backups), so Gecko's trust in it stays the same across starts.
  It is name-constrained to `.alt`, with a path length of 0: even its key
  can't vouch for any other name or another CA (checked in `tls.rs`'s
  tests).
- **Only Kith's runtime trusts it.** The extension's experiment adds it to
  the GeckoView profile's certificate database, trusted for TLS servers,
  and removes any other certificate named `Kith local CA`. Android's own
  trust store and other apps never see it. Gecko uses it at once, without
  a restart.
- **The key is on disk unencrypted**, unlike the master secret. Whoever
  can read it can already read Kith's data, and could only use it to
  impersonate `.alt` hosts to Kith's own runtime.

## The phone app

### App list

Native UI (Compose), not a page in Gecko. Each entry shows the app's name,
icon and status: "last seen" for an iroh app, or for a signed app "Update
ready" or "Updates failing". The list is the tunnel's (tunnel-ffi's
`apps.rs`, shared by every platform's shell): it lives in the tunnel's
storage directory (`no_backup/` on Android) as `apps.json` (without
invites), with each app's cached manifest and its icons (`icons/<host>/`),
so the list works offline. Adding and removing an app changes the list and
the tunnel together; on start, the tunnel adds every saved app and backend
back. Long-press or ⋮ gives the app's menu: Connection (iroh apps), App
info, Servers (its backends), Show navigation bar, Add to home screen,
Clear data, Remove. The list's own menu has Check for updates while a
signed app is saved.

Names: the name the user typed when adding (if they changed the default),
else the manifest's `name`, else `short_name`, else "App" plus a
fingerprint of the app's id. Without a manifest icon, the app gets a
generated one, the same in every shell (tunnel-ffi's `monogram.rs` decides
it; each shell draws it in its own shape): the label's first letter,
uppercased, or its leading emoji, on the manifest's `theme_color` (unless
that's almost white or black), else on one of 13 colours picked by the
app's id, so it doesn't change when the app is renamed. The letter is
white or near-black, whichever reads better.

Removing an app deletes its entry and icons, clears the site's data
(`StorageController.clearDataFromHost`), disables its pinned shortcuts (Android can't remove them) and drops
its recent one.

### App windows

- **One window per app**, in its own task (`documentLaunchMode=
  "intoExisting"`, keyed by `kith-app://<host>`), so each app is a separate
  card in Recents with the app's name, icon and theme colour. Opening the
  app again, from the list or a shortcut, returns to that task.
- **The window never leaves the app's origin**, which is what makes having
  no URL bar safe. Links to other `.alt` apps open that app's window; an
  unknown `.alt` host offers to add it; backend hosts and `.alt` URLs with
  any scheme but `https` are dropped. Links to anything else (https sites,
  `mailto:`, `tel:`, other apps' schemes) are handed to Android, which opens
  the default browser or the app that handles them. Schemes that would
  reach Kith's own files or pick a component (`file:`, `content:`,
  `intent:`, `android-app:` and similar) are never handed out. These rules,
  and that frames never show another app or a backend, are the tunnel's
  (tunnel-ffi's `navigation.rs`), so every platform's window follows the
  same ones.
- **Leaving takes a tap.** All of these (another app's window, the add
  sheet, `kith://` links and their add and update sheets, other apps)
  follow a tap on a link at once. A leave that no tap started (a script, a
  redirect, `window.open` from a timer) asks first, "Open …?", one at a
  time; after a no, such leaves are dropped until the page loads again. So
  an app or its server can't bring up other apps or Kith's own sheets
  unasked. Kith's confirm sheets also keep their button disabled for half a
  second after what they ask about appears or changes, so a tap meant for
  the page can't confirm one that replaced it.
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

  No part of the window is Kith's alone, as a browser's URL bar is: the
  app is the window, and what it could fake there (its name, a status)
  gets it nothing. What it may do beyond its pages (another server,
  another app, a file) is granted only in Kith's sheets, which the page
  can't answer itself. So the chrome is the app's to shape as far as web
  standards let it: `standalone` shows nothing of Kith's, and drawing into
  the title bar (`window-controls-overlay`) would be fine.
- `theme_color` colours the status bar area and the bar; `background_color`
  is behind the connecting and offline screens and the navigation bar
  area. `orientation` is honoured. The window is edge to edge and pads the
  page for system bars, cutout and keyboard.
- System back goes back in the page's history; at its start it shows the
  list.
- The window survives configuration changes without reloading, and reopens
  its session when Android kills the content process or the app's process
  in the background.

### Updates on the phone

Signed apps update by themselves; the phone shows that they do, and when
they don't. There are no system notifications: failures show where the user
looks for them.

- **In the background**: a WorkManager job (`UpdateWorker`), scheduled
  while a signed app is saved, checks every signed app with a source and
  downloads what is new: daily, the first after 12 hours, on an unmetered
  network and not on low battery. It starts the app list and the tunnel
  without the GeckoRuntime; the tunnel creates iroh endpoints only to dial,
  so it dials nothing.
- **The window**: a version that is ready shows a bar, "Version N is
  ready", with Reload and Later. Pages get `window.kith.update` and its
  `updateready` event, to offer their own reload.
- **The list** says "Update ready" for an app with a staged version, and
  "Updates failing" when a check failed for any reason but no answer or a
  release still uploading, or when no check has worked for three days.
- **App info** shows the source ("A file" for none, "Shared from a
  computer" and when it was last reached for a shared app), the version
  and one waiting, the last check and what it found, a failure's details and a
  source's warning, with Check for updates, Update from a link (a link or
  the https address) and From a file. The saved link follows a new source,
  for installing again.
- **Links and files**: tapping a signed app's link with another source, or
  opening a newer `.kith` file of a saved app, asks "Update …?"; an older
  or the same file just opens the app. After an update from a file the
  app's window reloads if it is open.
- **`.kith` files** come in as `VIEW` intents with a `content://` URI (Kith
  registers for `application/vnd.kith.bundle`, octet-stream and zip, as
  senders rarely know the type), or from **Open file** in the Add app
  dialog. Kith copies the file to its cache (at most 1 GiB) and checks the
  manifest before showing the add sheet.
- **A lost store**: a saved signed app whose files aren't on the phone is
  installed again from its source when the list loads, and a window's Try
  again does the same if that failed.
- Signed apps have no status pill, connection sheet or Connection menu
  item (planned: one with a [default backend](#the-default-backend-planned)
  has them, for that server).

### Manifests

The tunnel fetches each app's manifest itself, as plain HTTP over its own
connection to the app (no browser involved): `GET /`, the first
`<link rel="manifest">`, then the manifest and its icons. It does that when
an app is added, the first time its window opens in a process, and when
the manifest Gecko reports for a page (`onWebAppManifest`) changes. Our
fetch sends no cookies; if it finds no manifest, Gecko's processed one is
kept instead (it lacks `display_override`). Icons are decoded in Rust
(PNG, JPEG, WebP, GIF, ICO), scaled to at most 256 px and stored as PNG.
SVG icons are rendered to 256 px with resvg, without text (there are no
fonts) or files outside the SVG (an `<image>` only loads from a data URL);
one that draws nothing is ignored.
What Kith uses and how it validates it is in
[web-apps.md](web-apps.md#manifests).

### Shortcuts

- **Pinned shortcuts** (Add to home screen) open the app's window directly.
  Their icons are adaptive: the maskable icon, else the "any" icon on
  `background_color`, else the generated icon.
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
  after 5 s, doubling to 60 s. When to show what and when to reload is
  tunnel-ffi's `Recovery` (`recovery.rs`), for every shell: without I/O,
  it takes the window's loads, the server's state and the time, and says
  what to show, whether to dial or load, and when to wake it. The shells
  draw the screens and word them.
- **App already open:** a pill ("Reconnecting…", "Offline · last seen …",
  "Not paired") shows after a problem has lasted 1.5 s; the bar shows a dot.
  Relayed but working is not a problem and shows nothing. Tapping the pill
  opens the connection sheet: status, path and round trip, last seen, Retry
  and Reload.
- **Last seen** is saved in `apps.json` by the tunnel at most every 15 s,
  and every five minutes while connected.

### Web features

Provided: `alert`/`confirm`/`prompt`, `<select>`, date and time inputs,
before-unload and repost confirmations, the file picker (picked files are
copied into the cache, as Fenix does), and popups (which follow the
window's navigation rule). Not provided yet: permission prompts (camera,
microphone, location, notifications), downloads, Web Share, colour picker,
HTTP authentication, saved logins and autofill, the long-press menu on links
and images, and element fullscreen. See [roadmap.md](roadmap.md).

## The Mac app

Swift and AppKit, in [`macos/`](../macos), with the same tunnel and app
list as the phone (tunnel-ffi, through its Swift bindings) and WebKit as
the engine. Each Kith app is a Mac app of its own: its own name, icon, Dock
tile, Cmd-Tab entry, notifications and storage.

```
Kith.app                     the app grid, adding apps, kith:// links, .kith files
 ├ Contents/MacOS/KithAgent  the tunnel and the app list (launchd agent)
 ├ Contents/MacOS/KithStub   copied into each app's bundle
 └ Contents/Frameworks/      KithWindow (an app's window), TunnelFFI
~/Applications/Kith Apps/
   Notes.app                 Info.plist, icon, KithStub: loads KithWindow
   Photos.app                from Kith.app, a window on https://<id>.alt
```

Status: the agent, the bundles, the windows and Kith.app's app grid
work, with Developer ID signing and an updater still to come; see
[roadmap.md](roadmap.md).

### The agent

One per user: `KithAgent`, a launchd agent that launchd starts when
something first connects to its Mach service (`com.bukholm.kith.agent`),
and that keeps running. It holds the tunnel (so one iroh endpoint per
server, whichever apps are open), the app list, and each app's bundle.
Kith.app and the app windows talk to it over XPC
(`macos/Shared/AgentProtocol.swift`), with JSON payloads as the phone's
extension messages have, so the interface stays narrow.

Its data, the tunnel's storage as on the phone, is in `~/Library/
Application Support/com.bukholm.kith/`. The master secret is in the login
Keychain, a generic password whose access list names the agent's
designated requirement: for a release, its identifier and the signing
certificate ([releasing.md](releasing.md#the-mac-app)), the same from
version to version, so updates read it without asking. Ad-hoc signed
builds (Debug) keep it in a file there instead, readable by the user only:
their requirement is their code's hash, so the Keychain would ask after
every build. A signed build moves that file into the Keychain; a new
secret is made only when neither has one.

The tunnel logs into the unified log with the agent (subsystem
`com.bukholm.kith`, category `tunnel`; Rust's info as notice, its debug as
info): launchd sends the agent's stderr nowhere. `log show --info
--predicate 'subsystem == "com.bukholm.kith"'` has both.

Signed apps are checked for updates about once a day, when the system
finds it a good time (`NSBackgroundActivityScheduler`), as the phone's
WorkManager job does, and from Kith.app (Get Info's Check for Updates, or
all from the File menu). The grid says "Update ready" and "Updates
failing" as the phone's list does: the tunnel decides when updates count
as failing (`SignedAppInfo::failing_from_ms`), so both say it alike.

Kith.app sets the agent up on start: a plist in `~/Library/LaunchAgents/`
naming the `KithAgent` inside it, loaded with `launchctl bootstrap`, and
written and loaded again when it no longer matches (another build of the
agent, which also replaces one still running from before an update, or
Kith.app moved). Not `SMAppService`: for an agent without a Team ID it
records the binary's checksum, and launchd then kills a rebuilt agent
("Launch Constraint Violation") even after registering it again. Worth
another look with Developer ID builds.

### App bundles

The agent keeps one bundle per saved app in `~/Applications/Kith Apps/`,
named after the app's label (made unique), with bundle id
`com.bukholm.kith.app.<app id>`:

- **Info.plist**: name, icon, the app's host, the agent's label, the path
  to `KithWindow.framework`, and an App Transport Security exception for
  `.alt` (see below).
- **The icon**: the manifest's, on the macOS icon grid, or the app's
  generated icon (see [App list](#app-list)).
- **The executable is `KithStub`**, 34 KB of C that loads
  `KithWindow.framework` from Kith.app and runs it, as Chrome's app shims
  load Chrome. The process keeps the bundle's identity (macOS takes it from
  the bundle, not from where the code is), and Kith updates don't touch the
  bundles. About 150 KB each.
- **Signed ad-hoc** (`codesign -s -`). Made on this Mac, so never
  quarantined, and Gatekeeper doesn't ask. The stub has no hardened
  runtime, so it may load Kith.app's framework.

A bundle is rewritten when what it should hold changes (a hash of it is in
its Info.plist: a new name or icon, a Kith.app that moved, a new stub),
renamed when the app's label changes, and removed with the app, together
with what WebKit and AppKit kept for its bundle id. Debug builds keep their
bundles in `Kith Debug Apps` instead, with `.debug` ids, their own agent
and data, so they never touch an installed Kith.

### App windows on WebKit

`KithWindow`, in the app bundle's process, asks the agent for the proxy
and the CA and opens a `WKWebView`:

- **Storage**: WebKit's default data store, which is per bundle id, so per
  app.
- **The proxy**: SOCKS5 to the tunnel for `.alt` only
  (`WKWebsiteDataStore.proxyConfigurations`, macOS 14), with the app's
  host as the username, so the tunnel lets the window reach this app and
  its backends only, as on the phone.
- **TLS**: the window's navigation delegate answers every `.alt` server
  trust challenge with the tunnel's CA as the only anchor; nothing is
  installed in the system. The bundle's ATS exception for `.alt` is needed
  too: without it, App Transport Security has WebKit evaluate the
  certificate against the system's roots again after the delegate trusted
  it, and the load fails ("bad certificate"). Default handling still
  refuses the CA, so the delegate stays the only way in.
- **Tracking prevention off** (private API): WebKit takes every `.alt`
  host for its own site (`alt` isn't on its public suffix list), so it
  would block a backend's cookies as third-party ones. Each app has its
  own data store, so there's nothing for it to protect. Backends also see
  `Sec-Fetch-Site: cross-site` from WebKit where Gecko says `same-site`;
  they should rely on `Origin`.
- **Navigation**: tunnel-ffi's `navigation` and `frameAllowed`, as on the
  phone. Another app's page opens that app's bundle (found by bundle id,
  through LaunchServices); other URLs go to the system.
- **`window.kith`**: `KithWindow/page.js`, Gecko's `page.js` as a WebKit
  user script in the page's world, at document start in the app's frames,
  given the app's view (tunnel-ffi's `page_views`, which the agent sends
  each window on every change over XPC). The window adds the script again
  when the view changes, for the next pages, and hands the change to the
  open page through a hook on its top window, which passes it to the
  app's frames below. The script keeps the `kith` script message handler
  from before any page script runs; the window answers it only for the
  app's own origin: the view (after the back-forward cache), and
  `addBackend`, which asks in a sheet on the window (whose Allow is off
  for a moment and takes no keystroke) once the window is visible and the
  agent's `backendRequestRefusal` says nothing. The agent sends the view
  with the saved backend before its answer, so the page finds it, named,
  on `kith.backends`.
- **Dialogs** (`KithWindow/WebDialogs.swift`): alert, confirm, prompt,
  leaving a page that asks, and sending a form again (back or forward to
  its page; WebKit reloads such a page with a GET) are sheets on the
  window. Leaving needs a private UI delegate method; without it WebKit
  leaves without asking. File inputs get the open panel, as a sheet,
  limited to the input's `accept` when every type in it is known here
  (private API again: `WKOpenPanelParameters` has no accept types in
  public). WebKit draws `<select>` and the date and time inputs itself.
- **Windows** (`KithWindow/AppProcess.swift`, one `AppWindow` each): the
  app's to open and close, with no New Window for the user. The first
  opens at launch (where it was last time); `window.open` and
  `target=_blank` to the app's own pages (or a blank page a script fills)
  open another, in front of the opener and the size the page asked for,
  sharing the process, data store and user script; to anywhere else they
  go where links go, and a window a page opened whose first load goes
  elsewhere closes again. Popups not answering a click are allowed, as on
  the phone, up to 20 windows. `window.close()` closes the page's window:
  page.js makes it a message to the window, since WebKit lets a script
  close only a window a script opened, and here they're all the app's.
  Closing a window ends its page (`pagehide`, `unload`), so an app that
  wants a main window closes the others in its `pagehide`; the app quits
  with its last window. A link to the app from elsewhere loads in the
  window in front. On the phone there is one window, and both load there.
- **Downloads** (`KithWindow/Downloads.swift`): attachments, `<a
  download>` and types WebKit can't show go to `~/Downloads`, numbered
  past the names there, with their progress on the file in the Finder
  and the Dock, quarantined. The phone has no downloads yet.
- **Connecting and offline** (`KithWindow/Offline.swift`): as on the
  phone ([Connecting and offline](#connecting-and-offline)), with the
  same `Recovery`, drawn over the page on its background colour. The
  agent sends each window its server's state (`stateChanged`) and dials it
  for Try Again (`retry`); Reload is Try Again while the screen is up, and
  so is coming back to the app.
- **Chrome** (`KithWindow/Chrome.swift`): what the tunnel decides for
  every shell (the agent sends it as `WindowChrome`, again when the list
  changes), drawn as a Mac window does, with web standards as the only
  API, as installed web apps in Safari and Chromium have it. The display
  mode's navigation bar (or the user's "Show Navigation Bar", in the View
  menu, kept with the app as on the phone) is back, forward and reload in
  the title bar; `fullscreen` starts in full screen. The theme colour
  tints the title bar: the page's `theme-color` meta tag (WebKit follows
  it live), else the manifest's, with light or dark text to match, while
  the page keeps the system's light or dark mode; `background_color` is
  under the page. The window's subtitle says what's wrong (offline, not
  paired, reconnecting), after two seconds so blips don't flash, and when
  a signed app's new version is ready: the Mac's update bar. What the
  phone puts in a menu (reload, back, forward, zoom) is in the menu bar.

What differs from Gecko:

- **Six connections per host.** WebKit has no setting for it, so long-lived
  streams (more than six server-sent event streams, say) hold up further
  requests to the same host (check 12). HTTP/2 would lift it; the tunnel
  only offers `http/1.1`.
- No `navigator.setAppBadge` or Push API in `WKWebView`. Notifications are
  per app bundle: macOS asks for each app by its own name.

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
| Publisher key | publisher | **The key is the app**, as a server's is. Anyone with it can ship code to every phone that has the app. |
| Install secret | publisher, phone | `kith share`'s: in `kith.toml`, and with the app's source on the phone ([Two secrets](#two-secrets)) |
| Phone master secret | phone | encrypted with an Android Keystore key, not backed up; per-server identities are derived from it |
| App list, manifests, icons, direct addresses, last seen | phone | app-private storage, not backed up |
| Signed apps' files | phone | `no_backup/signed/<key>/`: `files/` by hash, `current.manifest`, `staged.manifest`, and `source.json` (the remembered source, validators, the last check); not backed up |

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

## Alternatives not taken

- **Android System WebView** instead of GeckoView: its request interception
  never exposes request bodies or sees WebSockets, and proxying it would
  need local TLS with a private CA.
- **One phone identity per backend, shared by apps through grants** (the
  app asks for access to B, the user grants it). Needs a consent model and
  lets one app act on pairings another app made. Per-app backends avoid both
  by construction.
- **Backends at their own `<backend id>.alt`, shared by apps, told apart by
  SOCKS username per app.** Relies on Gecko partitioning third-party
  cookies and connection pools by top-level site, and a connection reused
  across apps would send a request under the wrong identity. Separate
  hostnames rule that out.
- **Exposed hosts under the app, `<label>.<app id>.alt`.** The same site
  as the app: what a server exposes could set the app's cookies, and
  nothing but a new rule in every shell would keep its requests from the
  app's server, framed or not. As separate sites, exposed hosts are also
  apart from each other.
- **Checking `Sec-Fetch-Site` in the tunnel** rather than in
  `kith-server`. The tunnel would have to parse every request of every
  connection to an iroh app, where it passes bytes today, and decode
  HTTP/2 headers if it ever offers `h2`. The server has the request
  parsed already.
- **Exposed hosts as windows of their own** rather than frames. On the
  phone an app is one window; on the Mac an app's windows share one SOCKS
  username, so the tunnel couldn't tell such a window from the app's.
- **Random per-phone backend hostnames.** Avoid sharing as well, but
  `Origin` and `Host` become meaningless to backends, so they can't check
  them.
- **Loading https apps at their https URL.** The app's origin would be the
  static host's, not its key's, the window rules would need to allow it,
  and the code would be whatever the static host serves at the time.
  Serving signed files from `.alt` avoids all three.
- **Plain `http://<id>.alt`, made a secure context by a pref**
  (`dom.securecontext.allowlist`; Kith did this first). Gecko-only, one
  pref entry per host, and not quite a secure context: `Secure` cookies and
  the insecure-form warning needed more prefs, and WebKit has no
  equivalent at all, which would rule out a desktop version on it.
- **A transparent proxy from `.alt` to an https host.** Needs `Host`,
  `Location` and cookie rewriting, and gives no integrity.
- **Unsigned manifests**, with an id derived from the URL. Ties the origin
  to the host and gives no integrity; a key claimed without a signature
  would let any site take another app's origin.
- **The signature inside the JSON** needs a canonical form; **a detached
  `.sig` file** can disagree with the manifest during a deploy or through
  caches; **a base64 envelope** is unreadable.
