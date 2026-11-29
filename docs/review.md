# Review findings (2026-11-28)

A review of the `apps-and-backends` branch from three sides (security, UI
and UX, the APIs app authors use), with the docs in scope throughout. The
security side found nothing critical: manifest verification, files stored
by hash, key derivation, the SOCKS proxy's credentials, the extension's
cross-app refusal and the Android exports held up. What's left is tracked
here; tick an item when its fix lands, and delete this file once it's
empty (anything deferred moves to [roadmap.md](roadmap.md)).

## First

- [x] **Pages start Kith's own actions without a tap.** `onLoadRequest`
  and `leave` (`AppActivity.kt`) don't look at `hasUserGesture` or
  `isRedirect`: a script or a 302 can hand intents to other apps, bring
  other apps' windows forward, and fire `kith://add` (not in
  `LOCAL_SCHEMES`), which shows Add / Pair again / "Update from a new
  source". `HomeModel.submit`/`openBundle` replace a confirm sheet that is
  showing, so a page can swap it just before a tap.
- [x] **"Update from a link" switches to a source with an older version.**
  `SignedApps::update_from` remembers any source whose manifest has the
  app's key, whatever its version; `update()` only moves to a newer one.
  A mirror of an old release could freeze an app.
- [x] **The CSRF advice refuses every backend request.** `web-apps.md`,
  the kith-server README and `stream.rs` say to accept `Sec-Fetch-Site:
  same-origin` or an `Origin` equal to your own; a backend gets
  `same-site` and the app's origin. `kith.d.ts` reads as if backends send
  CORS headers by themselves; kith-server has none and no example shows
  how.
- [x] **A cache-first service worker stops a signed app's updates.** A
  staged version is applied when a page load reaches Kith (`signed.rs`,
  `is_page_load`); workbox / vite-plugin-pwa answer navigations from their
  cache. Undocumented.
- [x] **`kith sign` mistakes.** A mistyped `--key` path makes a new key
  (a new app); a `kith.manifest` signed by another key is overwritten;
  dotfiles, symlinks out of the directory and a key file inside it are
  signed and shipped.
- [x] **Release builds log user data.** `Prompts.kt` logs prompt text,
  choices and file names; `AppActivity` logs `LOAD_ERROR` with the full
  URL. Comments say release builds don't log URLs.
- [x] **"Updates failing" during a normal upload.** `failing()`
  (`Updates.kt`) gives only UNREACHABLE the grace period, so a release
  that is still uploading (INCOMPLETE) shows as failing at once.
- [x] **Rotating the phone resets the list screen's dialogs.**
  `HomeActivity` has no `configChanges`: Add server and App info lose
  their input and state, and "Check for updates" is cancelled midway.
- [x] **design.md "re-running an old workflow rolls nothing back" is
  wrong.** The version is the signing time, so an old commit published
  again is the newest version. Recommend the commit time.

## Next

- [x] **Resource bounds.** No cap on an app's total size (20,000 × 256 MiB;
  deflate expands ~1000:1); `respond` reads whole files into memory (large
  files can take the process down); the zip central directory is loaded
  whole; `bundle.*.tmp` is left behind when the process is killed.
  Documented rather than capped (design.md "Sizes"): apps are ones you
  chose to add. Left as robustness fixes:
  - [ ] Serve files as a stream (and ranges) instead of reading them
    whole.
  - [ ] Remove a signed app's leftover `*.tmp` files when it's opened.
- [ ] **Signed apps' offline and removed screens** talk about servers and
  invite links (`Recovery.kt` NoSource → Unreachable, `OfflineScreen.kt`).
- [ ] **A signed app's install can't be cancelled** while it downloads
  (`HomeModel.dismiss` ignores it while adding).
- [ ] **Wording.** Adding a `.kith` file says "checked against the
  publisher's signature" though the key is trusted on first sight; errors
  still show as "Something went wrong: …"; the InvalidApp text is jargon.
- [ ] **Extension:** a top-level load whose `originUrl` has no host (a
  sandboxed frame, `data:`) is let through (`crossAppRefusal`); Kotlin
  stops it today.
- [ ] **DNS prefetch** may resolve `.alt` names outside the proxy
  (`network.dns.disablePrefetch`, `network.predictor.enabled`,
  `network.http.speculative-parallel-limit`); check on a device.
- [ ] **Source fetches follow redirects from https to plain `http://`.**
- [ ] **Page API.** `kith.update` can be undefined for a moment after
  load, with no event when it appears; a page can't learn the version it
  was loaded from; `addBackend` errors are free text and several are
  undocumented (window not in front, the app's own server, bfcache, a
  hidden window resolving `null`); re-pairing through `addBackend` isn't
  documented; no feature detection beyond `window.kith`; signed apps get
  no offline signal; the d.ts opening still says one iroh connection.
- [ ] **`/about` doesn't resolve to `/about/index.html`** in signed apps
  (Hugo, Astro and the like).
- [ ] **A backend's invite scanned with the camera** adds it as its own
  app and uses up the invite.
- [ ] **Rust crates before a first publish:** `#[non_exhaustive]` on
  `ClientInfo`, `StreamHeader`, `Manifest` and the error enums; missing
  docs (52 public items in kith-proto, 12 in kith-server); re-export
  `AppLink`/`Link`; README example not compiled; `PairRequest` doesn't say
  which app; cap `version` at 2^53−1 (JS, Kotlin `toLong`).
