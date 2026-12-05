# Writing web apps for Kith

Kith loads your app in GeckoView (Firefox's engine, version 158 or later) at
`https://<endpoint id>.alt`, with every request carried over iroh to your
server. Most web apps work unchanged. This page covers what is different.

## The basics

- **Origin and Host.** Your app's origin is `https://<52 characters>.alt`, and
  every request arrives with `Host: <52 characters>.alt` (no port). Servers
  that check the host (Vite's `server.allowedHosts`, Django's
  `ALLOWED_HOSTS`, Rails' `config.hosts`) must accept it; apps that build
  absolute URLs or redirects need `https://<id>.alt` as their base URL.
  Requests reach your server as plain HTTP, with no `X-Forwarded-Proto`,
  so a framework that guesses the scheme from the request guesses `http`,
  and a redirect to `http://<id>.alt` fails. The host follows
  from the server's key, so it stays the same as long as you keep the key.
- **https.** Your app is an ordinary https origin, so it is a secure
  context: service workers, WebCrypto (`crypto.subtle`), `Secure` and
  `__Host-` cookies, `Sec-Fetch-*` headers and other secure-context APIs
  work. Your server still speaks plain HTTP: Kith ends TLS on the phone
  (with a certificate only Kith's browser trusts) and iroh encrypts and
  authenticates the connection. Use `wss://` for WebSockets, or URLs
  relative to the page; `http://<id>.alt` isn't served.
- **Everything over one connection.** Request bodies (JSON, binary,
  multipart), HTML form posts, WebSockets, EventSource, `sendBeacon` and
  streaming responses all work: the tunnel carries raw bytes and doesn't
  parse HTTP. The e2e check page ([`crates/testapp`](../crates/testapp))
  exercises each of these.
- **Your own origin only.** Requests from your pages to other `.alt` apps
  are refused, and other apps can't send requests to yours (see
  [Identity](#identity-and-security)). Requests to the internet
  (`https://...`) go direct, as in any browser.
- **No URL bar.** The window never leaves your origin; see
  [Links that leave the app](#links-that-leave-the-app).

## Connection status: `window.kith`

On your app's pages (and same-app frames) in Kith, `window.kith.connection`
reports the phone's connection to your server. It's undefined everywhere
else, so feature-detect it. The full contract, with types, is
[`web/kith.d.ts`](../web/kith.d.ts); copy it into your project for
TypeScript.

| Property | Values |
|---|---|
| `state` | `"connected"`, `"idle"` (no connection because nothing used it for five minutes: not an error, the next request dials), `"connecting"`, `"unreachable"` (the phone keeps retrying in the background; don't retry from the page), `"not-paired"` (the server refuses this phone: stop retrying and say so) |
| `path` | `"direct"` or `"relay"` while connected, else `null` |
| `rttMs` | round trip in ms as of the last change, while connected, else `null` |
| `generation` | which connection this is: increments with each new connection to the server |

It fires `change` when `state`, `path` or `generation` changes.

```js
const connection = window.kith?.connection;
let generation = connection?.generation;
connection?.addEventListener("change", () => {
  if (connection.state === "not-paired") showBanner("This phone isn't paired");
  else if (connection.state === "unreachable") showBanner("Server offline");
  else hideBanner();
  if (connection.state === "connected" && connection.generation !== generation) {
    generation = connection.generation;
    reopenStreams(); // the old connection's streams have failed
  }
});
```

### `online`, `offline` and `navigator.onLine`

Kith fires `offline` on `window` when `state` becomes `"unreachable"` or
`"not-paired"`, and `online` when it is `"connected"` again. `"idle"`, path
changes and generation changes fire neither. These events are untrusted
(`isTrusted` is false), and the browser also fires its own when the phone's
network goes and comes back. `navigator.onLine` is the browser's: it
reflects the phone's network, not your server.

### Streams across reconnects

- When `state` leaves `"connected"`, or `generation` changes, the previous
  connection has already been closed, and every stream on it (a fetch still
  loading, a WebSocket, an EventSource) has already failed by the time
  `change` fires. Rely on your streams' errors, and use `change` (connected,
  new generation) to know when to open them again.
- Before the phone notices that a connection died (the server crashed, or
  the network path went away), streams can stall for **up to 8 seconds**
  while `state` still says `"connected"`. A new stream opened meanwhile
  gives it away within **3 seconds**. Heartbeats on long-lived streams
  should tolerate gaps of that length.
- A connection moving between direct and relay keeps its streams.
- Apps served in open mode (dumbpipe) have a connection per stream:
  `generation` stays 0.

## Connection limit

Gecko allows **32** concurrent connections to your host (the default is 6).
Each is a stream on the one iroh connection, so long-lived requests
(EventSource, long polls, WebSockets) don't block your other requests until
you have about 30 of them open at once.

## Identity and security

### Which phone is this?

In paired mode every phone has its own identity for your server: an iroh
endpoint id, verified by iroh on every connection. What your app sees
depends on how it is served:

| Served by | What the app gets |
|---|---|
| `kith-server` embedded in a Rust app | `ClientInfo { id, from }` with each stream (`from`: the calling app, when your server is another app's backend), and as axum `ConnectInfo<ClientInfo>`. See [crates/kith-server](../crates/kith-server/README.md). |
| `kith serve --upstream ...` | **Nothing.** The upstream app sees plain TCP connections from `kith serve` (from `127.0.0.1` if that's where it runs) and no identity header. Use the app's own login. An identity header is on the [roadmap](roadmap.md). |
| `dumbpipe listen-tcp` (open mode) | Nothing; anyone who knows the endpoint id can connect. |

The id identifies a phone (an install of Kith), not a person. A phone has a
different id for every server, so ids can't be matched across servers.
Clearing Kith's data or reinstalling gives the phone new ids, and it has to
be invited again.

### Check `Origin` on state-changing requests

The phone's identity comes from the connection, so it is attached to every
request to your server, like a cookie. Kith's app refuses requests to your
app from other apps' pages, but not from everything:

- Frames from other sites that your own pages embed (an ad, a widget) can
  send requests to your app and its backends, with the phone's identity.
- Other clients don't refuse anything: with `kith socks` on a desktop, any
  page in a browser that uses it as its proxy can send requests to `.alt`
  hosts with that user's identity.

So protect state-changing requests as you would against CSRF in any web
app, by checking `Origin`:

- **Your app's own server**: `Origin` is `https://<id>.alt` (your `Host`),
  or `Sec-Fetch-Site` is `same-origin`.
- **A backend** (`Host: <backend id>.<app id>.alt`): the app's pages are
  another origin of the same site, so `Sec-Fetch-Site` is `same-site` and
  `Origin` is `https://<app id>.alt`: `Host` without its first label. With
  `kith-server`, that is `https://<ClientInfo::from>.alt`. A same-origin
  check refuses every request from the app.

Or use CSRF tokens. With `kith-server` and axum, `cross_site_guard` does
it for every request, not only state-changing ones: a WebSocket handshake
is a `GET`, and frames your pages embed can open WebSockets to your app.
Use it if your server exposes anything ([below](#what-your-server-exposes)).

### Other notes

- Relays (iroh's, run by n0 by default) forward encrypted QUIC packets. They
  see the endpoint ids and IP addresses involved and the traffic's timing
  and volume, not its content.
- Anyone who has your server's secret key can impersonate your app. Keep
  the state directory private, and back it up: losing the key means every
  phone has to be invited again and loses the app's data.

## Manifests

Kith uses your [web app manifest](https://developer.mozilla.org/en-US/docs/Web/Manifest)
for the app list, the window and launcher shortcuts. Link it from your start
page (`<link rel="manifest" href="/manifest.webmanifest">`). Kith reads it
when the app is added, whenever Gecko reports a changed manifest on a page
load, and on the app's first page load after Kith starts.

| Member | Used for |
|---|---|
| `name` | The app's name (unless the user typed one when adding). At most 60 characters; control and bidi characters are removed. |
| `short_name` | Shortcut labels; the name if `name` is missing. At most 30 characters. |
| `icons` | List, shortcuts and Recents. See below. |
| `display`, `display_override` | The window's chrome: `fullscreen` (system bars hidden), `standalone` (no chrome), `minimal-ui` and `browser` (a bar with back, forward, reload, title and menu). The first supported entry of `display_override` wins, then `display`, then `browser`. Other modes are ignored. The user can override the bar per app. |
| `theme_color` | Status bar area, the bar, the Recents card, and the generated icon's colour when there's no icon. |
| `background_color` | Behind the connecting and offline screens, the navigation bar area, and behind an "any" icon on a shortcut. |
| `start_url` | Where the window opens (else `/`). |
| `orientation` | The window's orientation (the spec's values). |
| `scope` | Stored, not enforced: the window never leaves your origin anyway. |

Other members (`shortcuts`, `share_target`, `protocol_handlers`, ...) are
ignored.

Rules, since the manifest comes from the server:

- URLs (`start_url`, `scope`, icons) must be on your own origin
  (`https://<id>.alt`, port 443), or they are ignored.
- Colours must be hex (`#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`); alpha is
  dropped, and fully transparent counts as absent.
- Icons: PNG, WebP, JPEG, GIF, ICO or SVG. For each purpose (`any` and
  `maskable`), Kith takes the smallest declared size of at least 192 px,
  else the largest; an SVG (or `"sizes": "any"`) counts as larger than any.
  At most 1 MB and 4096 px per side; stored scaled to 256 px. An SVG's text
  isn't drawn (convert it to paths), nor images it links to (embed them as
  data URLs). Provide a `maskable` icon for good-looking launcher
  shortcuts.
- Without an icon, Kith makes one: your name's first letter (or leading
  emoji) on your `theme_color`, else on a colour of its own.
- **Change an icon's URL when you change the icon.** Kith keeps the
  downloaded file as long as the URL stays the same.
- Kith's own fetch sends no cookies, follows at most three redirects on your
  origin, and reads at most 512 KB of HTML, 256 KB of manifest and 1 MB per
  icon. A manifest behind a login only arrives through Gecko (when a
  logged-in page loads), without `display_override`; its icons then can't be
  downloaded.
- Kith fetches the manifest again when a page's manifest (as Gecko
  processed it) changes, and once per app each time Kith starts. Gecko
  drops `display_override`, so a change to it alone shows after Kith
  restarts.

## Other servers: backends

An app can talk to other iroh servers besides its own, which the user adds
to that app: from the app's menu (Servers), or when a page calls
`kith.addBackend(link)` and the user allows it in Kith's own dialog. Each
is at `https://<backend id>.<app id>.alt`, with an identity of the phone
used only for that app and server. See
[design.md](design.md#backends) for the model.

```js
const backend = await window.kith.addBackend("kith://add?ticket=…&invite=…");
// null if the user said no
for (const b of window.kith.backends) {
  const notes = await fetch(`${b.url}/api/notes`, { credentials: "include" });
}
window.kith.addEventListener("backendschange", () => render(window.kith.backends));
```

- Requests to a backend are cross-origin (same site), so the backend has
  to do CORS itself: answer with `Access-Control-Allow-Origin: https://<app
  id>.alt` (plus `Access-Control-Allow-Credentials: true` for cookies) and
  handle preflights. Neither `kith serve` nor `kith-server` adds these
  headers; [`examples/backend.rs`](../crates/kith-server/examples/backend.rs)
  shows them, with the `Origin` check
  [above](#check-origin-on-state-changing-requests). A backend embedding
  `kith-server` learns the calling app from `ClientInfo::from`.
- `Host` is `<backend id>.<app id>.alt`: two labels before `.alt`. An
  upstream that checks the host (Vite's `allowedHosts`, Django's
  `ALLOWED_HOSTS`) needs a wildcard such as `.alt`.
- A backend can't be loaded as a page or in a frame.
- Each backend has a `connection` like the app's own (`kith.d.ts`).
- A backend can set cookies for the app's whole site. Use `__Host-`
  cookies, or none, if your app adds backends you don't control.

## What your server exposes

An app's server can expose other things on its machine, a dev server's
port say, for the app's pages to show in a frame (a preview of what an
agent builds). With `kith-server`, `server.expose("dev".parse()?,
"127.0.0.1:5173".parse()?)`; the page frames
`https://dev-<app id>.alt`:

```js
const preview = document.createElement("iframe");
preview.src = `https://dev-${location.host}/`;
document.body.append(preview);
```

- It's another site, not part of your app's: no cookies, storage or
  `window.kith` shared with your pages. The label is 1 to 10 characters of
  `a-z0-9`; your server tells your pages which ones exist.
- Kith shows it only in your app's frames, never as a page of its own,
  and keeps its requests (also those of frames it makes, and its workers)
  from your app and its backends. On the Mac, its WebSockets and the
  requests of frames it makes without a host of their own
  (`about:blank`, `srcdoc`) still arrive, cross-site: serve your app
  behind `cross_site_guard`
  ([above](#check-origin-on-state-changing-requests)), which refuses
  them.
- It is forwarded as raw bytes, so a dev server sees
  `Host: dev-<app id>.alt` and may refuse it (Vite's `allowedHosts`), and
  may refuse framing (`X-Frame-Options`).
- Or serve it yourself: `server.expose(label, ExposeTarget::Listener)`
  sends its streams to your listener, with `ClientInfo::exposed` set to
  the label (and `id`, the phone, as for your app). Serve them as that
  site, not as your app. `cross_site_guard` lets in its own pages, your
  app's, and requests without an `Origin` (its frame loading, among them);
  `proxy_to_tcp` refuses them, as its upstream is your app.
- In a frame it is a third party: its own `SameSite=Lax` and `Strict`
  cookies aren't sent, and its storage is partitioned under your app.
- `kith serve` can't expose anything yet.

## Signed apps: no server for the pages

An app's pages don't have to come from an iroh server. A **signed app** is
a directory of static files (a build output) with a `kith.manifest` that
lists each file's hash, signed with the publisher's key. Kith fetches the
files from an https host (or from your computer with `kith share`, or
takes them from a `.kith` file, below),
checks them, keeps them on the phone and serves them itself at
`https://<publisher key>.alt`. The pages then talk to iroh servers as
[backends](#other-servers-backends). See
[design.md](design.md#signed-apps).

```sh
npm run build
# --new-key the first time only: it makes the key, which is the app
kith sign dist --key ~/keys/notes.key --new-key --fallback /index.html \
  --src https://example.com/notes/
# upload dist/ with kith.manifest last; share the printed link:
# kith://add?app=<publisher key>&src=https%3A%2F%2Fexample.com%2Fnotes%2F
```

- **The key is the app.** Its public key is the origin: a new key is a new
  app with empty storage. Keep it secret (a CI secret, or offline) and back
  it up. Anyone with the key can ship code to every phone that has the app.
- **Versions** must increase; `kith sign` uses the Unix time of signing
  unless given `--version`. Signing an old build again makes it the newest
  version, so from CI prefer the commit's time (below). Kith checks for an update at most hourly, when a page of the
  app loads, and serves a new version from the load after it has every new
  file. Hashed asset names (as bundlers emit) keep an open page working
  while an update arrives. A check that finds nothing new costs a `304`
  where the host supports `ETag` or `Last-Modified` (most do).
- **Users see updates**: a window shows "Version N is ready" with Reload,
  and the list and app info show an update waiting, or checks failing
  and why. Your page can offer its own reload: `window.kith.update`
  (`version`, and `ready`, the one waiting) and its `updateready` event
  (`web/kith.d.ts`). Kith also checks once a day in the background.
- **Service workers: fetch page loads from the network.** A new version
  applies, and the next check starts, when a page load (`Sec-Fetch-Dest:
  document`) reaches Kith. A service worker that answers navigations from
  its cache (cache-first precaching, as workbox and vite-plugin-pwa do by
  default) keeps them from reaching Kith: the update never applies, and
  the worker keeps serving the old files. A signed app doesn't need one
  for offline use, since Kith serves it from the phone; if you keep one,
  pass navigations through to the network (`fetch(event.request)`), which
  is the phone itself.
- **`--src` is written to the manifest** as where updates come from. To
  move hosting, ship a version with the new `--src`: phones switch once
  the new place answers, and keep the old one until then.
- **What Kith serves**: `GET` and `HEAD` only, the query string ignored,
  `ETag` (the hash) and `Cache-Control: no-cache`, `Content-Type` from the
  extension. A page load of an unlisted path gets `--fallback`
  (client-side routing); anything else unlisted is 404. `/kith.manifest`
  is the manifest.
- **`window.kith.connection` is undefined**: there is no server of the
  app's own. `kith.backends` and `kith.addBackend` work as for any app.
- Upload files before `kith.manifest`: a manifest whose files aren't there
  yet just fails to install, and phones keep the version they have.
- `kith manifest show <dir|url|file.kith|link>` verifies a manifest and prints
  it.
- **What `kith sign` leaves out**: hidden files and directories (`.git`,
  `.env`), except `.well-known`. It refuses a key file inside the
  directory, symlinks that point out of it, and a `kith.manifest` there
  that another key signed (a new key is a new app).

### From your own machine: `kith share`

For an app you just want on your own devices, there's no host to set up:

```sh
npm run build
kith share dist
```

It signs `dist` and prints a QR code. Scan it with your phone's camera (or open the
`kith://add?app=…&share=…` link on the device) and the app installs.
`kith share` then prints `✓ A device installed version N`; stop it
(Ctrl+C), or scan the code on more devices first. To update, build and
run `kith share` again. Devices that have the app check for a newer
version each time it's opened, and take it from the next time it's
opened after that (or right away, from the window's Reload). The code is
the same on every run, so scanning it again also updates.

- **The computer is only needed for installs and updates.** It serves
  the files only while `kith share` runs; devices keep the app and work
  without it. While it's off, update checks just find nothing, and Kith
  doesn't count that as updates failing.
- **The first run makes the app.** It makes a signing key and prints it
  once: anyone with it can update the app on every device that has it,
  and without it you can never update the app (a new key is a new app,
  with empty storage). It's kept in `~/.config/kith/keys/<app id>.key`;
  keep a copy in your password manager too. It also writes `kith.toml` in
  the current directory:

  ```toml
  app = "<app id>"
  dir = "dist"
  install-secret = "<install secret>"
  # fallback = "/index.html"  # for page loads of other paths (client-side routing)
  # signing-key = "kith-secret-key-…"  # optional; anyone with this file can update the app
  ```

  Commit it with the project. Later runs in that directory find it, and
  `dir` means a plain `kith share` is enough.
- **The install secret keeps your code private.** Every request for the
  app's files must carry it, so only devices that got the code or link
  can install the app or get updates. The app's id isn't secret, but the
  secret is, so treat the code like the source itself. To shut devices
  out, `kith share --new-install-secret`: devices that have the app stop
  getting updates (app info says the install secret changed) until they
  scan the new code.
- **On another machine**, clone the project and run `kith share`. It
  finds the key from `--key <file>`, `KITH_PUBLISHER_KEY`, `signing-key`
  in `kith.toml` (it warns if git tracks the file), or the config
  directory, and otherwise asks for it (paste it from your password
  manager; it's then kept in the config directory). Run it on one machine
  at a time: both would answer for the same app.
- **Versions**: a run with no changed files keeps the version, so
  running it again doesn't make devices update for nothing. Signing
  happens in memory; nothing is written to `dist`. Rebuilding while it
  runs needs a new run: a file that changed since signing isn't served.
- **Moving to a host** later is a normal signed app: `kith sign dist
  --key ~/.config/kith/keys/<app id>.key --src https://…`, uploaded as
  above. Devices follow the `source` the new version names, with the same
  app and data.
- `kith manifest show <link>` fetches the manifest from a running `kith
  share`, as a device would.

### From CI, as GitHub releases

A source can have the app as one `.kith` file next to `kith.manifest`
(`kith sign --bundle <name>`), instead of every file at its path. GitHub
Releases fit that: `releases/latest/download/<file>` is always the newest
release's. Make a key once (`kith sign <dir> --key notes.key --new-key`),
store the file's contents as the repository secret `KITH_PUBLISHER_KEY`,
and keep the key itself offline too: it is the app.

```yaml
# .github/workflows/release.yml
on:
  push:
    tags: ["v*"]
permissions:
  contents: write
jobs:
  release:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - run: npm ci && npm run build
      - run: cargo install --locked --git https://github.com/hansihe/kith tunnel-cli
      - name: Sign and bundle
        env:
          KITH_PUBLISHER_KEY: ${{ secrets.KITH_PUBLISHER_KEY }}
        # The commit's time as the version: a re-run of an old tag's
        # workflow signs an older version, which phones refuse.
        run: |
          kith sign dist --fallback /index.html --bundle notes.kith \
            --version "$(git log -1 --format=%ct)" \
            --src "https://github.com/${{ github.repository }}/releases/latest/download/"
          kith bundle dist notes.kith
      # A draft first: "latest" moves only once both files are there.
      - name: Release
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          gh release create "${{ github.ref_name }}" --draft notes.kith dist/kith.manifest
          gh release edit "${{ github.ref_name }}" --draft=false
```

The add link `kith sign` prints is
`kith://add?app=<key>&src=https%3A%2F%2Fgithub.com%2F<owner>%2F<repo>%2Freleases%2Flatest%2Fdownload%2F`.
Phones check `kith.manifest` and download `notes.kith` only for a newer
version, and then only its changed files where the host answers byte
ranges (GitHub does); prereleases aren't `latest`, so they don't reach
phones.

### Without a host: `.kith` files

```sh
kith sign dist --key ~/keys/notes.key --fallback /index.html
kith bundle dist notes.kith
```

A `.kith` file is the signed directory as one zip: send it, put it on a
download page or in a chat, and opening it on the phone offers to add the
app (Kith's Add app dialog has **Open file** too). It is the same app as
from an https source: same key, same origin, same checks. An app added
from a file has no source, so it only updates when the user opens a newer
file of it, unless its manifest names a source (`kith sign --src`), from
which it then updates like any other. A file of an app the phone already
has updates it, whichever way it was added, and an older or the same
version just opens it. Serve `.kith` files as `application/vnd.kith.bundle`
or `application/octet-stream`.

## Links that leave the app

Top-level navigations off your origin never happen inside the window:

- Another saved Kith app's `https://<id>.alt` opens that app's window; an
  unknown `.alt` host offers to add it. Other schemes on `.alt` hosts are
  dropped.
- Anything else (`https://` sites, `mailto:`, `tel:`, other apps' URL
  schemes) is handed to Android, which opens the default browser or the app
  that handles it. Schemes for local content or specific components
  (`file:`, `content:`, `intent:`, `android-app:`, `javascript:` and
  similar) are dropped.
- `target="_blank"` links and `window.open` to your own origin load in the
  same window on the phone, and open another window on the Mac (see
  [Windows](#windows)).
- Frames may show other sites, but never another `.alt` app or a backend.
- A link to one of the app's backends is dropped.
- Leaving needs a tap: one from a script or a redirect (OAuth sign-in
  pages that send the user to another site, say) shows "Open …?" first.

## Phone or desktop

The same app runs on the phone (GeckoView) and in the Mac app (WebKit). To
give each its own UX, go by what the device can do, with standard media
queries, rather than by which one it is. `hover` is the one to go by:

```css
/* A mouse: hover menus, smaller targets, denser layouts. */
@media (hover: hover) { .row:hover .actions { visibility: visible; } }
/* Touch: bigger targets, nothing that needs hovering to find. */
@media (hover: none) { button { min-height: 44px; } }
/* Room for more than one column, whatever the device. */
@media (min-width: 900px) { main { display: grid; grid-template-columns: 280px 1fr; } }
```

In script, `matchMedia("(hover: hover)").matches`, and its `change` event
for a width breakpoint as the window is resized.

The phone reports `(hover: none)` and the Mac `(hover: hover)`; the e2e
tests check both. Don't go by `(pointer: coarse)` alone: Gecko reports
`(pointer: fine)` for a touch screen that also takes a stylus, as many
phones' do. Kith has no flag of its own for which device this is, and the
user agent is the engine's own; don't parse it. Size the layout by width,
not by device: a Mac window can be narrow, and a tablet wide.

## Windows

On the phone an app has one window. On the Mac its windows are the app's
to open and close; the user can't open one:

- `window.open("/path")` (or a `target="_blank"` link) to your own origin
  opens another window, in front, `width` and `height` from its features
  (`window.open(url, "", "width=600,height=400")`). It returns the window,
  so the opener can talk to it as in any browser. On the phone it loads in
  the same window instead and returns `null`.
- `window.close()` closes the page's window, whichever window it is. The
  app quits with its last window. On the phone it does nothing.
- All windows are peers. For a main window that takes the others with it,
  close them in its `pagehide`, which runs when its window closes:

  ```js
  const inspector = window.open("/inspector", "", "width=400,height=700");
  addEventListener("pagehide", () => inspector?.close());
  ```

- Nothing is reopened at launch but the first window, at the start URL.
  To bring back a set of windows (workspaces, say), keep what was open in
  `localStorage` and open them again from the first page.

## Browser features

Work: `alert`, `confirm`, `prompt`, `<select>`, date and time inputs,
`beforeunload` and repost confirmations, `<input type="file">` (files are
copied before upload), popups (subject to the rules above).

Not yet: permission prompts (camera, microphone, geolocation,
notifications), downloads, Web Share, `<input type="color">`, HTTP
authentication, saved logins and autofill, the long-press menu on links and
images, and element fullscreen.

The page doesn't resize for the on-screen keyboard by default (GeckoView
follows the spec's `interactive-widget=resizes-visual`). Add
`interactive-widget=resizes-content` to your viewport meta tag if an input
fixed to the bottom of the page must stay visible.

## Trying it

Serve your app with `kith serve --upstream 127.0.0.1:<port> --state ./state
--invite` and scan the code (see the [README](../README.md#getting-started)).
For static pages, `kith share <build dir>` and scan its code
([above](#from-your-own-machine-kith-share)).
Without a phone, `kith socks` runs the phone's proxy on your machine; see
[testing.md](testing.md#by-hand).
