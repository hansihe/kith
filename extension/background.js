"use strict";

// Routes *.alt through the app's loopback SOCKS5 proxy, has Gecko trust
// the tunnel's local CA, and applies the Gecko prefs the app needs, through
// the kithPrefs experiment API. Apps are https origins (https://<id>.alt):
// the tunnel ends TLS with a certificate from that CA, which is
// name-constrained to .alt.
//
// The app sends { type: "config", id, proxy: { port, password },
// ca: base64 DER, prefs: { name: value } } over native messaging and gets
// back { type: "configured", id, ok, prefs, ca | error }. Each config
// trusts the CA (replacing any earlier Kith CA), re-applies the prefs and
// replaces the proxy settings, in the order they arrived. The extension
// says { type: "ready" } on every (re)connect, and the app answers with its
// current config. Desktop test runs provide the proxy config through
// config.js, and set prefs and trust the CA themselves.
//
// Requests made before the first config arrives fail closed. They must never
// fall through to a direct connection, which would leak *.alt names to DNS.
//
// Cross-app requests fail closed too. The tunnel attaches this phone's
// paired identity to every stream, so a request to an .alt host is
// authenticated as the phone whoever made it. An app is one site: its
// origin <X>.alt and its backends <B>.<X>.alt (Gecko treats .alt as a
// public suffix). Only requests that belong to that site may go out: those
// whose top-level document (or, for workers and service workers, whose own
// origin) is on it, plus top-level navigations to the app's origin and the
// app's own document-less fetches (see crossAppRefusal). Backend hosts are
// never documents: not top level, not in frames. What an app's server
// exposes (<label>-<X>.alt) is its own site, shown only in the app's
// frames, and its pages reach it alone. Behind these checks,
// each request goes to the tunnel with the app it is for as the SOCKS
// username, and the tunnel refuses other apps' hosts too (see appOf).
//
// The app also pushes every app's view ({ type: "views", views: { appHost:
// view } }, all of them on every change; the tunnel builds them, see
// tunnel-ffi's page_view.rs), which content scripts expose to the app's
// pages as window.kith (see page.js and web/kith.d.ts). A page's
// kith.addBackend goes to the app as { type: "addBackend", requestId, app,
// link }, and the app answers { type: "addBackendResult", requestId,
// result: "added" | "cancelled" | "error", host?, error? }, after the views
// that include the new backend.

const PROXIED_URLS = ["*://*.alt/*"];
// Request types that load a document (or a plugin) from the target.
const DOCUMENT_TYPES = new Set(["main_frame", "sub_frame", "object"]);
const NATIVE_APP = "tunnel";
const CONFIG_WAIT_MS = 10000;

// Nothing listens on port 1, and Android apps can't bind it, so this
// proxy always fails the request.
const FAIL_CLOSED = { type: "socks", host: "127.0.0.1", port: 1, proxyDNS: true };

let config = null;
let configWaiters = [];

function setConfig(next) {
  config = next;
  console.info(`Kith: proxy on 127.0.0.1:${next.port}`);
  for (const resolve of configWaiters) resolve();
  configWaiters = [];
}

function waitForConfig() {
  if (config) return Promise.resolve();
  return new Promise((resolve) => {
    configWaiters.push(resolve);
    setTimeout(resolve, CONFIG_WAIT_MS);
  });
}

/** The proxy for a request to an .alt host, as the app it is for (appOf). */
function proxyInfo(details) {
  if (!config) {
    console.warn("Kith: no proxy config yet, failing request closed");
    return FAIL_CLOSED;
  }
  return {
    type: "socks",
    host: "127.0.0.1",
    port: config.port,
    username: appOf(details),
    password: config.password,
    proxyDNS: true,
  };
}

function hostOf(url) {
  try {
    return new URL(url).hostname.toLowerCase().replace(/\.$/, "");
  } catch {
    return null;
  }
}

/**
 * The site of an .alt host: the app's origin host, `<X>.alt` for both
 * `<X>.alt` and a backend `<B>.<X>.alt`. Other hosts are their own site.
 */
function siteOf(host) {
  if (!host?.endsWith(".alt")) return host;
  const labels = host.split(".");
  return labels.slice(-2).join(".");
}

/** Whether host is a backend's, `<B>.<X>.alt`, rather than an app's origin. */
function isBackendHost(host) {
  return host.endsWith(".alt") && host.split(".").length > 2;
}

// What an app's server exposes: `<label>-<X>.alt`, its own site (see
// kith_proto::exposed). Ids are z-base-32, without a hyphen.
const EXPOSED_HOST = /^[a-z0-9]{1,10}-([ybndrfg8ejkmcpqxot1uwisza345h769]{52})\.alt$/;

