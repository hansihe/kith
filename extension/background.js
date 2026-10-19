"use strict";

// Routes *.alt through the app's loopback SOCKS5 proxy, and applies the
// Gecko prefs the app needs (secure-context allowlist etc.) through the
// kithPrefs experiment API.
//
// The app sends { type: "config", id, proxy: { port, username, password },
// prefs: { name: value } } over native messaging and gets back
// { type: "configured", id, ok, prefs | error }. It sends a new config
// whenever the proxy or the app list changes; each one re-applies the prefs
// and replaces the proxy settings, in the order they arrived. The extension
// says { type: "ready" } on every (re)connect, and the app answers with its
// current config. Desktop test runs provide the proxy config through
// config.js and set prefs themselves.
//
// Requests made before the first config arrives fail closed. They must never
// fall through to a direct connection, which would leak *.alt names to DNS.
//
// Cross-app requests fail closed too. The tunnel attaches this phone's
// paired identity to every stream, so a request to <X>.alt is authenticated
// as the phone whoever made it. Only requests that belong to <X>.alt itself
// may go out: those whose top-level document (or, for workers and service
// workers, whose own origin) is <X>.alt, plus top-level navigations and the
// app's own document-less fetches (see crossAppRefusal).
//
// The app also pushes each app's connection state ({ type: "states",
// states: { host: { state, path, rttMs, generation } } }, the full map on
// every change), which content scripts expose to the app's pages as
// window.kith (see page.js and web/kith.d.ts).

const PROXIED_URLS = ["*://*.alt/*"];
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

function proxyInfo() {
  if (!config) {
    console.warn("Kith: no proxy config yet, failing request closed");
    return FAIL_CLOSED;
  }
  return {
    type: "socks",
    host: "127.0.0.1",
    port: config.port,
    username: config.username,
    password: config.password,
    proxyDNS: true,
  };
}

function hostOf(url) {
  try {
    return new URL(url).hostname.toLowerCase();
  } catch {
    return null;
  }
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
 *   (system principal: the app's GeckoWebExecutor fetches, no tab).
 */
function crossAppRefusal(details) {
  const target = hostOf(details.url);
  if (details.type === "main_frame") {
    // Opening the window's page: the app (no originUrl), or a page of the
    // same app navigating. Another page sending the window to this app
    // (a link, a form post, a redirect it started) is refused; app
    // windows hand such links to the other app's window anyway.
    const origin = details.originUrl && hostOf(details.originUrl);
    return origin && origin !== target ? `top-level load started by ${origin}` : null;
  }
  const ancestors = details.frameAncestors ?? [];
  const top = ancestors.length ? ancestors[ancestors.length - 1].url : details.documentUrl;
  if (top) {
    return hostOf(top) === target ? null : `from a page of ${hostOf(top) ?? top}`;
  }
  if (details.tabId === -1 && !details.originUrl) return null;
  return "from a document without an origin";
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
    return proxyInfo();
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
  if (msg?.type === "states") {
    setStates(msg.states ?? {});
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
    setConfig(msg.proxy);
    reply({ ok: true, prefs });
  } catch (e) {
    // The previous config (if any) stays in force.
    console.error("Kith: config failed", e);
    reply({ ok: false, error: String(e?.message ?? e) });
  }
}

// --- window.kith ----------------------------------------------------------
//
// A page reads kith.connection synchronously from document_start, before it
// could ask us anything. So each app host has a content script registration
// (contentScripts.register) whose first script is a snippet carrying that
// host's current state, followed by page.js, which builds the API from
// it. A state change replaces the registration (new pages get the new
// state) and goes to the pages already open over their ports. A page that
// loads while a registration is being replaced may start with the state
// before; the state it gets on connecting corrects it (firing "change").

/** host → { state, path, rttMs, generation }, as the app last sent it. */
const pageStates = new Map();
/** host → the registration for it (a promise), in the order they were made. */
const registrations = new Map();
/** host → the ports of the pages (frames) showing it. */
const pagePorts = new Map();

/** Whether a page would see a difference: rttMs alone fires no "change". */
function samePageState(a, b) {
  return a && b && a.state === b.state && a.path === b.path && a.generation === b.generation;
}

function setStates(states) {
  for (const host of [...pageStates.keys()]) {
    if (!(host in states)) {
      pageStates.delete(host);
      register(host, null);
    }
  }
  for (const [host, state] of Object.entries(states)) {
    const before = pageStates.get(host);
    pageStates.set(host, state);
    if (!samePageState(before, state)) register(host, state);
    for (const port of pagePorts.get(host) ?? []) port.postMessage(state);
  }
}

/**
 * Replaces host's registration with one for state (null: none). Each
 * replacement waits for the one before, so the newest always wins; the old
 * one goes once the new one is in place.
 */
function register(host, state) {
  const before = registrations.get(host) ?? Promise.resolve(null);
  const next = before.then(async (old) => {
    let registered = null;
    if (state) {
      try {
        registered = await browser.contentScripts.register({
          matches: [`*://${host}/*`],
          js: [
            { code: `var KITH_INITIAL = ${JSON.stringify({ host, ...state })};` },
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

browser.runtime.onConnect.addListener((port) => {
  if (port.name !== "kith-connection") return;
  // The frame's own URL, not anything the page could say.
  const host = hostOf(port.sender?.url ?? "");
  const ports = pagePorts.get(host) ?? new Set();
  pagePorts.set(host, ports);
  ports.add(port);
  port.onDisconnect.addListener(() => ports.delete(port));
  const state = pageStates.get(host);
  if (state) port.postMessage(state);
});

// The background page can start before the app has registered its message
// delegate, in which case the port disconnects straight away. Reconnect
// whenever the port goes away, so later configs still reach us; the config
// we have stays in force meanwhile.
function connectToApp() {
  const port = browser.runtime.connectNative(NATIVE_APP);
  port.onMessage.addListener((msg) => onNativeMessage(port, msg));
  port.onDisconnect.addListener(() => setTimeout(connectToApp, config ? 2000 : 500));
  port.postMessage({ type: "ready" });
}

if (globalThis.TUNNEL_CONFIG) {
  setConfig(globalThis.TUNNEL_CONFIG);
} else {
  connectToApp();
}