- [ ] **Manifest feature requirements** (`requires`/`min_kith`) before
  response headers ship, so older Kith doesn't silently drop them.
- [ ] **Developing on a desktop.** `kith socks` always wants a password,
  which browsers' proxy settings can't give; no `window.kith` shim; the
  signed-app dev loop isn't written down.
- [ ] **CI example:** `cargo install --git` from unpinned HEAD; `-rc`
  tags become latest; no post-publish check that fetches what a phone
  would.

## Polish

- [ ] Accessibility: every string hard-coded (no `strings.xml`); busy
  spinners lose their label for TalkBack; the status pill and update bar
  aren't live regions; the pill is ~34dp tall; the status dot is colour
  only; `InfoRow`'s fixed 120dp label column at large font scales.
- [ ] The add button covers the last row's menu (no bottom padding).
- [ ] Inconsistent labels: "Update from a link" / "From a file" / "Open
  file"; "Checking…" during any action; "Can't add this file" for updates.
- [ ] No feedback when opening an older or the same `.kith` file.
- [ ] "Check for updates" in the list: no progress, "Checked 2" counts
  failures.
- [ ] Remove dialog: doesn't mention backends' data, that a file-only app
  needs its file again, or that the server still lists the phone.
- [ ] Backend removal says re-adding needs a new invite; the derived key
  is still on the server's list.
- [ ] Empty state mentions `kith serve invite`.
- [ ] CLI: `kith sign` prints only JSON (no link line, no `--qr`); no
  command prints the fingerprint the phone shows; `serve clients` shows
  64-character ids and `-` labels; top-level help is thin and lists
  `socks` first.
- [ ] `kith sign` doesn't enforce the per-file limit; no `--exclude`.
- [ ] No COOP/COEP on signed apps (no `SharedArrayBuffer`, no sqlite-wasm
  OPFS); note it with "Response headers from the manifest".

## Docs

- [x] Isolation: third-party iframes an app embeds can send requests with
  the phone's identity, to the app and its backends.
- [x] "The window never navigates away" should say what a page can still
  start (see the first item).
- [ ] design.md facts that don't match the code: the backend confirm
  sheet's wording; the app's own server listed with its backends; links
  to other apps keep their path; the window reloads after an update from a
  file; `http://` only on loopback (redirects).
- [x] design.md "Sources": the escape hatch remembering an older source
  (until fixed).
- [ ] README: the add link is printed only with `--src`, inside the JSON;
  "Kith shows the app's name" at confirm shows "App xxxx-xxxx".
- [ ] web-apps.md: one section of update pitfalls (storage and service
  workers survive versions; updates apply on a full page load; a new key
  wipes data; a backend's `Host` has two labels; `--src` ends in
  `releases/latest/download/`, the asset name matches `--bundle`).
- [ ] Inherent limits worth stating: a compromised host can serve a stale
  version on first install; manifests don't expire (freeze); a version of
  `u64::MAX` ends updates.

## Test suite

The Rust crates have conventional unit and integration tests. Everything
else is tested only end to end: the Kotlin app (no `test` or `androidTest`
sources) and the extension go through `e2e/check.py`, one script that
drives the device with `adb input` and `uiautomator dump` (about a second
per look at the screen), reads logcat markers as its oracle, can't run a
part of itself, and isn't run in CI. A UI run takes about 16 minutes: 4
for the Nix build (release, plus the whole workspace's tests again), 12 on
the device. The aim: logic tested in seconds where it lives, and the
device suite kept for what needs a device.

1. Quick wins
   - [x] A quick local loop: `e2e/run.sh` runs the checks with `kith` and
     the test app from cargo's incremental build (the flake apps stay as
     CI's, whose `nix flake check` relies on the package's test phase).
   - [x] Extension unit tests with `node:test` (no dependencies):
     `crossAppRefusal` and the proxy decisions, as a table
     (`extension-test/`, in `nix flake check`).
   - [x] Kotlin JVM unit tests for pure logic: update status
     (`failing`/`listText`); in CI. Leave rules, manifests, the saved-app
     list and the pages' views moved to Rust (tunnel-ffi's
     `navigation.rs`, `web_manifest.rs`, `apps.rs`, `page_view.rs`),
     tested there.
   - [x] A seam in front of the `Kith` singleton so `HomeModel` (the add
     flow) can be tested: `AddBackend`, and `Kith.showForTests` for
     screens. Link parsing is Rust's (`inspectLink`), tested there.
2. The device suite
   - [x] `check.py` as pytest: a module per mode, a test per section,
     servers, device and added apps as fixtures, steps as subtests; `-k`
     to pick, `--durations`, JUnit XML (`e2e/test_*.py`, `kith_e2e.py`;
     `check.py` maps the old modes onto them).
   - [x] A faster driver: uiautomator2's on-device server for looking at
     the screen instead of `uiautomator dump`. The UI run went from about
     12 minutes to about 5.
   - [ ] Fewer logcat markers as the oracle: results from the test app's
     reports or debug hooks; logcat for diagnosis.
3. Screens and CI
   - [x] Compose screen tests on the JVM (Robolectric): add sheet, App
     info, the leave prompt, the arming delay, the list; screenshot tests
     (Roborazzi) for layout, verified locally, compared in CI.
   - [x] An emulator job in CI (Linux, KVM): a smoke subset on pull
     requests, the full suite nightly (the emulator job in `ci.yml`).