/** For an exposed host, the host of the app that exposes it; else null. */
function exposedApp(host) {
  const m = host && EXPOSED_HOST.exec(host);
  return m ? `${m[1]}.alt` : null;
}

/** A document's host, also for blob: URLs (their origin's host). */
function documentHostOf(url) {
  return url?.startsWith("blob:") ? hostOf(url.slice(5)) : hostOf(url);
}

/**
 * The exposed host whose pages made a request, if any: when the document
 * that made it, or any frame above it, is on one. So the frames an
 * exposed page makes without a host of their own (about:blank, srcdoc,
 * data:, sandboxed ones) and its workers count as its own.
 */
function exposedContext(details) {
  const urls = [details.documentUrl, ...(details.frameAncestors ?? []).map((a) => a?.url)];
  for (const url of urls) {
    const host = documentHostOf(url);
    if (exposedApp(host)) return host;
  }
  return null;
}

/**
 * Why a request to an .alt host must not go out, or null if it may.
 *
 * Checked twice, failing closed both times:
 *
 * - webRequest.onBeforeRequest cancels the request. It sees every request
 *   about to go out, redirects included, from any document (with
 *   <all_urls>, which is why the extension asks for it), except Gecko's
 *   own and those of pages extensions may not touch at all.
 * - The proxy filter, which every request to *.alt passes to reach the
 *   tunnel at all, sends a refused one nowhere. It sees those exceptions
 *   too, but not every redirect: in GeckoView 158, a page's request that
 *   its service worker passed on, redirected by the server to another
 *   app, sometimes reached that app without the filter being asked about
 *   the new URL (the proxy chosen for the first one was kept). webRequest
 *   stops those.
 *
 * What the request's details say:
 *
 * - documentUrl is the loading principal: the document that made the
 *   request (for a subframe load, its parent), or the worker or service
 *   worker itself. frameAncestors lists the frames above it, up to the top
 *   (none for a top-level document's requests or a service worker's).
 * - A request from an opaque origin (a sandboxed frame, a data: document)
 *   has no documentUrl, so it is judged by its frame's top alone, and
 *   refused without one.
 * - Document-less requests are top-level navigations and Gecko's own loads
 *   (system principal, no tab).
 *
 * What an app's server exposes (`<label>-<X>.alt`, docs/design.md,
 * "Exposed hosts") is another site that the app's pages show in frames,
 * whose top is the app: the app's site check alone would let its pages
 * reach the app. Two rules on top of it:
 *
 * 1. It is only ever a frame (or object) whose parent is a document of
 *    its app's own origin, in that app's window; other requests to it
 *    need its app as their top.
 * 2. Requests made by its documents (exposedContext) go to it alone.
 */
function crossAppRefusal(details) {
  const target = hostOf(details.url);
  if (!target) return "no host";
  if (isBackendHost(target) && DOCUMENT_TYPES.has(details.type)) {
    return `a backend as a document (${details.type})`;
  }
  if (details.type === "main_frame") {
    if (exposedApp(target)) return "an exposed host as the page";
    // Opening the window's page: the app (no originUrl), or a page of the
    // same app navigating. Another page sending the window to this app
    // (a link, a form post, a redirect it started) is refused; app
    // windows hand such links to the other app's window anyway.
    const origin = details.originUrl && hostOf(details.originUrl);
    return origin && origin !== target ? `top-level load started by ${origin}` : null;
  }
  const exposed = exposedContext(details);
  if (exposed) return exposed === target ? null : `from what ${exposed} exposes`;
  const ancestors = details.frameAncestors ?? [];
  const top = ancestors.length ? ancestors[ancestors.length - 1].url : details.documentUrl;
  const targetApp = exposedApp(target);
  if (targetApp) {
    const from = top && hostOf(top);
    if (siteOf(from) !== targetApp) return `an exposed host from a page of ${from ?? top}`;
    const parent = hostOf(details.documentUrl);
    if (DOCUMENT_TYPES.has(details.type) && parent !== targetApp) {
      return `an exposed host as a frame of ${parent ?? details.documentUrl}`;
    }
    return null;
  }
  if (top) {
    const from = hostOf(top);
    return from && siteOf(from) === siteOf(target) ? null : `from a page of ${from ?? top}`;
  }
  if (details.tabId === -1 && !details.originUrl) return null;
  return "from a document without an origin";
}

/**
 * The app a request to an .alt host is made for, which goes to the tunnel
 * as the SOCKS username: the site of the top-level document it comes from
 * (for workers and service workers, their own origin), as crossAppRefusal
 * finds it; for a top-level load and Gecko's own requests, the target's.
 * The tunnel lets each app's username reach that app's hosts only, so a
 * request crossAppRefusal wrongly allowed, or one that keeps a proxy
 * chosen for another URL (a redirect the filter isn't asked about), still
 * can't reach another app. A top that isn't an .alt app (127.0.0.1, say)
 * reaches nothing.
 *
 * Requests made by an exposed host's documents, and those for it (its
 * frame's load), go as that exposed host, which the tunnel lets reach
 * that host alone.
 */
