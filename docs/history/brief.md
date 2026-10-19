> **Historical working notes.** This is the brief the project started from.
> It describes superseded designs (the `.iroh` suffix, a YAML config file
> for prefs, a no-auth SOCKS proxy, a hostname table). See
> [design.md](../design.md) for the current design.

# Briefing: Serving a full web app over iroh inside GeckoView

## Goal

Load a complete remote web app in an Android GeckoView under a readable "domain" (e.g. `http://myapp.iroh`). All traffic goes over iroh (QUIC, peer-to-peer) instead of DNS/TCP. The app must work as it would on a normal secure origin:

- page loads, assets, `fetch`/XHR
- **POST/PUT bodies and WebSockets**. These are hard requirements.
- secure-context-only APIs: service workers, WebCrypto, Secure cookies, etc.

## Decision so far

**Engine: GeckoView**, using **proxy routing plus a secure-context allowlist**. This is "Option 1".

Alternatives considered and rejected:

- **Android System WebView + `shouldInterceptRequest`.** Rejected. The interception API never exposes request bodies and never sees WebSockets, and both are required.
- **Android WebView + `ProxyController` + a local TLS-terminating proxy with a per-install private CA.** Viable but held in reserve. It needs local TLS termination, and it is unproven whether WebView trusts the CA for subresources and `wss://`.
- **Patching `fetch`/`WebSocket` in JS and tunnelling over a bridge.** Rejected. It misses form posts, `sendBeacon`, workers and third-party code.

## Architecture

```
GeckoView page (http://myapp.iroh)
   │  all requests to *.iroh
   ▼
Built-in WebExtension: proxy.onRequest → {type:"socks", 127.0.0.1:PORT, proxyDNS:true}
   │
   ▼
Local SOCKS5 server (Rust, in-app, 127.0.0.1 only)
   │  CONNECT myapp.iroh:80 → look up NodeId for "myapp"
   ▼
iroh connection (custom ALPN) → one bi-stream per TCP connection, raw byte pipe
   │
   ▼
Remote peer: accept stream → connect to 127.0.0.1:APP_PORT → pipe bytes
```

Key property: the proxy **does not parse HTTP**. It moves raw bytes, so bodies, WebSockets, SSE, streaming and chunked encoding all work without special handling. iroh already provides encryption and peer authentication, so there is **no TLS layer**. The browser speaks plain `http://`, and the allowlist makes it a secure context.

## Components to build

### 1. Rust core (iroh + SOCKS5), exposed to Android

- An iroh `Endpoint` with a dedicated ALPN, e.g. `b"iroh-http-tunnel/0"`.
- **Client side (on the phone):** a minimal SOCKS5 server bound to `127.0.0.1` on an ephemeral port.
  - Support only no-auth and the `CONNECT` command with address type `0x03` (domain name). Reject everything else.
  - Map hostname → NodeId. The table is maintained by the app, or the NodeId is encoded in the label (a base32 NodeId fits within the 63-character DNS label limit).
  - For each TCP connection: open (or reuse) the iroh connection to that NodeId, `open_bi()`, then copy bytes in both directions until either side closes. Handle half-close correctly.
- **Server side (on the peer hosting the app):** accept connections on the ALPN, `accept_bi()`, connect to `127.0.0.1:APP_PORT`, and copy in both directions.
  - Optionally restrict which NodeIds may connect.
- Bindings: uniffi or JNI. Expose `start(...) -> port`, `stop()`, and functions to add or remove host mappings.
- Prior art worth checking: n0's **dumbpipe**, which forwards TCP over iroh. Its stream-pipe logic may be reusable.
- **iroh's API changes between versions.** Check the current docs and examples for `Endpoint`, ALPN, `connect`, `open_bi`/`accept_bi`. Do not rely on memory.

### 2. GeckoView built-in WebExtension

Ship it in the APK assets and install it with `runtime.webExtensionController.ensureBuiltIn(...)`.

The manifest needs:

- `"proxy"` permission plus host permissions covering `*://*.iroh/*`. `proxy.onRequest` only fires for URLs inside the extension's host permissions, so the filter must be a subset of them.
- `browser_specific_settings.gecko.strict_min_version` set to `"91.1.0"` or higher. The `proxy` permission requires it.
- `nativeMessaging` / `geckoViewAddons`, if the SOCKS port is passed from the app at runtime.

Background script sketch:

```js
let socksPort = null; // received from the app via native messaging

browser.proxy.onRequest.addListener(
  () => ({ type: "socks", host: "127.0.0.1", port: socksPort, proxyDNS: true }),
  { urls: ["*://*.iroh/*"] }
);

browser.proxy.onError.addListener(e => console.error("proxy error", e));
```

