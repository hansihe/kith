"use strict";

// Routes *.alt through the app's loopback SOCKS5 proxy, and applies the
// Gecko prefs the app needs (secure-context allowlist etc.) through the
// irohPrefs experiment API.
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
  console.info(`iroh tunnel: proxy on 127.0.0.1:${next.port}`);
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
    console.warn("iroh tunnel: no proxy config yet, failing request closed");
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

browser.proxy.onRequest.addListener(async () => {
  await waitForConfig();
  return proxyInfo();
}, { urls: PROXIED_URLS });

browser.proxy.onError.addListener((e) => console.error("iroh tunnel: proxy error", e));

async function applyPrefs(prefs) {
  if (!browser.irohPrefs) throw new Error("irohPrefs experiment API unavailable");
  const applied = {};
  for (const [name, value] of Object.entries(prefs ?? {})) {
    await browser.irohPrefs.set(name, value);
    applied[name] = await browser.irohPrefs.get(name);
  }
  return applied;
}

// Configs are applied one at a time, so a newer one always wins.
let applying = Promise.resolve();

function onNativeMessage(port, msg) {
  if (msg?.type !== "config") return;
  applying = applying.then(() => applyConfig(port, msg));
}

async function applyConfig(port, msg) {
  const reply = (r) => {
    try {
      port.postMessage({ type: "configured", id: msg.id ?? null, ...r });
    } catch (e) {
      console.warn("iroh tunnel: app went away before the reply", e);
    }
  };
  try {
    const prefs = await applyPrefs(msg.prefs);
    setConfig(msg.proxy);
    reply({ ok: true, prefs });
  } catch (e) {
    // The previous config (if any) stays in force.
    console.error("iroh tunnel: config failed", e);
    reply({ ok: false, error: String(e?.message ?? e) });
  }
}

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
