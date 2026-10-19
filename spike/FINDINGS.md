# Spike findings

Hostnames used `.iroh` until 2026-10-19 and `.alt` since (see
[TARGET.md](../TARGET.md)); the results below are written as they were
recorded.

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

## Phase 1B: GeckoView 158 on a a physical phone (Android 16)

Runner: `nix run .#device-check` (install first with
`cd android && ./gradlew installDebug`). The test app and proxy run on the
Mac, and the phone reaches them through `adb reverse`. The app gets the proxy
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
| physical phone, `--iroh` | **20/20**, including fail closed |
| both, direct mode (regression) | 18/18, 20/20 |

On the phone the iroh hop still runs on the Mac (the phone reaches the proxy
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
SDK) implement the design in [TARGET.md](../TARGET.md). `IrohConnector` gains
`Paired` and `Auto` protocols and one endpoint per server, and the CLI gains
`tunnel serve` (+ `invite`, `clients`, `remove`) and `tunnel socks --add`.
Runner: `--paired` starts one `tunnel serve` per origin, makes an invite for
each and has the proxy pair through the `kith://add` links.

| Run | Result |
|---|---|
| desktop Firefox 158, `--paired` | **18/18** |
| physical phone, `--paired` | **20/20**, including fail closed; first tunnel 16 ms, the rest 0 ms |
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

The Mac's application firewall is on with stealth mode. A newly built binary
that accepts incoming connections is blocked until someone answers the
"allow incoming connections?" prompt, so iroh only has the relay (about
100 ms per round trip here, even on loopback). This is the likely cause of the
slow first dumbpipe runs, and the subagent's paired smoke test (built while
nobody was at the Mac) stayed on the relay too. Allow `tunnel` and `dumbpipe`
or expect relay timings.

### Open points

- iroh 1.3 always sends QUIC keep-alives (5 s) and the builder can't turn
  them off, so closing idle endpoints (default 5 min) is what saves battery.
- A server that crashes (rather than shuts down) leaves a cached connection
  that looks alive until iroh's idle timeout (about 15–30 s). A CONNECT in that
  window succeeds at the SOCKS level and then fails. Phase 3's connection
  state work should cover this.
- A phone that isn't paired dials again on every CONNECT to learn that; a
  short negative cache would make "not paired" fail fast.
- Used-up and expired invites stay in the store (so pairing reports why);
  nothing prunes them yet.

## Phase 3, step 1: the tunnel in the app

`tunnel-ffi` wraps the proxy in one uniffi object (`Tunnel`: tokio runtime,
`IrohConnector::with_n0`, SOCKS5 on 127.0.0.1 with random credentials). The
app starts it once per process from a master secret kept with the Android
Keystore, adds the `add` intent extra's links (pairing where they carry an
invite), sends the extension the in-app proxy and every host, then loads the
page. Runner: `--in-app` with `--iroh` or `--paired`; the Mac only runs the
test app and the servers.

| Run | Result |
|---|---|
| physical phone, `--paired --in-app` (7 runs) | **20/20** each; first tunnel 24–39 ms, the rest 0 ms; all direct |
| physical phone, `--iroh --in-app` (4 runs) | **20/20** each; first tunnel 11–24 ms (the first run's 0 ms was a logging gap, since fixed) |
| physical phone direct, `--paired`, `--iroh` (regression) | 20/20 each |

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
| `device-check -- --ui` (scripted: add by paste and by link, page checks, restart, reopen without invite, remove) | 15/15 steps (subagent ×2, me ×1) |
| `--paired --in-app` | 20/20; first tunnel 24–49 ms, all direct |
| `--iroh --in-app`, `--paired`, direct | 20/20 each |
| desktop | 18/18 |

Screenshots: `spike/out/*/device-ui/` (`list-empty`, `confirm`, `app`,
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
answered through the UI, values checked on the Mac; the system picker
opened and cancelled; an upload through the debug build's
`debug.kith.file_prompt` hook, SHA-256 equal on page, server and Mac),
`/storage` (markers persist across visits; after removing and re-adding
the app without an invite, none are left), offline (`tunnel serve`
stopped: "Can't reach" after 30 s; restarted with the same state: the page
loaded by itself 2 s later), and not paired (`tunnel serve remove`: the
screen after 9 s; pairing again from its button recovers the window).

Screenshots in `spike/out/device-ui/`: `dialog-alert`, `dialog-confirm`,
`dialog-prompt`, `dialog-select`, `dialog-date`, `dialog-time`,
`dialog-multi`, `dialog-repost`, `file-picker`, `confirm-probe`,
`offline`, `not-paired` (plus the step 2 ones). `file-picker.png` shows
the phone's Google accounts; `spike/out` is not committed.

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
  until then it says "Checking…".
- A server that crashed leaves a connection that looks alive, so the probe
  says reachable and the screen shows "didn't load" until iroh notices.
- A probe for an app being added uses a temporary endpoint with the same
  key as the real one; tapping Add mid-probe briefly gives two.
- The dumbpipe probe only checks that a connection opens.
- Typing into the time input from adb loses keys while the keyboard opens;
  the check waits and verifies. A picture-in-picture window on the test
  phone covered list rows, so the check taps rows near their left edge.

## Emulator

`nix run .#emulator` boots an Android emulator for the device checks when
the phone isn't connected (`spike/emulator.sh`; Apple Silicon only). The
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
  close to the S25), 4 GB RAM, `-gpu swiftshader_indirect`, headless unless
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
  crashes may have coincided with the Mac's network changing (its DNS
  changed resolvers during the run), but that
  is unconfirmed. Reports: `~/Library/Logs/DiagnosticReports/qemu-system-
  aarch64-headless-*.ips`. The script always cold-boots (`-no-snapshot`).
