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

## Next

- Phase 3, step 3: dialogs and file picker, the offline screen, and a probe
  when adding without an invite.