function appOf(details) {
  const target = hostOf(details.url);
  if (details.type === "main_frame") return siteOf(target);
  const exposed = exposedContext(details);
  if (exposed) return exposed;
  if (exposedApp(target)) return target;
  const ancestors = details.frameAncestors ?? [];
  const top = ancestors.length ? ancestors[ancestors.length - 1].url : details.documentUrl;
  if (top) return siteOf(hostOf(top)) ?? "";
  return siteOf(target);
}

/** crossAppRefusal, logged; an exception refuses too. */
function refusal(details, by) {
  let why;
  try {
    why = crossAppRefusal(details);
  } catch (e) {
    why = `check failed: ${e}`;
  }
  if (why) console.warn(`Kith: refused (${by}) ${details.type} ${details.url} ${why}`);
  return why;
}

browser.webRequest.onBeforeRequest.addListener(
  (details) => (refusal(details, "webRequest") ? { cancel: true } : {}),
  { urls: PROXIED_URLS },
  ["blocking"],
);

browser.proxy.onRequest.addListener(async (details) => {
  // Any exception here would let the request go out directly.
  try {
    if (refusal(details, "proxy")) return FAIL_CLOSED;
    await waitForConfig();
    return proxyInfo(details);
  } catch (e) {
    console.error("Kith: proxy filter failed, failing request closed", e);
    return FAIL_CLOSED;
  }
}, { urls: PROXIED_URLS });

browser.proxy.onError.addListener((e) => console.error("Kith: proxy error", e));

async function applyPrefs(prefs) {
  if (!browser.kithPrefs) throw new Error("kithPrefs experiment API unavailable");
  const applied = {};
  for (const [name, value] of Object.entries(prefs ?? {})) {
    await browser.kithPrefs.set(name, value);
    applied[name] = await browser.kithPrefs.get(name);
  }
  return applied;
}

// Configs are applied one at a time, so a newer one always wins.
let applying = Promise.resolve();

function onNativeMessage(port, msg) {
  if (msg?.type === "views") {
    setViews(msg.views ?? {});
    return;
  }
  if (msg?.type === "addBackendResult") {
    addBackendDone(msg);
    return;
  }
  if (msg?.type !== "config") return;
  applying = applying.then(() => applyConfig(port, msg));
}

async function applyConfig(port, msg) {
  const reply = (r) => {
    try {
      port.postMessage({ type: "configured", id: msg.id ?? null, ...r });
    } catch (e) {
      console.warn("Kith: app went away before the reply", e);
    }
  };
  try {
    const prefs = await applyPrefs(msg.prefs);
    // Before any .alt load goes out on this config: without the CA every
    // one would fail its certificate check.
    if (typeof msg.ca !== "string") throw new Error("no CA in the config");
    const ca = await browser.kithPrefs.trustCa(msg.ca);
    if (!ca.trusted) throw new Error(`the local CA isn't trusted: ${JSON.stringify(ca)}`);
    console.info(`Kith: local CA ${JSON.stringify(ca)}`);
    setConfig(msg.proxy);
    reply({ ok: true, prefs, ca });
  } catch (e) {
    // The previous config (if any) stays in force.
    console.error("Kith: config failed", e);
    reply({ ok: false, error: String(e?.message ?? e) });
  }
}

// --- window.kith ----------------------------------------------------------
//
// A page reads kith.connection synchronously from document_start, before it
// could ask us anything. So each app's origin host has a content script
// registration (contentScripts.register) whose first script is a snippet
// carrying that app's current view (below), followed by page.js, which
// builds the API from it. A change replaces the registration (new pages get
// the new view) and goes to the pages already open over their ports. A page
// that loads while a registration is being replaced may start with the view
// before; the view it gets on connecting corrects it (firing "change").
//
// An app's view: { host, connection, backends: [{ id, host, url, name,
// connection }], update }, where each connection is { state, path, rttMs,
// generation } (connection is null for an app without its own server), and
// update is a signed app's { version, ready } (null for others). Backend
// hosts get no registration: they are never documents.

/** App origin host → its view as last registered. */
const views = new Map();
/** host → the registration for it (a promise), in the order they were made. */
const registrations = new Map();
/** App origin host → the ports of the pages (frames) showing it. */
const pagePorts = new Map();

/** A view without round-trip times: a page would see no difference. */
function viewKey(view) {
  const strip = (c) => c && { state: c.state, path: c.path, generation: c.generation };
  return JSON.stringify({
    ...view,
    connection: strip(view.connection),
    backends: view.backends.map((b) => ({ ...b, connection: strip(b.connection) })),
  });
}

