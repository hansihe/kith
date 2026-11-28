# Proposal: apps, backends and app sources

Status: all four steps of the [order of work](#order-of-work) are built
(backends for iroh apps, signed apps from https, local bundles, [releases
and updates](#releases-and-updates)); see [What was built](#what-was-built)
for where the code chose details. Where this disagrees with [design.md](design.md) or [protocol.md](protocol.md),
those describe what exists today.

Today an app is one iroh server: its pages are loaded from it at
`http://<endpoint id>.alt` and talk only to it. This proposal splits that
into two parts:

- **The app**: where its pages come from. Exactly one per app, and it fixes
  the app's origin.
- **Backends**: iroh servers the app's pages talk to. Zero or more per app,
  added by the user for that app.

That allows a client that is deployed once and talks to several backends,
for example a static site built and published by CI, used with each
user's own servers.

```
 Phone: one app                                              
┌─────────────────────────────────────────────────┐          
│ http://<app id>.alt          pages, from the    │◄── iroh server, or signed
│        │                     app's source       │    files fetched over https,
│        │ fetch / WebSocket                      │    or a local bundle
│        ├──► http://<B1>.<app id>.alt ───────────┼──► iroh server B1
│        └──► http://<B2>.<app id>.alt ───────────┼──► iroh server B2
└─────────────────────────────────────────────────┘          
```

## The model

- **An app has one origin**, `http://<app id>.alt`, and a source:

  | Source | App id | Pages come from |
  |---|---|---|
  | iroh (today's apps) | the server's endpoint id | the server, through the tunnel |
  | signed, https | the publisher's key | files listed in a signed manifest, fetched over https and verified |
  | signed, local | the publisher's key | the same, from a bundle file on the phone |

- **An app has zero or more backends.** Each is an iroh server (paired or
  open mode), added by the user to that app. A backend added to two apps is
  two separate backends: separate hostnames, separate phone identities,
  separate pairings. One app never has any way to use another app's
  backends.
- **An iroh app's own server is its first backend**, listed with the
  others (id, connection state, identity), but reached at the app origin
  rather than at a backend hostname. Its pages keep making same-origin
  requests, as today.
- **Today's apps are exactly the case "iroh source, one backend: itself"**:
  same hostname, same phone identity, same pairing. Nothing changes for
  them.

## Hostnames

```
app:      <app id>.alt                    52 + 4 characters
backend:  <backend id>.<app id>.alt       109 characters
```

Both ids are Ed25519 public keys in z-base-32, as today.

- **Deterministic, not random.** The names follow from public ids, so they
  are the same on every phone. A backend operator can allowlist the app's
  origin (`Origin: http://<app id>.alt`), and `Host` tells the backend its
  own id and which app is calling. Secrecy isn't needed: the extension
  enforces who may reach a host (below).
- **Same site within an app.** Gecko treats `.alt` as a public suffix, so
  the site of `<backend id>.<app id>.alt` is `<app id>.alt`. An app and its
  backends are one site; different apps are different sites. Inside an
  app, backend cookies are first-party and `SameSite` works normally.
- **Cross-origin within an app.** Backends are other origins, so requests
  to them need CORS (see [Backends](#backends)).
- This uses the subdomain level that was reserved for several apps under
  one endpoint (`notes.<id>.alt`, and the `"app"` field of `StreamHeader`).
  That reservation is dropped. Several apps from one server would be
  several added apps, or something a backend advertises later.

## Phone identities

The phone's key for a backend is derived from the app and the backend:

```
app == backend:  derive_key("kith client key v0", master || backend id)              (today's)
app != backend:  derive_key("kith backend key v0", master || app id || backend id)
```

- The first line is today's derivation, so existing pairings keep working.
- A backend can't link the phone's identities across apps, or to the
  phone's identity for the backend's own app, any more than it can today
  across servers.
- A phone that uses backend B in two apps appears twice in B's client list.
  The pairing label should name the app ("Pixel · Notes client").

## Isolation in the browser

The extension's cross-app rule becomes a site rule: **a request to a `.alt`
host goes out only if the host's site equals the site of the request's top
level document** (for workers and service workers, their own origin's
site). Everything else about it stays: checked in `webRequest.onBeforeRequest`
and in the proxy filter, refused requests going to the dead proxy,
redirects included.

- Backend hosts are never loaded top level. The window never leaves the
  app origin, and a navigation to a backend host is dropped.
- Frames of backend hosts stay refused, as frames of other apps are today.
- Every backend host goes on `dom.securecontext.allowlist` (exact host
  match), so requests to it count as a secure context.
- Since the site is the trust unit, a backend can set cookies for
  `Domain=<app id>.alt` that the app and its other backends receive
  (cookie tossing). Apps that add backends from parties they don't trust
  should use `__Host-` cookies or no cookies (the phone's iroh identity
  already authenticates every request to a backend).

## Backends

### Adding one

A backend is added to a specific app, with the same links as today
(`kith://add?ticket=…[&invite=…]`):

- from the app's menu ("Add backend…": paste or open a link), or
- from the page: `kith.addBackend(link)` opens a native sheet in Kith
  ("Let *App* connect to *Server* as you?"). The page can't add one without
  the user confirming in Kith's own UI, and it learns nothing unless they
  do.

With an invite, the phone pairs with the `(app, backend)` identity.
Removing a backend clears its hostname's data; removing the app clears the
whole site.

### What the backend sees

- `Host: <backend id>.<app id>.alt` and `Origin: http://<app id>.alt`.
  Frameworks that check the host must accept it.
- CORS: the backend answers `Access-Control-Allow-Origin: http://<app id>.alt`
  for apps it serves (plus `Access-Control-Allow-Credentials` for cookies),
  and handles preflights.
- **`StreamHeader` gains `"from": "<app id>"`** (absent when the app is the
  backend itself). Apps embedding `kith-server` get it in `ClientInfo`. It
  is the phone's claim, so it can be trusted as much as the phone, but it
  doesn't depend on the browser: it also holds for `kith socks` on a
  desktop, where no extension checks anything. `kith-server` can offer a
  CORS layer that allows exactly the `from` app's origin.

### `window.kith`

- `kith.connection` stays the app's own server's connection, for iroh apps.
  Signed apps have no own server; it is undefined there.
- `kith.backends`: the app's backends, each with its id, base URL
  (`http://<backend id>.<app id>.alt`), name and a `KithConnection` with the
  same states and `generation` semantics as today.
- `kith.addBackend(link)`, as above.

Exact types go into [`web/kith.d.ts`](../web/kith.d.ts) once built.

## Signed apps

### The manifest

A signed app's source has a file `kith.manifest` at its root: one header
line, then the manifest as JSON.

```
kith-manifest-v1 <publisher key, z-base-32> <signature, base64url>
{
  "version": 42,
  "fallback": "/index.html",
  "files": {
    "/index.html": { "sha256": "…" },
    "/assets/app-3f9a.js": { "sha256": "…" },
    "/manifest.webmanifest": { "sha256": "…" }
  }
}
```

- **The signature** is Ed25519 by the publisher key over
  `"kith-manifest-v1\0" || body`, where body is every byte after the first
  `\n`. Verifying is: split at the first `\n`, check the header, verify,
  and only then parse the JSON. Nothing needs a canonical form.
- **The context prefix** keeps a manifest signature from ever counting as
  something else signed by the same key (an iroh endpoint's TLS handshakes,
  its pkarr records), and versions the format.
- **One file**, so there's no window where a manifest and a separate
  signature disagree, and `cat` or a browser shows the manifest as it is.
  The signature breaks if anything rewrites line endings; it's generated in
  CI after the build and served as is.
- **`version`** must increase. Kith never accepts a version lower than or
  equal to the one it has.
- **`files`** lists every file the app may serve, with its SHA-256. A
  request for a path ending in `/` gets `index.html` in that directory.
- **`fallback`** (optional): served for navigations (`Sec-Fetch-Mode:
  navigate`) to unlisted paths, for single-page apps with client-side
  routing. Other unlisted paths are 404.
- Name, icons, display mode and colours stay in the standard web app
  manifest, which Kith already reads. `kith.manifest` is only about
  identity and integrity.
- The header carries the key, so verifying needs no parsing, and when the
  add link already gave the key, a manifest with another key is refused
  before its body is read.

### Serving

Kith doesn't proxy a signed app's pages to its source. It **fetches the
files the manifest lists, checks their hashes, keeps them in a store on
the phone and serves them itself**:

- The tunnel's connector answers `<app id>.alt` from the store with a small
  HTTP server, instead of dialling. The extension needs no change: it
  already sends every `.alt` request to the tunnel.
- Responses carry `Content-Type` (from the file extension), `ETag` (the
  hash) and `Cache-Control: no-cache`, so the browser's cache and service
  workers revalidate cheaply.
- Only `GET` and `HEAD`. The query string is ignored when looking up a
  file.
- The app works offline from the store, with or without a service worker.

This is why the https source needs no HTTP rewriting (`Host`, `Location`,
`Set-Cookie`): the page never talks to the static host. Kith fetches from
it like a download.

### Sources and updates

- **https:** a base URL; the manifest is `<base>/kith.manifest` and each
  file `<base>/<path>`. Redirects are followed (static hosts redirect
  trailing slashes and so on): the hashes guarantee the bytes, so where they
  come from only matters for availability and privacy.
- **Local:** a `.kith` file (a zip with `kith.manifest` and the files),
  opened with Kith. Same verification, same store. There is no source to
  check: a newer file of the app, opened later, updates it.
- **Installing** fetches every listed file before the app is added.
- **Updating:** when the app is opened (at most hourly) and on Try again,
  Kith fetches the manifest. If it is validly signed by the same key and
  has a higher version, Kith fetches the new and changed files and switches
  to the new version only when all of them are present and verified. It
  applies at the next page load; the old version's files are removed after
  that.
- **Deploying:** upload the files first and `kith.manifest` last. A
  manifest that arrives early just fails to install until its files are
  there; Kith keeps the old version and tries again later.
- **Tooling:** `kith sign <dir> --key <file>` hashes a build output
  directory, writes `kith.manifest` and signs it. `kith manifest show
  <url|file>` verifies and prints one. The key can come from a CI secret,
  or be kept offline so that compromising the static host or CI alone can't
  ship code.

### Adding a signed app

```
kith://add?app=<publisher key>&src=<https base URL>
```

Kith fetches the manifest, requires its key to be the one in the link,
installs the files, and shows the add sheet with the name and icon from the
web app manifest, the key's fingerprint and the source's host. The link is
the trust anchor, as tickets are for iroh apps. Adding by bare URL would
trust whatever key the manifest has on first use (and show its
fingerprint).

A `.kith` file has no link: its manifest's key is trusted on first use, and
the add sheet shows its fingerprint. After that the key is the app: a file
signed by another key is another app.

### Same key, two sources

An Ed25519 key can be both an iroh endpoint's key and a publisher key. The
origin is the key in both cases, so an app can move from being served by
its iroh server to being a signed app (or back) and keep its origin and
storage. How Kith offers that is left open.

## Releases and updates

Step 4. Signed apps update today, but only from a directory of files on a
static host, only while the app is open, and silently. Publishers build in
CI and publish releases; users should see that updates work, and when they
don't.

### Sources a manifest declares

Two optional manifest fields:

```
{"version": 43,
 "source": "https://github.com/alice/notes/releases/latest/download/",
 "bundle": "notes.kith",
 "files": {…}}
```

- **`source`**: the base URL updates come from, with the same rules as an
  add link's `src`. An app installed from a `.kith` file with a `source`
  updates from there, and a publisher can move hosting by shipping one
  version that names the new place, without sharing new links.
- **`bundle`**: the source has the whole app as this one `.kith` file
  (a file name, no `/`) next to `kith.manifest`, instead of a directory of
  files. That fits hosts with flat file lists, GitHub Releases foremost:
  `releases/latest/download/<name>` always answers with the newest
  release's file.

Which source a phone uses:

- It remembers one source per app: the add link's `src`, or none for an
  app from a file.
- A check asks every known source, at most two: the one the newest
  manifest declares, and the remembered one if it differs. The newest
  validly signed manifest wins, and the source it came from becomes the
  remembered one. So a source a release names takes over once it works,
  and a typo in `source` strands no one: the old source keeps answering,
  and the failure shows (below).
- **Escape hatch:** a link with the app's key and another `src`, or a
  `.kith` file, opened by the user for an app they have, updates it from
  there; a link's `src` becomes the remembered source. The app info
  dialog offers both, "Update from a link" and "Update from a file".

### Cheap checks

- A check fetches only `kith.manifest`, with the `ETag` or
  `Last-Modified` of the last one it processed from that URL; an
  unchanged manifest is a `304` with no body. GitHub release files, Pages,
  S3 and nginx all answer conditional requests. Validators are only kept
  for a manifest whose update was fetched completely, so a failed
  download is retried.
- Only a higher version downloads anything else: changed files from a
  directory source (files are kept by hash), the bundle from a release
  source. The bundle's manifest must be the one checked, byte for byte (a
  release still uploading fails and is tried again).
- **Ranges into the bundle**: a zip compresses each entry by itself and
  lists them at its end, so an update fetches the file's start (its
  length, and the manifest, which `kith bundle` writes first) and its end
  (that list) with a `Range` request each, then only the entries whose
  hashes the phone lacks, in merged ranges, into a sparse local copy that
  the zip reader opens as usual. It falls back to the whole file when the
  server answers `200`, when most bytes changed, or on a first install.

### Publishing from CI

- `kith sign --src <url>` writes `source`; `--bundle <name>` writes
  `bundle`. The publisher key comes from `--key <file>` or the environment
  (`KITH_PUBLISHER_KEY`, hex), so a CI secret works as it is.
- [web-apps.md](web-apps.md) has a GitHub Actions workflow: build, sign,
  `kith bundle`, then a draft release with `notes.kith` and
  `kith.manifest`, published once both are uploaded. The add link is
  `kith://add?app=<key>&src=https://github.com/<owner>/<repo>/releases/latest/download/`.
- Versions are the Unix time by default. `latest` is the newest
  non-prerelease, and phones ignore lower versions, so re-running an old
  workflow rolls nothing back.

### Updates on the phone

- **In the background**: a daily WorkManager job, on an unmetered
  network and not on low battery, checks every signed app with a source
  and downloads what is new. It uses the signed-app store only, without
  the tunnel's iroh endpoints. Page loads still check (at most hourly).
- **Automatic**: a downloaded version applies at the app's next page
  load, as now. An open window shows a bar, "Version N is ready", with
  Reload.
- **The list** shows "Update ready" for an app with a staged version, and
  "Update failed" when the last check failed; its menu has "Check for
  updates" for every app.
- **App info** shows the source, the version (and one waiting), when the
  last check ran and what it found or why it failed: no answer, a bad
  signature, a file that doesn't match, a declared source that doesn't
  work. "Check for updates", "Update from a link" and "Update from a
  file" are there.
- **Pages**: `window.kith.update` (`{version, ready}`: the version served
  and one waiting, if any) and an `updateready` event, so an app can offer
  its own reload.
- No system notifications: updates apply by themselves, and failures
  show where the user looks for them.

### Privacy

Each check tells the source's host the phone's IP address, once a day per
app at most from the background job. Publishers should know that their
host sees this; users see the host in app info.

## What was built

All four steps. Where the details above left a choice, this is what the
code does:

- **The manifest** (`kith_proto::SignedManifest`): paths are absolute and
  decoded (`/a b.txt`), without empty, `.` or `..` segments, `\`, `?`, `#`
  or control characters; `/kith.manifest` is reserved. At most 20,000
  files and 4 MiB of manifest; each file at most 256 MiB.
- **Serving** (`tunnel_core::signed`): Kith also serves the manifest at
  `/kith.manifest`, so a page can read its own version. Responses have
  `X-Content-Type-Options: nosniff`; `If-None-Match` gets a 304. No range
  requests yet. Navigations are recognized by `Sec-Fetch-Mode: navigate`
  (or, without Fetch Metadata, an `Accept` with `text/html`).
- **Updates** apply at the next top-level page load (`Sec-Fetch-Dest:
  document`), not on a frame's or subresource's request. The same load
  starts a background check when none started within the hour; the
  version found applies at the load after. Files are stored by hash, so
  an update fetches only changed ones; files neither the served nor the
  staged version lists are deleted when a version is applied. The app
  info dialog has "Check for updates".
- **Sources**: `https://`, or `http://` on a loopback host (for testing:
  `adb reverse` makes the computer's port the phone's). Requests send
  `Cache-Control: no-cache` and follow redirects; TLS uses Mozilla's root
  store (webpki-roots), not the system's, so user-installed CAs don't
  count.
- **On the phone**: files live in the tunnel's storage directory
  (`no_backup/signed/<key>/`), so they aren't in backups; restoring the app
  list on a new phone installs signed apps again from their source, and a
  window's Try again does the same if that failed. Signed apps have no
  status pill, connection sheet or "Connection" menu item.
- **`kith sign`** defaults the version to the Unix time in seconds, so
  every build is newer without keeping state. `kith socks --add` takes
  signed apps' links too, so desktop Firefox can use them.
- **Checks**: `cargo test -p tunnel-core --test signed`, and check 14 of
  `desktop-check` and `device-check` (a signed page served from loopback,
  with a backend).

Step 3, local bundles:

- **The bundle** (`tunnel_core::bundle`): a zip, deflated or stored, with
  `kith.manifest` at its root and each listed file at its path without
  the `/`; other entries are ignored. Files are looked up by the signed
  manifest's paths and stored by hash, so entry names never become file
  system paths. `kith bundle <dir> <out.kith>` packs a signed directory
  (checking every hash, so a file changed since `kith sign` is caught),
  reproducibly: no timestamps, the manifest's order.
- **Installing** (`SignedApps::add_bundle`): the same store and checks as
  an https source. A new app has no source; its saved link is
  `kith://add?app=<key>`, which adds it on each start from the store and
  can't install it (`NoSource`): after the store is lost, only opening the
  file again does. For an app the phone has, from either source, a higher
  version is staged like an update from its source (and the source stays);
  the same or a lower one changes nothing. In the tunnel, an https link
  for an app from a file gives it that source; the phone doesn't offer
  that yet (the link of a saved app just opens it).
- **On the phone**: `.kith` files come in as `VIEW` intents with a
  `content://` URI (Kith registers for `application/vnd.kith.bundle`,
  octet-stream and zip, as senders rarely know the type), or from **Open
  file** in the Add app dialog. Kith copies the file to its cache (at most
  1 GiB), checks the manifest and shows the add sheet: fingerprint,
  version, file count. A file of a saved app shows "Update …?" if it is
  newer, and just opens the app otherwise; after an update the app's
  window reloads if it is open. A file whose key is a saved *iroh* app's
  is refused for now (see [Same key, two sources](#same-key-two-sources)).
  App info shows the source as "A file" and has no update check.
- **Checks**: `cargo test -p tunnel-core --test signed` (bundles too), and
  check 12b of `device-check --ui`.

Step 4, part 1 (releases):

- **The manifest** has `source` and `bundle` as above; `kith sign --src`
  writes `source` (so the add link's source is also where updates come
  from) and `--bundle` writes `bundle`. `kith bundle` warns when the file
  it writes isn't named as the manifest says.
- **Sources** (`tunnel_core::signed`): the remembered source and the
  validators of the last manifest processed per URL are in
  `<app>/source.json`. On a restart it wins over the add link's `src`; a
  link's `src` given for an app that is added (the escape hatch) replaces
  it. A check asks the newest manifest's declared source and the
  remembered one, takes the newest answer (the declared one on a tie),
  and remembers the source that answered with a version at least as new
  as the app's. Validators aren't sent for a version above the app's
  newest (one whose files went missing), and are kept only once an
  answer is fully processed.
- **Bundle sources**: the bundle is downloaded (at most 1 GiB) to a
  temporary file in the app's directory, and must hold the manifest the
  source served, byte for byte; it is downloaded only if a listed file is
  missing.
- **Checks**: `cargo test -p tunnel-core --test signed`: a release source
  with one bundle (and one whose bundle lags its manifest), `304`s through
  a redirect and after a restart, a declared source taking over (and a
  typo not), and a link or a file rescuing an app.

Step 4, part 2 (the phone's side):

- **Each check is kept** (`source.json`): when, the result (up to date,
  staged, or failed: no answer, a release still uploading, something that
  isn't the app, no source), a warning when one source failed while
  another answered, and when a check last worked. A bundle whose manifest
  isn't the source's is "incomplete", not invalid: a release uploading.
  The tunnel announces every change (a check, a version staged or
  applied) to the app (`Tunnel::set_signed_listener`).
- **The escape hatch** is `SignedApps::update_from`: the source given
  must answer with a manifest signed by the app's key, and only then
  becomes the remembered one; one that doesn't changes nothing, not even
  the last check. Adding the link of an app that is added no longer
  changes its source. On the phone: tapping a signed app's link with
  another source asks "Update …?", and app info has "Update from a link"
  (the link, or the https address) and "From a file". The saved link
  follows, for installing again.
- **The background job** (WorkManager, `UpdateWorker`) is scheduled while
  a signed app is saved: daily, the first after 12 hours, unmetered and
  not on low battery. It starts the list and the tunnel without the
  GeckoRuntime; the tunnel creates iroh endpoints only to dial, so it
  dials nothing.
- **What shows**: the window's bar "Version N is ready" with Reload and
  Later; the list's "Update ready", and "Updates failing" when a check
  failed for any reason but no answer, or the source hasn't answered for
  three days; the list's menu "Check for updates"; app info's "Last
  check", the failure's details and a source's warning.
- **Pages**: `window.kith.update` (`version`, `ready`) and `updateready`,
  for signed apps only (web/kith.d.ts).
- **Checks**: `cargo test -p tunnel-core --test signed` and the FFI's
  tests; check 14f (`window.kith.update`) and 12c of `device-check --ui`
  (a release source end to end, the background job run by hand).

Step 4, part 3 (ranges into the bundle, `tunnel_core::ranged`):

- **Only updates** use ranges: a bundle source's first install gets the
  whole file. An update asks for the first 64 KiB, which gives the
  file's length (`Content-Range`) and its manifest, then the last 64 KiB
  (the end record and, for most apps, the whole list of entries) and the
  rest of the list if it is longer. Not a suffix range (`bytes=-N`):
  GitHub's release files answer those with a `501`.
- **Entries** span from their local header to the next entry's (or the
  list), from the list alone; the manifest's entry and those of files the
  phone lacks are fetched, joined when at most 32 KiB apart, and at most
  32 requests (the smallest gaps are joined first). Later requests go to
  the URL the first one was redirected to (a release's file, not
  `latest`), and each answer must be a `206` of the same length and
  `ETag`.
- **The whole file** instead: when the first answer is a `200` (it is
  kept), when the start, the end and the entries would be over half the
  file, for a zip64 archive or one with bytes before its first entry,
  and once when a range is answered otherwise (a capped range, the file
  replaced meanwhile). The sparse copy is then checked as the whole file
  is: its manifest must be the source's, each entry is checked against
  its hash.
- **Checks**: `cargo test -p tunnel-core --test signed`
  (`updates_fetch_only_the_bundles_new_entries`: through `latest`
  redirects, a host without ranges, most bytes changed; the test host
  answers suffix ranges with a `501`, as GitHub does) and unit tests of
  the zip's end record, `Content-Range` and merging; 12c of
  `device-check --ui` (installed whole, updated by three ranges). Tried
  against a GitHub release's zip by hand: an entry in its middle cost its
  start, its end and one 7.5 KB range of 2 MB.

## Alternatives considered

- **One identity per backend, shared by apps through grants** (the app asks
  for access to B, the user grants it). Needs a consent model and lets one
  app act on pairings another app made. Per-app backends avoid both by
  construction.
- **Backends at their own `<backend id>.alt`, shared by apps, told apart by
  SOCKS username per app.** Works, but relies on Gecko partitioning
  third-party cookies and connection pools by top-level site, and a
  connection reused across apps would send a request under the wrong
  identity. Separate hostnames rule that out.
- **Random per-phone backend hostnames.** Avoid sharing as well, but
  `Origin` and `Host` become meaningless to backends, so they can't check
  them.
- **Loading https apps directly at their https URL.** Calls to
  `http://*.alt` would be mixed content (to be verified in Gecko), the
  window rules would need an https variant, and the code would be whatever
  the static host serves at the time. Serving signed files from `.alt`
  avoids all three.
- **A transparent proxy from `.alt` to the https host.** Needs `Host`,
  `Location` and cookie rewriting, and gives no integrity. Superseded by
  serving verified files.
- **Unsigned manifests**, with an id derived from the URL. Ties the origin
  to the host and gives no integrity. A key claimed without a signature
  would let any site take another app's origin.
- **Signature inside the JSON**: needs a canonical form. **Detached
  `.sig` file**: can disagree with the manifest during a deploy or through
  caches. **Base64 envelope**: unreadable.

## Open questions

- Whether open-mode (dumbpipe) servers can be backends. Probably yes; they
  have no identity to derive.
- Response headers from the manifest (`Content-Security-Policy` and
  others).
- Large apps: fetching files on first use instead of at install.
- Publisher key loss and rotation: as for servers, a new key is a new
  origin.
- Range requests, for media in signed apps.
- Sharing a `.kith` file to Kith (`SEND`), besides opening it.
- `kith socks` on a desktop: the same hostnames, so the same client works
  there.

## Order of work

1. **Backends for iroh apps.** Hostname parsing to `(app, backend)` in the
   tunnel, the new key derivation, the site rule in the extension, the
   allowlist, `kith.backends` and adding a backend, `from` in
   `StreamHeader`. Testable with the existing e2e setup and a second test
   server.
2. **Signed apps.** The manifest format and `kith sign` in `kith-proto` and
   the CLI, the store and the file server in the tunnel, https fetching and
   updates, the add link.
3. **Local bundles**, on top of 2.
4. **Releases and updates**, in three parts:
   1. `source` and `bundle` in the manifest, source selection, conditional
      checks, bundle sources; `kith sign --src --bundle` and the key from
      the environment; the GitHub workflow.
   2. The phone's side: the background job, the window's bar, the list's
      states, app info with the last check and the escape hatches,
      `window.kith.update`.
   3. Range requests into bundles.

All four are built.