Return the SOCKS info only for `*.iroh` (enforced by the filter). Everything else stays direct.

`proxyDNS: true` is essential. Without it, Gecko tries to resolve `myapp.iroh` locally and fails.

### 3. Secure context via pref

- Pref: `dom.securecontext.allowlist`. It is a comma-separated list of **hostnames**, with no ports and no wildcards (confirm whether wildcards work).
- GeckoView has no general API for setting arbitrary prefs. Use the YAML config file:
  1. Before building the `GeckoRuntime`, write a file to app-private storage:
     ```yaml
     prefs:
       dom.securecontext.allowlist: "myapp.iroh,otherapp.iroh"
     ```
  2. Point GeckoView at it:
     ```kotlin
     GeckoRuntimeSettings.Builder()
         .configFilePath(file.absolutePath)
         // ...
         .build()
     ```
  This hook is documented for automation, so treat it as semi-supported. Pin the GeckoView version.
- Prefs are applied at runtime startup. A new hostname probably requires a runtime restart (verify). Prefer a stable, small set of hostnames, or a scheme where names are known before startup.

## Known risks and watch-items

1. **Mixed-content bug on allowlisted hosts** (Mozilla bug 1918915). Gecko has been upgrading display content (images etc.) on allowlisted http hosts to https, which breaks those loads. A fix and a test appear to have landed in mozilla-central. Confirm that the GeckoView version we pin includes it. If it doesn't, images and media will fail to load.
2. **HTTPS-Only / HTTPS-First.** Make sure GeckoView isn't configured to force upgrades (check `allowInsecureConnections` and the https-first prefs). Otherwise `http://myapp.iroh` may be upgraded and fail.
3. **WebSockets through `proxy.onRequest`.** The expectation is that WS upgrade requests are routed too. Verify early.
4. **Host header.** The remote app receives `Host: myapp.iroh`. Dev servers and frameworks with host checks (e.g. Vite `allowedHosts`, Django `ALLOWED_HOSTS`) must accept it. Apps that generate absolute URLs or redirects need it as their base URL.
5. **Origin isolation.** Use one hostname per app or peer, so cookies, storage and service workers stay separated.
6. **TLD choice.** Use `.iroh` (or similar). Never `.local` (that is mDNS).

## Verification plan (do these first, as a spike)

Spike: build one remote peer serving a test app, plus the phone client. Then check each of the following:

1. Page and assets load at `http://myapp.iroh`.
2. `window.isSecureContext === true`.
3. A POST with a JSON body and a multipart file upload both arrive intact.
4. A WebSocket echo round-trips.
5. A service worker registers.
6. `crypto.subtle` is available.
7. A `Secure` cookie is set and sent back.
8. Images load, which is the check for the mixed-content bug.
9. A non-`.iroh` site still loads directly, without going through the proxy.

## Fallback if Option 1 blocks

Switch to Android WebView with:

- `ProxyController` and reverse bypass, so only `*.iroh` goes to the proxy;
- a local proxy that terminates TLS with a per-install CA, name-constrained to `.iroh` if possible (`rcgen` + `rustls`);
- WebView trusting that CA through `network_security_config` or a scoped `onReceivedSslError` check.

Test certificate trust for navigation, subresources and `wss://` before committing to it.

## References

- MDN `proxy.onRequest`: https://developer.mozilla.org/en-US/Add-ons/WebExtensions/API/proxy/onRequest
- MDN `proxy` API: https://developer.mozilla.org/en-US/Add-ons/WebExtensions/API/proxy
- GeckoView config file / automation: https://firefox-source-docs.mozilla.org/mobile/android/geckoview/consumer/automation.html
- `GeckoRuntimeSettings.Builder#configFilePath`: https://mozilla.github.io/geckoview/javadoc/mozilla-central/org/mozilla/geckoview/GeckoRuntimeSettings.Builder.html
- Secure-context allowlist test: https://searchfox.org/firefox-main/source/dom/security/test/unit/test_isOriginPotentiallyTrustworthy.js
- Mixed-content bug: https://bugzilla.mozilla.org/show_bug.cgi?id=1918915
- Allowlist no-upgrade test: https://searchfox.org/firefox-main/source/dom/security/test/mixedcontentblocker/browser_securecontext_allowlist_no_upgrade.js
- androidx.webkit `ProxyConfig.Builder` (fallback): https://developer.android.com/reference/kotlin/androidx/webkit/ProxyConfig.Builder