function setViews(next) {
  const apps = new Map(Object.entries(next).filter(([host]) => !isBackendHost(host)));

  for (const host of [...views.keys()]) {
    if (!apps.has(host)) {
      views.delete(host);
      register(host, null);
    }
  }
  for (const [host, view] of apps) {
    const before = views.get(host);
    if (before && JSON.stringify(before) === JSON.stringify(view)) continue;
    views.set(host, view);
    if (!before || viewKey(before) !== viewKey(view)) register(host, view);
    for (const port of pagePorts.get(host) ?? []) port.postMessage({ type: "view", view });
  }
}

/**
 * Replaces host's registration with one for view (null: none). Each
 * replacement waits for the one before, so the newest always wins; the old
 * one goes once the new one is in place.
 */
function register(host, view) {
  const before = registrations.get(host) ?? Promise.resolve(null);
  const next = before.then(async (old) => {
    let registered = null;
    if (view) {
      try {
        registered = await browser.contentScripts.register({
          matches: [`*://${host}/*`],
          js: [
            { code: `var KITH_INITIAL = ${JSON.stringify(view)};` },
            { file: "page.js" },
          ],
          runAt: "document_start",
          allFrames: true,
        });
      } catch (e) {
        console.error(`Kith: registering window.kith for ${host} failed`, e);
      }
    }
    await old?.unregister().catch(() => {});
    return registered;
  });
  registrations.set(host, next);
}

// kith.addBackend: page → here → the app, which asks the user; its answer
// goes back to the page that asked. One request per app at a time.

let nativePort = null;
let nextRequest = 1;
/** Request id → { port, id: the page's id, app }. */
const addRequests = new Map();

function addBackend(port, app, msg) {
  const answer = (r) => {
    try {
      port.postMessage({ type: "addBackendResult", id: msg.id, ...r });
    } catch {}
  };
  if (typeof msg.link !== "string" || msg.link.length > 4096) {
    return answer({ result: "error", error: "not a link" });
  }
  if ([...addRequests.values()].some((r) => r.app === app)) {
    return answer({ result: "error", error: "another request is waiting for the user" });
  }
  if (!nativePort) return answer({ result: "error", error: "Kith isn't ready" });
  const requestId = nextRequest++;
  addRequests.set(requestId, { port, id: msg.id, app });
  try {
    nativePort.postMessage({ type: "addBackend", requestId, app, link: msg.link });
  } catch (e) {
    addRequests.delete(requestId);
    answer({ result: "error", error: "Kith isn't ready" });
  }
}

function addBackendDone(msg) {
  const request = addRequests.get(msg.requestId);
  if (!request) return;
  addRequests.delete(msg.requestId);
  const { type, requestId, ...result } = msg;
  try {
    request.port.postMessage({ type: "addBackendResult", id: request.id, ...result });
  } catch {}
}

/** The app went away: nobody will answer the requests waiting. */
function failAddRequests() {
  for (const requestId of [...addRequests.keys()]) {
    addBackendDone({ requestId, result: "error", error: "Kith went away" });
  }
}

browser.runtime.onConnect.addListener((port) => {
  if (port.name !== "kith-connection") return;
  // The frame's own URL, not anything the page could say. page.js only
  // runs on app origins, but check: a backend host is never an app.
  const host = hostOf(port.sender?.url ?? "");
  if (!host || isBackendHost(host)) {
    port.disconnect();
    return;
  }
  const ports = pagePorts.get(host) ?? new Set();
  pagePorts.set(host, ports);
  ports.add(port);
  port.onDisconnect.addListener(() => {
    ports.delete(port);
    // The page is gone; its request may still be answered, to nobody.
  });
  port.onMessage.addListener((msg) => {
    if (msg?.type === "addBackend") addBackend(port, host, msg);
  });
  const view = views.get(host);
  if (view) port.postMessage({ type: "view", view });
});

// The background page can start before the app has registered its message
// delegate, in which case the port disconnects straight away. Reconnect
// whenever the port goes away, so later configs still reach us; the config
// we have stays in force meanwhile.
function connectToApp() {
  const port = browser.runtime.connectNative(NATIVE_APP);
  nativePort = port;
  port.onMessage.addListener((msg) => onNativeMessage(port, msg));
  port.onDisconnect.addListener(() => {
    if (nativePort === port) nativePort = null;
    failAddRequests();
    setTimeout(connectToApp, config ? 2000 : 500);
  });
  port.postMessage({ type: "ready" });
}

if (globalThis.TUNNEL_CONFIG) {
  setConfig(globalThis.TUNNEL_CONFIG);
} else {
  connectToApp();
}
