> **Historical working notes.** What each step of development found, as it
> was recorded. It describes superseded designs and names: the `.iroh`
> suffix, a YAML pref config, the CLI as `tunnel` and check-runner modes
> such as `--iroh`, `--paired` and `--in-app` that no longer exist. See
> [design.md](../design.md) for the current design and
> [testing.md](../testing.md) for the current checks.

# Spike findings

Hostnames used `.iroh` until 2026-10-19 and `.alt` since; the results below
are written as they were recorded.

## Versions

- GeckoView pinned target: `org.mozilla.geckoview:geckoview:158.0.20261007201254`
  (current release, 2026-10-18).
- Bug 1918915 (mixed-content upgrades on allowlisted hosts) is
  `status-firefox158: fixed`. **Don't go below 158.** Firefox 157 doesn't
  have the fix.

## Gecko source facts (`dom/security/nsMixedContentBlocker.cpp`)

- `dom.securecontext.allowlist` is **exact host match** (comma-split,
  `Equals`). No wildcards.
- It is re-read on pref change (`RegisterCallbackAndCall(OnPrefChange)`), so
  hosts can be added **at runtime without a restart**, provided we can set
  prefs at runtime (Phase 1B: experiment API in the built-in extension).
- It only applies to the `http` and `ws` schemes.
- `.onion` uses a hardcoded suffix match behind
  `dom.securecontext.allowlist_onions`. This is the model for an upstream
  `*.iroh` suffix pref, if we ever want one.

## Phase 1A: desktop Firefox 158, direct TCP backend

Runner: `nix run .#desktop-check`. The extension, SOCKS auth and allowlist are
the same as planned for Android.

| Run | Result |
|---|---|
| allowlist only | 17/18. **3d HTML form post blocked by a prompt** |
| allowlist + `security.warn_submit_secure_to_insecure=false` | **18/18** |
| no allowlist (negative control) | 13/18. 2, 5, 6, 7 fail as expected (and 3d) |

Confirmed working through `proxy.onRequest` → SOCKS5 (user/pass, remote DNS):
page and assets, `isSecureContext`, POST JSON (200 KB), PUT binary (1 MiB),
multipart via fetch (1 MiB), HTML `<form>` multipart post, WebSocket
(text + 64 KiB binary), service worker registering and controlling the page,
`crypto.subtle`, a `Secure` cookie round trip, images (relative, absolute,
cross-origin `.iroh`), cross-origin fetch, EventSource, `sendBeacon`, and
non-`.iroh` traffic going direct.

WebSocket upgrades are routed by the `*://*.iroh/*` filter with no `ws://`
pattern needed. No CONNECTs to port 443 appeared in the SOCKS log, so there
were no https upgrades.

### New issue: insecure form submission prompt

`HTMLFormElement::DoSecureToInsecureSubmitCheck` exempts loopback, https-like
and `.onion` action URLs, but **doesn't check `dom.securecontext.allowlist`**.
So an allowlisted page (a secure context) that POSTs a top-level `<form>` to
its own `http://*.iroh` origin gets a "sent over an insecure connection"
prompt. In GeckoView this becomes a `PromptDelegate` button prompt. On desktop,
dismissing the prompt cancels the submission. **In GeckoView 158, a dismissed
`ButtonPrompt` lets the submission go ahead** (seen on device, see Phase 1B),
so on Android this is a scary prompt rather than a broken form.

Options:
1. Set `security.warn_submit_secure_to_insecure=false` (verified fix, and
   what the app does now). It is global, so real https→http form posts lose
   the warning too.
2. Auto-accept this prompt in `PromptDelegate` only when the page is `*.iroh`.
   That depends on matching the prompt, which is fragile.
3. Upstream: add the allowlist check next to `IsPotentiallyTrustworthyOnion`.
   Worth filing a bug whichever option we choose.

## Phase 1B: GeckoView 158 on a a physical phone (a recent Samsung, Android 16)

Runner: `nix run .#device-check` (install first with
`cd android && ./gradlew installDebug`). The test app and proxy run on the
host, and the phone reaches them through `adb reverse`. The app gets the proxy
port and credentials as intent extras and passes them, with the prefs, to the
built-in extension over native messaging. Each run starts with `pm clear`, so
the prefs have to be applied at runtime.

**Result: 20/20** (the 18 page and direct checks plus two Phase 1B checks).

- **The experiment API works in a GeckoView `ensureBuiltIn` extension.** The
  extension sets `dom.securecontext.allowlist` and
  `security.warn_submit_secure_to_insecure` through `Services.prefs`, and the
  app reads the values back in the ack. The runtime starts with no allowlist,
  the extension sets it, and the next page load is a secure context. **No
  config YAML and no restart are needed**, so per-NodeId hostnames are viable
  again.
- **Native messaging:** the extension's `connectNative` can run before the app
  has registered its delegate. The extension retries on disconnect, and the
  app sends config in reply to the extension's `ready` message.
- **Fail closed:** with no config, `http://myapp.iroh/` fails with
  `LOAD_ERROR` after the extension's 10 s wait. Nothing reaches the proxy or
  the app.
- The prefs persist in the GeckoView profile (`prefs.js`). The app must
  always send the full host list on start, otherwise removed hosts stay
  allowlisted.
- **Reliability:** 5 of 6 clean-profile runs passed. In the one failure the
  page never reported results, and its logs were overwritten before we could
  look. Pass a separate `--out` per run when soak-testing. If it happens again, check
  the screen lock or how long the first run after `pm clear` takes.

### Build notes

- GeckoView 158 requires **compileSdk 37.2** (`compileSdk { version =
  release(37) { minorApiLevel = 2 } }`) and build-tools 37.
- AGP 9.4 bundles Kotlin 2.2, which can't read GeckoView's Kotlin 2.4
  stdlib. Put KGP 2.4.21 on the classpath (root `build.gradle.kts`).
- The debug APK is about 400 MB (GeckoView for arm64 + x86_64, unstripped).
  Drop x86_64 from device builds if install time starts to matter.

## Phase 2, step 1: dumbpipe over iroh

`IrohConnector` in `tunnel-core` sends each SOCKS connection to an iroh
endpoint, and `tunnel socks --dumbpipe <ticket>` exposes it. Hosts are
`<z-base-32 endpoint id>.iroh` (`EndpointId::to_z32`), and only registered
endpoints are connected. Runners: `--iroh` on both checks starts two
`dumbpipe listen-tcp` endpoints (one per origin) in front of the test app.

| Run | Result |
|---|---|
| desktop Firefox 158, `--iroh` | **18/18** |
| phone, `--iroh` | **20/20**, including fail closed |
| both, direct mode (regression) | 18/18, 20/20 |

On the phone the iroh hop still runs on the host (the phone reaches the proxy
through `adb reverse`). This proves the protocol, the long hostnames in the
allowlist and the origins; iroh on the phone is Phase 3.

### dumbpipe protocol (0.40 source; nixpkgs has 0.39, also works)

- ALPN `DUMBPIPEV0`. The dialler writes `hello` (5 bytes) on each new stream,
  because QUIC only announces a stream once data is sent on it.
- **`listen-tcp` accepts one bidi stream per connection**, then drops the
  connection when it's done. So each browser TCP connection costs a new iroh
  connection. Browsers keep connections alive, so a full check-page load used
  only **5 iroh connections**.
- Dropping the last handle closes a QUIC connection at once, which can lose
  data still in flight. Our stream keeps the connection open up to 5 s after
  finishing, until the peer acknowledges. An aborted stream is reset instead.

### Connection setup cost

- On direct paths a new connection opened in **1–10 ms** (median 2 ms) on
  loopback.