- **Settings** (`spike/emulator.sh`): animations off (UI dumps don't catch
  transitions), no lock screen, screen always on, Private DNS off.

### Host network side effects

- **netsimd:** the emulator starts a `netsimd` (Wi-Fi, Bluetooth and UWB
  simulation, with its own NAT for the guest's Wi-Fi and the host's DNS
  servers as upstream). A clean stop ends it within a second, but crashes
  and launchers killed mid-start left orphans holding sockets, some still
  pointing at the host's VPN DNS resolver. Four ignored SIGTERM; after
  SIGKILL they stayed in state `E` (exiting) in the kernel. The script now
  reaps orphans of its own netsimd binary (parent 1, exact store path) on
  start, stop and after a crash, TERM then KILL. There is no flag to run
  without it short of dropping the virtio Wi-Fi device; `-netsim-args`
  passes netsimd options (e.g. `--idle-shutdown-timeout`).
- **DNS-over-TLS leak:** Android's Private DNS (opportunistic by default)
  tried TLS to its DNS server, 10.0.2.3:853. That address only exists
  inside the emulator's NAT, but the connection left the Mac from its real
  address towards 10.0.2.3. The script turns Private DNS off.
- **DNS:** the guest resolves through the emulator, which uses the Mac's
  resolvers at boot (the host's VPN DNS or the router).
- **Firewall:** didn't get in the way. The guest's packets reach `tunnel
  serve` and `dumbpipe` from the Mac's own addresses, and every in-app run
  was direct (below).

### Results

| Run | Result |
|---|---|
| direct | **20/20** (×2) |
| `--paired` | **20/20** (×2); first tunnel 11–17 ms, all direct (iroh on the Mac) |
| `--paired --in-app` | **20/20** (×4, plus 19/19 with `--no-internet` and trace logs); first tunnel 12–14 ms, the rest 0 ms; all direct. Four more runs failed because of the emulator, not the app: three crashes (above), one started before the network settled |
| `--iroh --in-app` | **20/20** (×2); 7–10 ms per connection; all direct |
| `--ui` | **37/37** (×2, after fixing the time input; 36/37 before) |

Each suite takes about as long as on the phone (page suites 20–25 s, `--ui`
about 5 min).

- **Direct, but not NAT traversal.** The guest is behind QEMU's user-mode
  NAT (eth0 10.0.2.15 is mobile data, wlan0 10.0.2.16 is Wi-Fi through
  netsimd). Its UDP leaves through host sockets, so the "direct" paths iroh
  picked were the Mac's own addresses seen from inside: its global IPv6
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
| `adb emu network delay …` / `network speed …` | accepted (status shows the values), but **no effect**: TCP connects to the Mac and to 1.1.1.1 and a 2 MB download took the same time with `delay 500`, `gprs` or `edge` |
| ICMP (`ping`) | not useful: 10.0.2.2 answers locally, outside addresses give garbage |

So Wi-Fi to mobile data handover can be scripted, but both networks NAT
through the same Mac, so it's a change of interface and address, not of
path. Latency and bandwidth shaping need something else (e.g. a shaping
proxy, or `tc` on a rooted guest).

### Still needs the phone

Real networks and NAT traversal (holepunching, relay fallback, IPv6 on
mobile data), Wi-Fi to cellular handover on real radios, doze, battery and
OEM quirks (Samsung's keyboard and PiP), scanning QR codes with the real
camera, and performance numbers (connect times here are host-local).

## Next

- Shortcuts as separate tasks, manifest name/icon/colours and `display`,
  status pill, in-app scanner, identity header (TARGET.md sequence, step 5).