- In the first manual runs every connection took about 100 ms and every
  request about 220 ms. Disabling our relay brought that to 2–6 ms, so traffic
  was going through the relay. Later runs were direct without any change; the
  cause is unconfirmed (possibly the macOS firewall holding back the new
  `dumbpipe` binary's incoming UDP at first).
- From the iroh 1.3 source: the first packet of a connection goes to the relay
  and all known direct addresses at once, and the first reply wins. While
  another connection to the same endpoint is open, new connections go only to
  its selected path, so a relayed connection keeps later ones on the relay.
  Nothing persists once all connections close (the per-endpoint state lives
  60 s but forgets its selected path). There is no setting to prefer direct.
- **Implications:**
  - Paired mode should multiplex streams on one long-lived connection, so only
    the first stream pays for setup and later ones benefit from holepunching.
  - 0-RTT is supported (`Connecting::into_0rtt`, plus `into_0rtt` on the
    server) and would save a round trip on reconnects. The early data can be
    replayed, though, so it needs thought before use with HTTP.
  - We could upstream dumbpipe accepting several streams per connection; it
    would be backwards compatible.

## Phase 2, step 2: Kith paired mode

`kith-proto` (wire format, phone-side helpers) and `kith-server` (the server
SDK) implement the design in [design.md](../design.md). `IrohConnector` gains
`Paired` and `Auto` protocols and one endpoint per server, and the CLI gains
`tunnel serve` (+ `invite`, `clients`, `remove`) and `tunnel socks --add`.
Runner: `--paired` starts one `tunnel serve` per origin, makes an invite for
each and has the proxy pair through the `kith://add` links.

| Run | Result |
|---|---|
| desktop Firefox 158, `--paired` | **18/18** |
| phone, `--paired` | **20/20**, including fail closed; first tunnel 16 ms, the rest 0 ms |
| desktop direct and `--iroh` (regression) | 18/18 each |

- Each origin: **one pairing, one iroh connection**, all streams on it. The
  first tunnel took 251 ms (connect + welcome); the other four opened in 0 ms.
- The invite was used up (0 uses left); `secret.key` and `store.json` are
  owner-only.
- iroh offers several ALPNs in one attempt (`ConnectOptions::
  with_additional_alpns`), so `Auto` costs nothing over a plain connect.
- Removing a phone closes its live connection; removals by another process
  (`tunnel serve remove`) take effect within the server's 3 s revalidation.

### macOS firewall

The host (a Mac) had its application firewall on, with stealth mode. A newly built binary
that accepts incoming connections is blocked until someone answers the
"allow incoming connections?" prompt, so iroh only has the relay (about
100 ms per round trip here, even on loopback). This is the likely cause of the
slow first dumbpipe runs, and a paired smoke test (built while
nobody was at the host) stayed on the relay too. Allow `tunnel` and `dumbpipe`
or expect relay timings.

### Open points

- iroh 1.3 always sends QUIC keep-alives (5 s) and the builder can't turn
  them off, so closing idle endpoints (default 5 min) is what saves battery.
- A server that crashes (rather than shuts down) leaves a cached connection
  that looks alive until iroh's idle timeout (about 15–30 s). A CONNECT in that
  window succeeds at the SOCKS level and then fails. Phase 3's connection
  state work should cover this. (Noticed in 8 s since; see
  [Connection state](#connection-state-remembered-addresses-failing-fast).)
- A phone that isn't paired dials again on every CONNECT to learn that; a
  short negative cache would make "not paired" fail fast. (Cached since;
  see [Connection state](#connection-state-remembered-addresses-failing-fast).)
- Used-up and expired invites stay in the store (so pairing reports why);
  nothing prunes them yet. (Pruned since; see
  [Server SDK: invites, short links](#server-sdk-invites-short-links-examples).)

## Phase 3, step 1: the tunnel in the app

`tunnel-ffi` wraps the proxy in one uniffi object (`Tunnel`: tokio runtime,
`IrohConnector::with_n0`, SOCKS5 on 127.0.0.1 with random credentials). The
app starts it once per process from a master secret kept with the Android
Keystore, adds the `add` intent extra's links (pairing where they carry an
invite), sends the extension the in-app proxy and every host, then loads the
page. Runner: `--in-app` with `--iroh` or `--paired`; the host only runs the
test app and the servers.

| Run | Result |
|---|---|
| phone, `--paired --in-app` (7 runs) | **20/20** each; first tunnel 24–39 ms, the rest 0 ms; all direct |
| phone, `--iroh --in-app` (4 runs) | **20/20** each; first tunnel 11–24 ms (the first run's 0 ms was a logging gap, since fixed) |
| phone direct, `--paired`, `--iroh` (regression) | 20/20 each |

- **DNS:** iroh 1.3 reads Android's DNS servers through JNI
  (`ConnectivityManager`), but only once `ndk_context` is set; without it,
  it falls back to public resolvers. The app calls
  `KithNative.installContext` (one JNI export in tunnel-ffi) first; the
  trace log shows the network's own servers being used.
- **Network changes:** a default-network callback calls
  `Tunnel.networkChanged()`, which calls `Endpoint::network_change` on every
  open endpoint. Turning Wi-Fi off moved the live connection to the relay
  over mobile data (new streams still 0 ms); turning it back on, the old
  connection timed out and a new one was direct in 142 ms.
- **Pairing persists:** every launch re-adds the links; after the first,
  the server finds the phone already allowed, which only works because the
  master secret was read back.
- **Logs:** tracing goes to logcat as `KithTunnel` (`adb shell setprop
  debug.kith.log <filter>` overrides the filter). Stream lines now say
  `path=direct|relay`. iroh 1.3's `Builder::bind` holds a span guard across
  an await, so some lines carry another endpoint's `endpoint{id=…}` prefix.
- **Size:** libtunnel_ffi.so is 14.8 MB (arm64) and 16.2 MB (x86_64)
  stripped, up from 0.4 MB; the debug APK's contents grew 30 MB.

## Phase 3, step 2: app list and adding apps

The app now has a launcher home screen (Compose, Material 3) listing saved
apps, an add flow (paste, or a `kith://add` link opened from anywhere, e.g.
a QR code scanned by the camera) with a confirmation showing the
fingerprint, whether the link has an invite and an editable name, and one
window per app in its own task. Saved apps live in `files/apps.json`
without their invites and are re-added on start (one bad entry no longer
blocks the rest). Removing an app clears its origin's data and updates the
allowlist. The window stays on its app's origin: other sites open in the
default browser, another saved app in its own window, an unknown `.alt`
host in the add confirmation.

A process-wide `Engine` owns the GeckoRuntime and the extension's port and
pushes a new config whenever the proxy or app list changes; the extension
applies configs in order, reconnects whenever its port drops, and still
fails closed until the first one. The old test activity is debug-only.

| Run | Result |
|---|---|
| `device-check -- --ui` (scripted: add by paste and by link, page checks, restart, reopen without invite, remove) | 15/15 steps (3 runs) |
| `--paired --in-app` | 20/20; first tunnel 24–49 ms, all direct |
| `--iroh --in-app`, `--paired`, direct | 20/20 each |
| desktop | 18/18 |

Screenshots: `e2e/out/*/device-ui/` (`list-empty`, `confirm`, `app`,
`list`, `app-reopened`, `list-removed`).

### Open points

- Adding without an invite only registers the app; "not paired" or
  "unreachable" show up as a Gecko error page on load. A probe when adding
  would let the confirmation say so.
- The UI check doesn't yet prove that removing an app cleared its data.
- `apps.json` can be backed up but the master secret can't, so a restored
  list would point at pairings that no longer exist. Exclude it or re-pair.
- Back at an app's start page leaves its window (and GeckoSession) alive in
  Recents.
- Web prompts (alert/confirm, file picker) are still logged and dismissed;
  there is no offline screen yet.

## Phase 3, step 3: dialogs, file picker, offline screen

App windows answer web prompts with Material 3 dialogs (`WebPrompts`):
alert, confirm, prompt, `<select>` (single, multiple; menu is implemented
but no web content triggers it), date, month, week, time and
datetime-local (month and week through the date picker: any day in it),
before-unload, repost confirmation, and the system file picker
(`ACTION_OPEN_DOCUMENT`, `accept` types and extensions mapped to MIME
types). Popups are allowed and then go through the window's navigation
rule. Colour, auth, login/address/card, share and folder prompts are
logged and dismissed. Every prompt logs `PROMPT <type> …` and
`PROMPT_ANSWER <type> …`; open dialogs are dismissed when the page withdraws
them or the window is destroyed.

When the app's main document fails (`onLoadError` for its own origin, so
pages a service worker serves aren't affected), a native screen covers
Gecko's error page: monogram, "Can't reach X" / "This phone isn't paired
with X" (with "Add invite link", which opens the paste field; a link with
an invite for a saved app pairs it again) / "X didn't load", Retry and a
countdown. It probes, reloads once the server answers, and retries at 2 s
doubling to 30 s, at once on a network change, on returning to the
foreground and on Retry. `Tunnel.probe(link)` (tunnel-core
`IrohConnector::probe`) reuses a registered app's endpoint and live
connection, or dials from a temporary endpoint for one being added; the
add confirmation without an invite shows its answer and still allows
adding. App data is excluded from backup and device transfer.

| Run | Result |
|---|---|
| `device-check -- --ui` | **37/37** steps, 3 runs (the last 2 with the final code) |
| `--paired --in-app` | 20/20; first tunnel 34 ms, all direct |
| `--iroh --in-app` | 20/20; first tunnel 11 ms, all direct |
| direct, `--paired` | 20/20 each |
| desktop (`--pref security.warn_submit_secure_to_insecure=false`) | 18/18 |

The UI check now also drives `/dialogs` on the test app (every dialog
answered through the UI, values checked on the host; the system picker
opened and cancelled; an upload through the debug build's
`debug.kith.file_prompt` hook, SHA-256 equal on page, server and host),
`/storage` (markers persist across visits; after removing and re-adding
the app without an invite, none are left), offline (`tunnel serve`
stopped: "Can't reach" after 30 s; restarted with the same state: the page
loaded by itself 2 s later), and not paired (`tunnel serve remove`: the
screen after 9 s; pairing again from its button recovers the window).

Screenshots in `e2e/out/device-ui/`: `dialog-alert`, `dialog-confirm`,
`dialog-prompt`, `dialog-select`, `dialog-date`, `dialog-time`,
`dialog-multi`, `dialog-repost`, `file-picker`, `confirm-probe`,
`offline`, `not-paired` (plus the step 2 ones). `file-picker.png` shows
the phone's Google accounts; `e2e/out` is not committed.

- **File uploads are copies.** GeckoView 158's `FilePrompt.confirm` only
  takes files it can open by path: for `content:` URIs it reads the
  provider's `_data` column, which most providers don't fill and which
  points into shared storage the app can't read. Picked files are copied
  into `cache/uploads/` (cleared at process start) and passed as `file:`
  URIs, as Fenix does.
- **Gecko tried https on a refused load.** Not paired makes the proxy
  answer "not allowed"; Gecko's URI fixup then loaded `https://<id>.alt/`,
  and the window's rule sent that to the default browser. Fixed twice: the
  extension sets `browser.fixup.fallback-to-https=false`, and `.alt` URLs
  with any scheme but http are never handed to another app
  (`LEAVE_BLOCKED`).
- **Dial timeout.** iroh keeps dialling a silent server for about a
  minute, so the page failed after 60 s. `IrohConnector` now gives up after
  15 s (`dial_timeout`), which also makes new requests fail sooner.
- **localStorage and cookies are written a few seconds late.** Force-
  stopping right after a visit lost both (IndexedDB survived). The check
  waits for them to reach the profile; a process killed within seconds of
  a write loses it.

### Open points

- "Can't reach" takes about 30 s to appear: the failed load (15 s dial
  timeout) plus a probe that dials again (10 s). A short negative cache, or
  reporting the dial error to the window, would make it a few seconds;
  until then it says "Checking…". (18 s since, the dial timeout; see
  [Connection state](#connection-state-remembered-addresses-failing-fast).)
- A server that crashed leaves a connection that looks alive, so the probe
  says reachable and the screen shows "didn't load" until iroh notices.
  (The tunnel notices in 3–8 s since.)
- A probe for an app being added uses a temporary endpoint with the same
  key as the real one; tapping Add mid-probe briefly gives two.
- The dumbpipe probe only checks that a connection opens.
- Typing into the time input from adb loses keys while the keyboard opens;
  the check waits and verifies. A picture-in-picture window on the test
  phone covered list rows, so the check taps rows near their left edge.

## Emulator

`nix run .#emulator` boots an Android emulator for the device checks when
the phone isn't connected (`e2e/emulator.sh`; Apple Silicon only). The
flake adds emulator 37.3.4 and one system image in a separate SDK, so the dev
shell doesn't grow; platform-tools is the same package as the dev shell's, so
adb client and server match. Everything lives in `.emulator/` (gitignored):
the AVD and the emulator's own `HOME`, so nothing goes to `~/.android` or
`~` (it otherwise writes `~/.emulator_console_auth_token` and
`~/Library/Caches/TemporaryItems/avd/`). An empty console token turns
console auth off: `adb emu …` works, but adb then prints nothing back.

- **Image:** `system-images;android-37.2;google_apis_ps16k;arm64-v8a`
  (Android 17, Google APIs, 16 KB pages; matches compileSdk 37.2). The APK
  installs and runs on 16 KB pages, so our `libtunnel_ffi.so` and
  GeckoView's libraries are aligned. Google APIs rather than ATD, for a
  launcher (pinned shortcuts later). Pixel 8 profile (1080x2400, 420 dpi,
  close to the test phone), 4 GB RAM, `-gpu swiftshader_indirect`, headless unless
  `--window`. `-gpu host` wasn't tried.
- **Hypervisor.framework:** no workaround needed. Google's signature
  (hardened runtime, team EQHXZ8M8AV) survives Nix's packaging (`codesign
  --verify` passes; android-nixpkgs only unzips on macOS), and HVF works
  ("CPU Acceleration: working") even though the entitlements don't include
  `com.apple.security.hypervisor`.
- **Boot:** first boot of a new AVD 14 s; cold boot 8 s by the emulator's
  log, 10–16 s until `sys.boot_completed` including startup; the network is
  validated about 1–5 s later. The script waits for that too: right after
  boot, mobile data comes up first and Wi-Fi replaces it, and a check that
  started then failed its first dial.
- **No snapshots.** A snapshot boot took 2–3 s (3.7 GB snapshot), but after
  a snapshot load qemu crashed within a minute in 2 of 5 runs (SIGSEGV at
  0xf74 in `main_loop`, after a "value -143893734 out of range" warning). A
  cold-booted instance also died once: the emulator's hang detector killed
  it (`CrashReporter::GenerateDumpAndDie` from `HangDetector`). The 0xf74
  crashes may have coincided with the host's network changing (a change of its
  DNS servers), but that is unconfirmed. Reports: `~/Library/Logs/DiagnosticReports/qemu-system-
  aarch64-headless-*.ips`. The script always cold-boots (`-no-snapshot`).
- **Settings** (`e2e/emulator.sh`): animations off (UI dumps don't catch
  transitions), no lock screen, screen always on, Private DNS off.

### Host network side effects

- **netsimd:** the emulator starts a `netsimd` (Wi-Fi, Bluetooth and UWB
  simulation, with its own NAT for the guest's Wi-Fi and the host's DNS
  servers as upstream). A clean stop ends it within a second, but crashes
  and launchers killed mid-start left orphans holding sockets, some still
  pointing at DNS servers the host had stopped using. Four ignored SIGTERM; after
  SIGKILL they stayed in state `E` (exiting) in the kernel. The script now
  reaps orphans of its own netsimd binary (parent 1, exact store path) on
  start, stop and after a crash, TERM then KILL. There is no flag to run
  without it short of dropping the virtio Wi-Fi device; `-netsim-args`
  passes netsimd options (e.g. `--idle-shutdown-timeout`).
- **DNS-over-TLS leak:** Android's Private DNS (opportunistic by default)
  tried TLS to its DNS server, 10.0.2.3:853. That address only exists
  inside the emulator's NAT, but the connection left the host from its real
  address towards 10.0.2.3. The script turns Private DNS off.
- **DNS:** the guest resolves through the emulator, which uses the host's
  resolvers as they were at boot.
- **Firewall:** didn't get in the way. The guest's packets reach `tunnel
  serve` and `dumbpipe` from the host's own addresses, and every in-app run
  was direct (below).

### Results

| Run | Result |
|---|---|
| direct | **20/20** (×2) |
| `--paired` | **20/20** (×2); first tunnel 11–17 ms, all direct (iroh on the host) |
| `--paired --in-app` | **20/20** (×4, plus 19/19 with `--no-internet` and trace logs); first tunnel 12–14 ms, the rest 0 ms; all direct. Four more runs failed because of the emulator, not the app: three crashes (above), one started before the network settled |
| `--iroh --in-app` | **20/20** (×2); 7–10 ms per connection; all direct |
| `--ui` | **37/37** (×2, after fixing the time input; 36/37 before) |

Each suite takes about as long as on the phone (page suites 20–25 s, `--ui`
about 5 min).

- **Direct, but not NAT traversal.** The guest is behind QEMU's user-mode
  NAT (eth0 10.0.2.15 is mobile data, wlan0 10.0.2.16 is Wi-Fi through
  netsimd). Its UDP leaves through host sockets, so the "direct" paths iroh
  picked were the host's own addresses seen from inside: its global IPv6
  (from the guest's `fec0::` address) and its VPN address (from
  wlan0). The relay was never used. Holepunching through a real NAT still
  needs the phone. (Trace logs:
  `debug.kith.log=info,tunnel_core=debug,iroh::socket::remote_map=trace`.)
- **Time input:** the UI check failed `dialog: time` (got 09:09). Material
  3's `TimeInput`: keys in one quick batch can move the focus instead of
  editing; a digit that would make three is dropped unless the cursor was
  at the start; an hour above 1 on a 12-hour clock moves on to the minutes,
  and on the emulator's keyboard that digit lands there too; any non-digit
  key event with the cursor at the start of the minutes jumps back to the
  hour (DEL's key-up does this once the field is empty). The check now sends
  one key at a time, enters 01:30 (no hour jump) into the untouched minute
  field, and cancels and reopens the dialog to retry.
- Nothing else in check.py needed changing for the emulator: the file
  picker is `com.google.android.documentsui`, the paste flow and the
  keyboard behave as on the phone, and `adb reverse` works.
- `file-picker.png` from the emulator has no account in it.

### Network controls (for later offline and network-change tests)

| Control | Works? |
|---|---|
| `adb shell svc wifi disable/enable` | yes: default moves to mobile data (eth0) and back |
| `adb shell svc data disable/enable` | yes; with Wi-Fi also off, no default network |
| `adb shell cmd connectivity airplane-mode enable/disable` | yes; both networks back about 4 s after disabling |
| `cmd connectivity set-chain3-enabled true` + `set-package-networking-enabled false <pkg>` | yes for our app (its connections time out; checked with `run-as … nc`); refused for system apps. Not checked whether it also blocks the app's loopback proxy |
| `adb emu network delay …` / `network speed …` | accepted (status shows the values), but **no effect**: TCP connects to the host and to 1.1.1.1 and a 2 MB download took the same time with `delay 500`, `gprs` or `edge` |
| ICMP (`ping`) | not useful: 10.0.2.2 answers locally, outside addresses give garbage |

So Wi-Fi to mobile data handover can be scripted, but both networks NAT
through the same host, so it's a change of interface and address, not of
path. Latency and bandwidth shaping need something else (e.g. a shaping
proxy, or `tc` on a rooted guest).

### Still needs the phone

Real networks and NAT traversal (holepunching, relay fallback, IPv6 on
mobile data), Wi-Fi to cellular handover on real radios, doze, battery and
OEM quirks (Samsung's keyboard and PiP), scanning QR codes with the real
camera, and performance numbers (connect times here are host-local).

## Phase 3, step 4: manifests, chrome, shortcuts

Apps now look like apps: the list, the window and the launcher use the web
app manifest's name, icons and colours, the window's chrome follows
`display`, and each app can be pinned to the home screen. Checked on the
emulator only (Android 17); the phone wasn't connected.

**Getting the manifest.** Two paths, both through the extension's proxy and
the tunnel:

- **Gecko (primary).** `ContentDelegate.onWebAppManifest` fires on every
  top-level DOMContentLoaded (ContentDelegateChild runs
  `ManifestObtainer.contentObtainManifest` in an idle callback);
  `dom.manifest.enabled` is already on in GeckoView. The window only
  accepts a manifest whose start_url is on its own origin and saves it
  when it differs from the cache.
- **Our own fetch** (`ManifestFetcher`, through `GeckoWebExecutor`):
  `GET http://<host>/`, the first `<link rel="manifest">`, then the
  manifest, and the icons. No cookies, no automatic redirects (up to 3
  followed by hand, same origin only). It runs right after an app is
  added (no page is loaded yet; best effort, it doesn't hold up the open),
  when Gecko's manifest changed, and once per process per app. It's needed
  because **Gecko's processed manifest drops `display_override`**: with a
  Gecko manifest cached, only display_override is taken from this path. A
  change to display_override alone reaches the phone on the app's first
  page load after a restart.

**The cache.** `files/apps.json` is now version 2 (version 1 still reads).
Each entry adds the validated manifest (name, short_name, start_url,
scope, display, display_override, orientation, colours, the chosen "any"
and maskable icon with its file and source), the "Show navigation bar"
override (unset, on or off), when the app was last opened, and whether the
user typed its name. Icons are PNGs in `files/icons/<host>/`, named after
a hash of their URL and pruned when unused. Removing an app deletes the
directory with the entry. The list renders from the cache, offline too;
`apps.json` is now read synchronously at start, so a window opened cold
from a shortcut has its chrome on the first frame.

**Names.** The label is the name the user typed when adding (if they
changed the default), else the manifest's `name`, else `short_name`, else
"App xxxx-xxxx". Shortcuts' short label prefers `short_name`.

**Limits and validation** (the manifest comes from the server):

- Names: C0/C1 controls and bidi controls (U+200E/F, U+061C,
  U+202A–202E, U+2066–2069) stripped, whitespace collapsed, capped at 60
  (name) and 30 (short_name) code points.
- Colours: strict hex only; transparent counts as absent, anything else is
  made opaque.
- URLs: start_url, scope and icons must be `http://<host>` (port 80, no
  user info), else they're ignored. A manifest can never point the window
  elsewhere; the never-leave-the-origin rule is unchanged. **`scope` is
  stored, not enforced.**
- Icons: SVG skipped; prefer the smallest of at least 192 px, else the
  largest; at most 1 MB downloaded (read with a cap). The bounds are
  decoded first (more than 4096 px per side is rejected), then decoded
  sampled, scaled to at most 256 px and re-encoded as PNG.
- Bodies: HTML read up to 512 KB, the manifest up to 256 KB; every fetch
  times out after 60 s. At most 100 icons and 16 display_override entries
  are read.
- display and display_override: the four standard modes only.
  Orientation: the spec's values, mapped to `SCREEN_ORIENTATION_*`
  (portrait and landscape follow the sensor within that orientation).

**Chrome.**

- minimal-ui and browser (the default) get a 48 dp bar: back, forward,
  reload, the page title and a menu.
- standalone gets nothing.
- fullscreen hides the system bars; a swipe reveals them for a while.
- The per-app "Show navigation bar" is in the bar's menu and the list's
  long-press menu. Turning it on in fullscreen also brings back the system
  bars.
- The menus offer reload (bar only), app info (name, fingerprint, display
  mode, whether the bar is the user's choice), show/hide the bar, add to
  home screen, clear data and remove.
- theme_color fills the status bar area and the bar. Icons are light or
  dark by luminance.
- background_color is behind the Connecting and Offline screens, which now
  show the app icon.
- Edge-to-edge insets are handled in every mode: system bars, cutout and
  keyboard.
- A window opens with the cached display, or browser, and switches in
  place when the manifest arrives: the bar slides, the colours fade, the
  page isn't reloaded.
- The launch URL is the cached start_url, else `/`.

**Tasks and shortcuts.**

- **Recents.** Each window sets its task description: label, icon and
  theme colour. On API 37+ it uses `TaskDescription.Builder.setIcon(Icon)`
  (added in 37.0); below that, the deprecated bitmap constructor is the
  only way to pass a bitmap.
- **Pinned shortcuts** (`app:<host>`) come from either menu. The intent is
  the window's own keyed launch (`VIEW kith-app://<host>` on AppActivity).
  Their icons are adaptive: the maskable icon, else the "any" icon at 60%
  on background_color, else a generated monogram.
- **Recent apps** are dynamic shortcuts, pushed on every open.
- **Label or icon changes** update both kinds of shortcut.
- **Removing an app** drops its dynamic shortcut and disables pinned ones
  ("Removed from Kith"); adding it again re-enables them. A window opened
  for an app that isn't on the list shows "This app was removed" with a
  button to the list.

**Emulator launcher (Pixel launcher, google_apis 37.2).**

- The pin request opens a sheet whose button reads "Add to home screen".
- The shortcut lands on the second home page.
- Tapping it starts AppActivity even though it isn't exported, because
  launchers start shortcut intents as the publisher. That holds after a
  force-stop too.
- A disabled shortcut stays on the home screen. Tapping it only shows the
  message.
- `pm clear` removes our pinned shortcuts from the launcher.
- The Recents card's title chip shows "Kith", not the task label; the
  label shows in the card's content description and in `dumpsys activity
  activities` (only for live tasks, not in `dumpsys activity recents`).

**Surprises.**

- GeckoView hands manifest colours over as `#AARRGGBB` (reordered for
  `Color.parseColor`), not Gecko's `#rrggbbaa`.
- GeckoWebExecutor requests do go through the extension's proxy: the
  executor's fetch of an unpaired app failed with the tunnel's "not
  paired", and the test app logged its requests with the `.alt` Host.
- The list opened windows with an intent without an action, while
  shortcuts use VIEW. Once the process had died, a shortcut then made a
  second Recents task for the same app, because document tasks match on
  the whole intent. Both paths now use the same intent.
- Pages don't resize for the keyboard by default: GeckoView follows the
  spec's `interactive-widget=resizes-visual`. The window does resize, but
  an input fixed to the bottom of the page stays half covered unless the
  page asks for `resizes-content`. That's standard browser behaviour, so
  we don't override it.
- Entering fullscreen the first time shows Android's one-time "Viewing
  full screen" notice.

**Test app and check.**

- The test app serves a manifest on every page: "Kith Check", start_url
  `/?source=manifest`, minimal-ui, theme and background colours, two "any"
  PNGs and a maskable one.
- Per-Host overrides come through `POST /manifest`. The UI check makes the
  second origin standalone with its own name and colour.
- `/nav` is a page for back and forward.
- A debug-only exported alias, `.DebugAppWindow`, lets the check open a
  window for a removed app, as a stale shortcut would. It's a plain adb
  command, so it works on a phone too (`adb root` would only work on the
  emulator).

| Run (emulator-5554) | Result |
|---|---|
| `device-check -- --ui` | **56/56** steps, 3 runs (about 6 min each) |
| direct, `--paired` | 20/20 each |
| `--paired --in-app` | 20/20; first tunnel 12 ms, all direct |
| `--iroh --in-app` | 20/20; 4–8 ms per connection, all direct |
| desktop `--paired` (`--pref security.warn_submit_secure_to_insecure=false`) | 18/18 |
| `cargo test`, clippy, fmt, `nix flake check`, `assembleRelease` | pass |

The new UI steps are:

- **List:** the manifest name and icons, the cached manifests and the icon
  files.
- **Bar:** title, back and forward on `/nav`; reload.
- **Theme colour:** sampled from screenshots of the status bar and the
  bar, and of the status bar in standalone.
- **Standalone:** no bar.
- **Recents:** the task labels.
- **Override:** on from the list's menu, off from the bar's.
- **Pinned shortcut:** requested from the bar and accepted in the
  launcher's sheet. Tapping it on the launcher returns to the app's single
  task, and also does after a force-stop, with the cached chrome on the
  first frame.
- **Dynamic shortcuts:** both apps.
- **A manifest rename:** reaches the list and the shortcut.
- **Removal:** the pinned shortcut is disabled, the dynamic one is gone,
  the icons are deleted, and the removed screen shows with its way back
  to the list.

Screenshots (`e2e/out/device-ui/`): `list-manifest`, `bar-nav`,
`standalone`, `override`, `pin-dialog`, `launcher-shortcut`, `removed`. No
accounts or personal data are in them.

### Open points

- **Not run on the phone.** That leaves untested:
  - the pre-37 task-description path
  - One UI's launcher (pin sheet, badges, Recents)
  - fullscreen with the keyboard open

  Fullscreen was checked by hand, not by the scripted check.
- **No unit tests for the parsers** (the project has no JVM test setup);
  they were exercised on the device with hostile names, odd colours and
  off-origin and SVG icons.
- **No cookies on our fetches.** A manifest or icon that needs a login
  cookie only arrives through Gecko's path (the manifest), or not at all
  (the icon).
- **No rename after adding.** Once the user has typed a name, the
  manifest's never replaces it.
- **The debug alias** lets any app on a debug build open a window for any
  host.
- **AppActivity is still about 545 lines.** The bar, screens, icons,
  shortcuts and dialogs are in their own files; the session and recovery
  logic remain.

## Server SDK: invites, short links, examples

- `KithServer::invite(&endpoint, options)` waits for the endpoint to be
  online (connected to its home relay, with the relay URL in its address),
  up to 30 s (`REACHABLE_TIMEOUT`), then stores the invite and returns an
  `Invite` (token, link, `qr()`/`qr_with(QrStyle)`, `Display`). A short
  link that can't be reached fails with an error; a full one falls back to
  the direct addresses with a warning. It waits before storing, so a failure
  leaves no invite behind. `tunnel serve --invite` prints one at startup (one
  use, valid for a day); `tunnel serve invite` waits up to 30 s for the
  `addr` file to have a relay.
- **Short links by default:** the ticket carries the id and relay URL only;
  `--full` (`LinkStyle::Full`) adds the direct addresses. The `addr` file
  stays full: it is local, and `--full` needs it.

  | Link | Characters | Terminal QR (cells) |
  |---|---|---|
  | before, and `--full` now (relay + 5 direct addresses here) | 270–271 | 73×37 (version 12) |
  | short (default) | 174 | 61×31 (version 9) |
  | saved by the phone (no invite): short / full | 140 / 236 | |

- **Phone side needed no change.** `IrohConnector` treats a ticket's
  addresses as dial hints, `AddLink` parsing and the app's saved link don't
  care which are there, and dumbpipe tickets are separate. n0's address
  lookup publishes only the relay URL too (iroh's default
  `AddrFilter::relay_only`), so the link holds what lookup would find.

| Run | Result |
|---|---|
| `tests/invite.rs` (local relay, no internet) | short link has id + relay only; pairs through the relay; the connection then selects a direct path |
| desktop `--paired` | **18/18** (×3); links 174 characters, one address; 5/5 tunnels direct, first 11–14 ms |
| desktop `--iroh` (dumbpipe) | **18/18**, direct |
| emulator `--paired --in-app` | **20/20**; 6/6 tunnels direct, first 13 ms |
| emulator `--ui` (adds by paste and `kith://add` link) | **56/56** |

- **The cost: reconnects start on the relay.** Adding is fast: the pairing
  connection already hole-punches, so the first `kith/0` connection was
  direct (13–24 ms in `--ui`). But a phone that starts fresh (app restart,
  or its endpoint closed after 5 idle minutes) has only the saved link.
  With a short one it dials the relay and moves to direct once hole-punching
  succeeds. Desktop, same paired server, a fresh `tunnel socks` each time
  (3 runs each): a short saved link connected in 449–453 ms (first request
  about 520 ms), a full one in 14–17 ms (69–84 ms); a request 3 s later was
  direct in both cases. In `--ui` on the emulator, after the restart 12 of
  37 stream opens were on the relay (150–820 ms each), the rest
  direct. A fix that leaks nothing: the phone remembers the direct addresses
  it learned for each server in its own storage and dials them next time,
  next to the relay. (Done since: 18–22 ms; see
  [Connection state](#connection-state-remembered-addresses-failing-fast).)
- **Examples** (`crates/kith-server/examples/`): `axum` and `proxy` each
  printed a 174-character link and a 61×31 QR code about 1.8 s after
  starting, served a CLI phone (`Hello, phone <id>` and the upstream page)
  over a direct path, and exited cleanly on ctrl-c. The emulator added the
  axum example through a `kith://add` VIEW intent and showed the greeting,
  but its connection stayed on the relay (connect 235–275 ms), while the
  Nix-built `tunnel serve` under the same conditions (fresh server, added at
  once or after 20 s) was direct (15–16 ms). That fits the
  [macOS firewall](#macos-firewall) holding back the new, unlisted example
  binaries; not pursued.
- **Pruning:** an invite is deleted a week (`SPENT_INVITE_RETENTION`) after
  it expired or its last use was taken (new field `used_up_at`; old records
  count from creation). Until then pairing still says why it was refused,
  and a phone that lost the reply can retry. The built-in stores prune when
  an invite is created or redeemed; FileStore then writes back even for a
  refused redemption. The `Store` trait is unchanged;
  `InviteRecord::is_prunable` is there for other stores. With a startup
  invite a day, the file holds at most about eight.

## Connection state, remembered addresses, failing fast

Part A of the status work: `IrohConnector` tracks a state per server,
remembers direct addresses, fails fast and notices dead connections; the
FFI exposes it. The Android UI on top (pill, list status) is part B,
[below](#connection-status-in-the-app).

### States

| State | When |
|---|---|
| `Idle` | no connection and nothing failing: not used yet, or the endpoint closed after 5 idle minutes |
| `Connecting` | a dial is in flight, or a lost connection (closed by the server, or gone silent) is being dialled again; CONNECTs wait for it |
| `Connected { path, rtt }` | the selected path of the paired-mode connection (`Direct` or `Relay`, from `Connection::paths_stream`), published again when it changes; RTT is read live |
| `Unreachable { since, error }` | the last dial failed (15 s without answer, or no path at all) |
| `NotPaired { since }` | the server refused this phone, at connect or by closing a live connection |

- **Changes** go to `IrohConnector::subscribe()` (a broadcast of `(id,
  ServerStatus)`); RTT changes alone don't count. `ServerStatus` adds
  `last_connected`: now while connected, else when the last connection
  ended or pairing succeeded.
- **Dials run in their own task** and record their outcome before waking
  the waiters, so concurrent CONNECTs still share one attempt, an attempt
  finishes even if the CONNECT that started it is gone, and nobody sees
  `Unreachable` while a dial is merely in flight.
- **Dumbpipe servers** have a connection per stream, so their `Connected`
  is a snapshot of the last connection.

### Failing fast

- `Unreachable`: CONNECTs fail at once ("host unreachable") while a
  background dialler tries again after 2 s, doubling to 30 s, at once on
  `network_change()`, and on `retry(id)` (dials now, returns the state once
  the attempt is over). It stops after the idle timeout (5 min) without
  use; then the next CONNECT dials itself rather than trusting an old
  failure. A failed CONNECT counts as use.
- `NotPaired`: CONNECTs fail at once ("not allowed") for 3 minutes, until
  `retry` or pairing again (`add_link` with an invite).
- **Dial timeout stays 15 s.** A shorter one after a restart with
  remembered addresses doesn't help: a server that is up answers on them in
  milliseconds, but a server that moved still needs the relay, which takes
  as long as without them. After a network change the relay connection is
  set up again, so dials take longer there, not shorter.

| | before | after |
|---|---|---|
| CONNECT, server stopped (desktop, fresh proxy) | 15 s, every time (each CONNECT dialled) | 15.0 s the first time, then 19–25 ms (curl's whole run; the proxy answers at once) |
| CONNECT to a known-unreachable server (Rust test) | 15 s | 0 ms |
| "Can't reach" on the offline screen (emulator `--ui`, server stopped) | 30 s (failed load + a probe that dialled again) | 18 s (the failed load; the screen shows the known state at once) |
| "Not paired" on the offline screen (emulator `--ui`) | 9 s | 4 s |

The offline screen now shows the tunnel's state at once (`Tunnel.state`)
and uses `Tunnel.retry` for its button and automatic retries, instead of
`probe`.

### Dead connections

Every paired-mode connection has a watcher. It closes the connection and
dials again (`Connecting`, then `Connected` or `Unreachable`) when:

- **its selected path hears nothing for 8 s.** iroh sends keep-alives every
  5 s on every path (fixed), and so does the server, so a working path
  hears something at least every 5 s plus a round trip, even when idle.
  The selected path's own counter (`PathStats::udp_rx`) is used: ACKs
  travel on the path of the packets they acknowledge, so a dead direct path
  can't hide behind keep-alives on the relay path.
- **a new stream isn't acknowledged within 3 s** (or 3 round trips): the
  stream header is ack-eliciting, so silence after it is quicker evidence.
  The stream then fails rather than hanging; the browser's next CONNECT
  waits for the new dial.

iroh's own limits are 15 s for a direct path and 30 s for relay paths and
the connection. The QUIC idle timeout is unchanged; the watcher is the
shorter limit. The trade-off: a stream survives a gap of at most 8 s (a
WebSocket reconnects after a longer one), and after a network change the
connection is replaced rather than waited for. A phone that is just idle
keeps its connection (keep-alives), and one that switches networks gets a
new connection over the new one.

| `kill -9` of `tunnel serve` (desktop, idle connection) | before | after |
|---|---|---|
| connection noticed dead | 34.7 s (iroh: `TimedOut`) | 8.0 s (`Connecting`) |
| `Unreachable` | n/a (every CONNECT dialled for 15 s) | 23 s (plus the 15 s dial) |
| a stream opened on the dead connection | hung until iroh gave up | fails after 3.0 s (Rust test) |

A server restarting with the same key is picked up by the re-dial or the
background dialler (stateless resets don't help: iroh's reset key is
random per endpoint, so the new server's resets don't match).

### Remembered direct addresses

When a connection's selected path is direct, the IP addresses of its open
paths (selected first) go into `<storage dir>/direct-addrs`: one line per
server, at most 4 addresses, most recent first, written (temp file and
rename) only when they change, dropped when the server is removed. Every
dial adds them to the link's relay URL as hints; iroh sends the first
packet to all of them and the first answer wins. Links stay short. The FFI
takes the directory (`Tunnel(master, noBackupFilesDir)`), `tunnel socks`
has `--data-dir`.

| `tunnel socks` restarted, saved short link (desktop, n0 relay, server on the same host; 3 runs) | connect | first request |
|---|---|---|
| without `--data-dir` (as before) | 452–527 ms, relay first | 481–570 ms |
| with `--data-dir` | 18–22 ms, direct | 48–53 ms |

The Rust test shows it without internet: after the first run, with the
relay shut down, a phone with the storage dir connects direct and one
without can't connect at all.

- **They help only where a cold direct dial gets through:** the same LAN,
  a VPN, IPv6 without a stateful firewall. An address that only worked
  through hole-punching (NAT, the host's stealth firewall for its global
  IPv6) doesn't answer a cold dial; the relay wins then, as before.
- The host's IPv6 privacy addresses rotate, so entries go stale; the cap
  of 4 lets new ones push them out.

### Streams after a network change

Emulator, a page polling the host every 500 ms over the direct path while
Wi-Fi goes off (mobile data stays) and on again:

| | before | after |
|---|---|---|
| longest gap, Wi-Fi off | 6.5 s, 6.3 s | 4.5 s, 4.5 s |
| Wi-Fi back on | no gap | no gap |

Why (iroh 1.3 with debug logs): `networkChanged` reaches iroh, its netmon
sees the interfaces change 0.3 s later (major), rebinds and hole-punches a
new path within another 0.4 s, but the dead path stays selected. It is
abandoned only when iroh tells QUIC about the change, and iroh waits for a
default route first, up to 5 s (`PendingNetworkChangeNotify::MAX_WAIT`).
On Android it never finds one: netwatch runs `ip route show table 0`,
which needs a netlink socket the app may not bind ("Cannot bind netlink
socket: Permission denied"), so `default_route_interface` is always
`None` and every change waits the full 5 s. Where the old local address
survives the change, the path counts as recoverable and waits for the
15 s path idle timeout instead, which fits the 15 s seen on the phone.

Now the watcher's 3 s answer timeout fires on the first new stream after
the change (or the 8 s silence when nothing is sent), and the new
connection goes direct over the other interface at once. A real fix is in
iroh: netwatch could take the default network from Android's
`ConnectivityManager` (as the DNS resolver already does through JNI), or
not wait for a route it can't see. Worth an upstream issue.

### Results

| Run | Result |
|---|---|
| `cargo test --workspace` | 77 pass; tunnel-core `tests/state.rs` adds 5 (state transitions with a crash and a restart, fail-fast timing, not-paired caching, retry and network change, remembered addresses), `addr_book` 1; tunnel-ffi's lifecycle test covers `state`, the listener and `retry` |
| clippy `-D warnings`, `cargo fmt --check`, `nix flake check` | pass |
| desktop `--paired`, `--iroh`, direct | **18/18** each; 5/5 tunnels direct (first 11 ms paired, 28 ms dumbpipe) |
| emulator `--paired --in-app`, `--iroh --in-app` | **20/20** each; 6/6 tunnels direct (first 23 ms and 5 ms) |
| emulator `--ui` | **56/56**; "Can't reach" after 18 s, back 2 s after the server returned; "not paired" after 4 s |

The macOS firewall didn't get in the way: the server side was the
already-allowed `target/debug/tunnel` path or the Nix build, and the
emulator's traffic arrives from the host itself.

### Open points for part B

- **FFI:** `Tunnel(master, storageDir)`; `state(host): ServerState?`;
  `setStateListener(listener?)` (gets every app's state first, then each
  change, from a tunnel thread: hand it to the main thread); `retry(host):
  ServerState`. `ServerState` is `connection` (`ConnectionState`: `Idle`,
  `Connecting`, `Connected(path, rttMs)`, `Unreachable(sinceMs, error)`,
  `NotPaired(sinceMs)`) and `lastConnectedMs`.
- **The pill:** `Connecting` after a loss usually lasts milliseconds (a
  re-dial), so delay it; `Unreachable` and `NotPaired` are the ones to
  show. `Idle` is not a problem.
- **"Last seen":** `lastConnectedMs` is only what this process knows.
  Persist it in `apps.json` from the listener.
- **Retry on foreground:** the window already calls `retry` when it comes
  back with the offline screen up; the list could too for apps shown as
  unreachable.
- **Network tests on the emulator:** a page that polls and a server that
  logs request times show stalls well (gaps between requests);
  `svc wifi disable/enable` with mobile data on is a real change of path.
- **Not done:** pinging a connection on a network change (iroh has no ping
  API; an empty QUIC datagram would work but sits unread in the server's
  datagram buffer), and the upstream netwatch fix above.

## Connection status in the app

Part B: the Android UI on part A's state, and a scripted network check.

### What shows, and when

`Kith.states` is one process-wide `StateFlow<Map<host, ServerState>>`,
fed by the tunnel's listener and handed to the main thread in order. It
also logs `STATE host=… <state>` for the checks.

| State | Window (page up) | Bar (minimal-ui, browser) | List | Sheet title |
|---|---|---|---|---|
| `Connected`, direct | nothing | nothing | "Connected" | Connected, "Direct · 2 ms" |
| `Connected`, relay | nothing (not a problem) | nothing | "Connected · relayed" | Connected, "Relayed · 80 ms" and why |
| `Connecting`, connected before in this process | pill "Reconnecting…" | dot | nothing | Reconnecting… |
| `Connecting`, first dial | nothing (the connecting screen covers it) | nothing | nothing | Connecting… |
| `Unreachable` | pill "Offline · last seen 5 min ago" | dot | "Offline · last seen 2 h ago" | Offline, and the dial error |
| `NotPaired` | pill "Not paired" | red dot | "Not paired" | Not paired, "Add invite link" |
| `Idle` | nothing | nothing | "Last seen 3 h ago" if over an hour, else nothing | Not connected |

- **The pill** (`StatusPill.kt`) sits at the top of the page, under the
  bar when there is one, so it is inside the insets in every mode
  (fullscreen: below the cutout). A problem shows after 1.5 s and goes as
  soon as the server is connected; a change from one problem to another
  shows at once. It is hidden while the offline screen is up, which says
  the same. An inverse-surface capsule with a dot (amber; red for not
  paired) or a small spinner for reconnecting.
- **The sheet** (a modal bottom sheet): the status in plain words, the
  path and round trip when connected, last seen, the dial error when
  offline, Retry (`Kith.retry`) and Reload, and in windows without the bar
  (standalone, fullscreen) the app's menu (App info, Show navigation bar,
  Add to home screen, Clear data, Remove: `AppMenuItems` and
  `AppDialogHost` as in the list).
- **Reaching it when all is well:** a "Connection" item first in the app
  menu: in the bar's menu it opens the sheet; in the list's (⋮ and
  long-press) it opens the window with the sheet (`EXTRA_STATUS`). So
  standalone and fullscreen apps get it through the list, with nothing
  added over their page.
- **App info** shows Connection ("Direct · 12 ms", "Offline", …) and last
  seen.
- **Connecting screen:** it was there (after 500 ms with nothing
  painted). It keeps the 500 ms, so a page a service worker serves from
  cache doesn't flash anything, but then shows what the tunnel knows:
  "Can't reach X" or "not paired" rather than "Connecting to X…". Loads to
  a server known to be down fail at once, so the offline screen follows
  within milliseconds anyway.
- **Offline screen:** "Try again" (was Retry), and under it "Last seen 5
  min ago", or "Checking…" while dialling or loading.
- **Last seen** is `SavedApp.lastSeen` in `apps.json`: the newer of that
  and the tunnel's `lastConnectedMs`. Written at most every 15 s (changes
  are collected and saved together), and every 5 minutes for connected
  apps (the tunnel reports nothing while connected), so a killed process
  loses at most 5 minutes.

### One retry loop

The tunnel's background dialler (2 s doubling to 30 s, at once on a
network change) is the only loop. `OfflineRecovery` (`Recovery.kt`, out of
`AppActivity`) follows the state: it shows Unreachable or NotPaired at
once and loads the page when the server is `Connected`. Its own
backoff, the window's network-change trigger and `InAppTunnel`'s
`networkChanges` flow are gone (the tunnel dials unreachable servers on a
network change itself). What's left:

- **Try again**, the sheet's Retry and Reload: `retry(host)` now.
- **Foreground:** a window coming back calls `retry` if its server was
  down (the dialler stops after 5 idle minutes), and so does the list for
  every unreachable app, so its statuses aren't stale.
- **Keep trying:** while the offline screen is in the foreground, a
  `retry` every 4 minutes keeps the server in use; otherwise the dialler
  would stop after 5 minutes with nobody loading anything.
- **The page failed but the server answers** (the tunnel can't see that,
  e.g. the upstream app is down): reloads after 5 s, doubling to 60 s.

The price: recovery after a server returns now waits for the dialler's
next attempt (up to 30 s plus the dial) instead of the window's own 2 s
loop: `--ui`'s offline step came back after 7 s (2 s before).

### Network check (`device-check -- --network`)

Its own mode rather than steps under `--ui`: it changes the device's
network (always restored in a `finally`: airplane off, Wi-Fi and data on,
then it waits for Wi-Fi to be the default again) and mostly waits on
timeouts. Two apps poll the test app every 500 ms (`/poll`, new; the
server notes arrival times, `GET /ticks`): app (minimal-ui, the bar) and
other (standalone). Times are measured on the host from the action to the
marker in logcat or the UI dump, so they include up to about a second of
polling. The poll page changes nothing on screen: content that keeps
changing never lets uiautomator see the window idle, and every dump fails.
`tunnel-core` logs `dialling` (debug) for each dial, so the check can
count them.

| Scenario (emulator, 6 runs) | Bound | Measured |
|---|---|---|
| `kill -9` of other's `tunnel serve`: pill | 15 s | 4.8–6.0 s ("Reconnecting…": the 3 s answer timeout on a new poll stream) |
| … pill says "Offline · last seen just now" | | 19.0–19.4 s (plus the 15 s dial) |
| … sheet: title, last seen, the 5 menu items (standalone) | | as expected |
| … the sheet's Reload: offline screen "Can't reach", "Last seen just now" | 5 s | 2.5 s from the tap (the load itself fails at once) |
| … the list: "Offline · last seen just now", "Connected" | | as expected |
| server restarted (same state), after the window's foreground retry ended: page reloaded by itself, no pill | 40 s | 8.1–8.7 s (the background dialler); 1.1 s in 3 earlier runs, where the foreground retry's dial was still out |
| airplane mode on: pill and the bar's dot | 15 s | 5.4–5.9 s |
| airplane mode off: polls again, pill gone | 30 s | 1.8–9.9 s |
| Wi-Fi off, mobile data on: longest gap between polls | 12 s | 0.6–5.5 s in 5 runs; **once no recovery** (below) |
| Wi-Fi back on | 12 s | 0.5–8.7 s (8.7 s once: the 8 s silence watcher) |
| Kith force-stopped and opened again: first connection | direct, 300 ms | direct, 16–23 ms; `direct-addrs` has both servers |
| last seen saved in `apps.json` | | both apps |
| `tunnel serve remove`: pill "Not paired" | 10 s | 2.2–3.9 s (the server's 3 s check) |
| … 10 s of polling and a reload: loads failed at once, dials | ≤ 1 dial | 91–94 failed loads, **0 dials** (the server closed the live connection with "not paired"); the reload shows "isn't paired" |
| from the list's menu, Connection: the window with its sheet (all well) | | "Connected", "Direct · 2 ms" |

Screenshots in `e2e/out/device-network/`: `list-connected`,
`sheet-connected`, `pill-standalone`, `sheet-standalone`,
`offline-last-seen`, `list-statuses`, `pill-bar`, `pill-airplane`,
`pill-not-paired`, `offline-not-paired`. No personal data: test apps and
the emulator.

- **iroh can fail to rebind after a network change.** In one of six runs
  Wi-Fi off left app's endpoint deaf: `failed to rebind Os { code: 98,
  AddrInUse }`, then every send on it `socket closed`, the re-dial timed
  out, and it only came back when Wi-Fi did (the next major change). The
  other app's endpoint rebound and moved to mobile data at once. netwatch
  closes the old socket and binds the same port again
  (`SocketState::rebind`); the port is still in use, and it retries only
  on the next major change, which may never come. The failed rebind shows
  up in most runs, in one of the two changes, and is usually harmless (one
  of the endpoint's sockets survives); the check names it in its detail. Fix: in iroh
  (retry the bind, or bind a new port), or here by replacing an endpoint
  whose dials fail after a network change.
- **Wi-Fi back on, once 8.7 s:** the mobile path died under the polls'
  keep-alive stream, so no new stream went unanswered and only the 8 s
  silence watcher noticed; the re-dial then went through the relay
  first.
- The emulator doesn't do real handovers (both networks NAT through the
  host); the phone wasn't connected, so the suite hasn't run there yet.

### Results

| Run | Result |
|---|---|
| emulator `--network` | **16/16** ×2 with the final code (and 15/15 ×3, 15/16 once, the rebind above, on the way there) |
| emulator `--ui` | **56/56** (settle step now waits for "Last seen"; offline back after 7 s, not paired after 4 s) |
| emulator `--paired --in-app`, `--iroh --in-app`, direct | **20/20** each; 6/6 tunnels direct (first 11 ms and 5 ms) |
| desktop `--paired` (`--pref security.warn_submit_secure_to_insecure=false`) | **18/18**; 5/5 tunnels direct |
| `cargo test --workspace` | 77 pass |
| clippy `-D warnings`, `cargo fmt --check`, `nix flake check`, `assembleRelease` | pass |

### Open points

- The rebind failure above (upstream issue, or endpoint replacement here).
- Recovery waits for the dialler's backoff (up to 30 s); a shorter cap
  while a window is showing the offline screen would bring back the old
  2 s, at the cost of the dialler knowing about windows.
- "Not paired" isn't re-checked by itself (only by Try again, the 4-minute
  keep-trying, or the tunnel's 3-minute cache running out on a load).
- A blip longer than 1.5 s (Wi-Fi off, once) shows "Reconnecting…" for a
  moment; the delay could be longer for `Connecting` than for `Offline`.
- The pill covers the top of the page while shown; an app with its own
  header loses a strip of it.
- Last seen is "just now" for up to a minute and coarse after that; the
  tunnel's `lastConnectedMs` is "now" while connected, so a crash loses at
  most 5 minutes of it.
- Run `--network` on the phone: real Wi-Fi to cellular, relay paths.

## Hardening: cross-app requests, window.kith, lifecycle

### Cross-app requests

The tunnel attaches the phone's identity for an app to every stream to it,
so any page could send another app requests that its server takes as this
phone's. The extension now refuses a request to `<X>.alt` unless its
top-level document (`frameAncestors`' last entry, else `documentUrl`; for a
worker or service worker its own URL) is `<X>.alt`; top-level loads are
allowed unless another page started them (`originUrl`), and document-less
loads only without a tab (GeckoWebExecutor). Twice, failing closed both
times: `webRequest.onBeforeRequest` cancels (with `<all_urls>`, so it sees
requests from pages outside `.alt` too), and the proxy filter sends refused
requests to the dead proxy (it also sees Gecko's own and restricted pages'
requests; an exception in it would otherwise send the request direct).

- The proxy filter alone wasn't enough: on the emulator, a page's fetch
  that its service worker passed on, redirected by the app's server to the
  other app, reached the other app in 2 of 3 runs with no call to the
  filter for the new URL (in the third the redirect wasn't followed at
  all). With webRequest in front, it was refused in every run since.
- The proxy phase gets `frameAncestors` (ProxyChannelFilter's request data),
  and `documentUrl`/`originUrl` only for content principals (opaque and
  system principals give none).
- Check 10 sends 17 kinds of request (fetch, POST, XHR, img, script, CSS,
  preload, iframe, form, WebSocket, EventSource, beacon, a redirect from
  the page's own server, dedicated worker, service worker, same-origin
  frame, sandboxed frame): none reach the other app, all reach the page's
  own; 10c sends them from a page outside `.alt` (the test app's loopback
  address): none arrive. Negative control (refusal off, desktop): all 17
  got through, and from outside too.
- App windows also deny other apps' subframes (`onSubframeLoadRequest`).

### Connection limit

Gecko's per-proxy limit (`max-persistent-connections-per-proxy`) only
applies to HTTP(S) proxies (`nsHttpConnectionMgr::MaxPersistConnections`);
through SOCKS the per-host one does, 6 by default. Raised to 32. Check 12
(10 open EventSources, then a fetch): passes with 32; with
`--pref network.http.max-persistent-connections-per-server=6`, 6/10
streams open and the fetch times out.

### window.kith

`web/kith.d.ts` is the contract. The app pushes every app's state to the
extension; per host, a `contentScripts.register` entry carries the current
state into a document_start content script that builds the objects in the
page's compartment (page constructors, `exportFunction` getters), and live
updates come over a port. On the emulator (`--network`): connected/direct
with generation 1 at load; server killed and restarted: `change`
(connecting), `change` (unreachable), `offline`, `change` (connected),
`online`, generation 2.

The tunnel's `Idle` (closed after five minutes without use) is its own
state, `"idle"`, not `"connecting"`: nothing dials then, so an app
waiting out "connecting" would wait forever. It fires neither `offline`
nor `online`. tunnel-core only closes a connection for idleness once no
lease is out for the idle timeout, and every open stream holds one
(`IrohStream` keeps its `Lease`), so going idle loses no stream; a test
holds a stream across three idle timeouts
(`open_stream_keeps_the_connection_from_going_idle`). The other ways to
`Idle` don't come from a live connection with streams, except re-adding a
server with a different protocol, which closes the connection under its
streams.

### Window lifecycle

- `onKill`: the session is closed; reopening it isn't enough, the
  GeckoView has to be given the session again (`releaseSession` +
  `setSession`), or it stays blank behind the connecting screen.
- `onSessionStateChange` comes at most every 10 s
  (`browser.sessionstore.interval` in GeckoView), so a revived or
  restored window can come back up to 10 s behind.
- `settings put global always_finish_activities 1` has no effect on the
  emulator (the developer options screen also tells the activity
  manager), so `--ui` covers process death with `am kill` instead.

| Run | Result |
|---|---|
| desktop (`nix run .#desktop-check`, default and `--open`) | **22/22** each |
| emulator default, `--open` | **24/24** each |
| emulator `--ui` | **59/59** |
| emulator `--network` | **18/18** |
| `cargo test --workspace`, clippy `-D warnings`, `cargo fmt --check`, `assembleDebug`, `assembleRelease` | pass |

## Next

- In-app scanner, identity header. (Now tracked in [roadmap.md](../roadmap.md).)
