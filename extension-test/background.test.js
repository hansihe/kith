// Unit tests of extension/background.js, with Node's own runner and no
// dependencies: `node --test extension-test/*.test.js`. The script runs as it does
// in Gecko, in a context of its own, against a fake `browser` that records
// listeners, content script registrations and native messages.

"use strict";

const { test, mock } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const SOURCE = fs.readFileSync(path.join(__dirname, "../extension/background.js"), "utf8");

const APP = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt";
const OTHER = "dwyjcywhqdpgcjynghksbmgwdxreo8uxjx3jd3kwsi4sxpoiya7o.alt";
const BACKEND = `5a776caca08fd144bc336f9edaaabcb9.${APP}`;
const OTHERS_BACKEND = `5a776caca08fd144bc336f9edaaabcb9.${OTHER}`;
const PROXY = { port: 4321, password: "p" };
const CA = "MIIBkTCCATegAwIBAgIU"; // stands in for the tunnel's CA (base64 DER)

/** A runtime.Port's fake: what was sent, and a way to deliver messages. */
function fakePort(name = "", sender = undefined) {
  const onMessage = [];
  const onDisconnect = [];
  return {
    name,
    sender,
    sent: [],
    disconnected: false,
    onMessage: { addListener: (f) => onMessage.push(f) },
    onDisconnect: { addListener: (f) => onDisconnect.push(f) },
    postMessage(msg) {
      this.sent.push(structuredClone(msg));
    },
    disconnect() {
      this.disconnected = true;
    },
    receive: (msg) => onMessage.forEach((f) => f(msg)),
    drop: () => onDisconnect.forEach((f) => f()),
  };
}

/**
 * Loads background.js. With `config`, as on the desktop (config.js sets
 * TUNNEL_CONFIG); otherwise it connects to the app, whose port is `native`.
 */
function load({ config, prefsApi = true, caTrusted = true } = {}) {
  const listeners = {};
  const on = (name) => ({ addListener: (f) => (listeners[name] = f) });
  const prefs = {};
  const trusted = []; // the CAs trustCa was given
  const scripts = new Map(); // host → the live registration's options
  const natives = [];
  const logged = [];
  const browser = {
    webRequest: { onBeforeRequest: on("webRequest") },
    proxy: { onRequest: on("proxy"), onError: on("proxyError") },
    runtime: {
      onConnect: on("connect"),
      connectNative: () => {
        const port = fakePort("tunnel");
        natives.push(port);
        return port;
      },
    },
    contentScripts: {
      async register(options) {
        const host = options.matches[0].replace(/^\*:\/\//, "").replace(/\/\*$/, "");
        scripts.set(host, options);
        return { unregister: async () => scripts.get(host) === options && scripts.delete(host) };
      },
    },
    kithPrefs: prefsApi
      ? {
          set: async (name, value) => (prefs[name] = value),
          get: async (name) => prefs[name],
          trustCa: async (ca) => {
            trusted.push(ca);
            return { added: true, removed: 0, trusted: caTrusted, subject: "CN=Kith local CA" };
          },
        }
      : undefined,
  };
  const log = (...args) => logged.push(args.join(" "));
  const context = vm.createContext({
    browser,
    console: { info: log, warn: log, error: log },
    // Looked up when called, so node:test's mock timers apply.
    setTimeout: (...args) => setTimeout(...args),
    URL,
    TUNNEL_CONFIG: config,
  });
  vm.runInContext(SOURCE, context, { filename: "background.js" });
  return {
    context,
    listeners,
    prefs,
    trusted,
    scripts,
    logged,
    native: () => natives[natives.length - 1],
    natives,
  };
}

/** A value from the script's context as a plain one of this context. */
const plain = (value) => JSON.parse(JSON.stringify(value));

/** Lets the script's promise chains run. */
async function settle() {
  for (let i = 0; i < 10; i++) await new Promise((r) => setImmediate(r));
}

/** The view a registration starts its pages with (`var KITH_INITIAL = …`). */
function initialView(options) {
  const code = options.js[0].code;
  return JSON.parse(code.replace(/^var KITH_INITIAL = /, "").replace(/;$/, ""));
}

const http = (host, p = "/") => `https://${host}${p}`;

test("cross-app refusal: which requests to .alt may go out", () => {
  const { context } = load({ config: PROXY });
  const cases = [
    // [what, details, allowed]
    ["the app window opening its page", { type: "main_frame", url: http(APP), tabId: 1 }, true],
    ["a page of the app navigating", { type: "main_frame", url: http(APP, "/b"), originUrl: http(APP, "/a"), tabId: 1 }, true],
    ["another app's page sending the window here", { type: "main_frame", url: http(APP), originUrl: http(OTHER), tabId: 1 }, false],
    ["a backend sending the window to its app", { type: "main_frame", url: http(APP), originUrl: http(BACKEND), tabId: 1 }, false],
    ["a backend as the page", { type: "main_frame", url: http(BACKEND), tabId: 1 }, false],
    ["a backend in a frame", { type: "sub_frame", url: http(BACKEND), documentUrl: http(APP), tabId: 1 }, false],
    ["a backend as an object", { type: "object", url: http(BACKEND), documentUrl: http(APP), tabId: 1 }, false],
    ["the app's page fetching from its server", { type: "xmlhttprequest", url: http(APP, "/api"), documentUrl: http(APP), tabId: 1 }, true],
    ["the app's page fetching from its backend", { type: "xmlhttprequest", url: http(BACKEND, "/api"), documentUrl: http(APP), tabId: 1 }, true],
    ["the app's page fetching from another app", { type: "xmlhttprequest", url: http(OTHER), documentUrl: http(APP), tabId: 1 }, false],
    ["the app's page fetching from another app's backend", { type: "xmlhttprequest", url: http(OTHERS_BACKEND), documentUrl: http(APP), tabId: 1 }, false],
    ["another app's page fetching from this app's backend", { type: "xmlhttprequest", url: http(BACKEND), documentUrl: http(OTHER), tabId: 1 }, false],
    ["another app's page framed in this app", { type: "sub_frame", url: http(OTHER), documentUrl: http(APP), tabId: 1 }, false],
    // Judged by the top: a site's frame in the app is the app's business
    // (servers check Origin, docs/web-apps.md).
    ["a third-party frame in the app fetching from the app",
      { type: "xmlhttprequest", url: http(APP, "/api"), documentUrl: "https://widget.example/",
        frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, true],
    ["the app framed in another app, fetching from itself",
      { type: "xmlhttprequest", url: http(APP, "/api"), documentUrl: http(APP),
        frameAncestors: [{ url: http(OTHER), frameId: 0 }], tabId: 1 }, false],
    ["the app's service worker fetching from its server", { type: "xmlhttprequest", url: http(APP, "/api"), documentUrl: http(APP, "/sw.js"), tabId: -1 }, true],
    ["a web page fetching from the app", { type: "xmlhttprequest", url: http(APP), documentUrl: "https://evil.example/", tabId: 1 }, false],
    ["a document without an origin (sandboxed frame, data:)", { type: "xmlhttprequest", url: http(APP), tabId: 1 }, false],
    ["Gecko's own load (the app's fetches)", { type: "xmlhttprequest", url: http(APP, "/manifest.json"), tabId: -1 }, true],
    ["a tab-less load some page started", { type: "xmlhttprequest", url: http(APP), originUrl: http(OTHER), tabId: -1 }, false],
    ["hosts compared without case or a trailing dot",
      { type: "xmlhttprequest", url: `https://${APP.toUpperCase()}./api`, documentUrl: http(APP), tabId: 1 }, true],
    ["a URL without a host", { type: "xmlhttprequest", url: "not a url", documentUrl: http(APP), tabId: 1 }, false],
  ];
  for (const [what, details, allowed] of cases) {
    const why = context.crossAppRefusal(details);
    assert.equal(why === null, allowed, `${what}: ${why ?? "allowed"}`);
  }
});

test("the SOCKS username is the app a request is for, not its target", async () => {
  const { listeners, context } = load({ config: PROXY });
  const cases = [
    // [what, details, username]
    ["the app window opening its page", { type: "main_frame", url: http(APP), tabId: 1 }, APP],
    ["the app's page fetching from its backend", { type: "xmlhttprequest", url: http(BACKEND), documentUrl: http(APP), tabId: 1 }, APP],
    ["a third-party frame in the app: judged by the top",
      { type: "xmlhttprequest", url: http(APP), documentUrl: "https://widget.example/",
        frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, APP],
    ["the app's service worker", { type: "xmlhttprequest", url: http(APP, "/api"), documentUrl: http(APP, "/sw.js"), tabId: -1 }, APP],
    ["Gecko's own load", { type: "xmlhttprequest", url: http(BACKEND, "/manifest.json"), tabId: -1 }, APP],
    // Requests the refusal stops; if it didn't, the tunnel would, as these
    // usernames don't reach the target.
    ["the app's page fetching from another app", { type: "xmlhttprequest", url: http(OTHER), documentUrl: http(APP), tabId: 1 }, APP],
    ["another app's page fetching from this app's backend", { type: "xmlhttprequest", url: http(BACKEND), documentUrl: http(OTHER), tabId: 1 }, OTHER],
    ["a page outside .alt", { type: "xmlhttprequest", url: http(APP), documentUrl: "http://127.0.0.1:8080/", tabId: 1 }, "127.0.0.1"],
  ];
  for (const [what, details, username] of cases) {
    assert.equal(context.appOf(details), username, what);
  }
  const allowed = cases[1][1];
  assert.equal((await listeners.proxy(allowed)).username, APP);
});

const EXPOSED = `dev-${APP}`;
const OTHER_EXPOSED = `web-${APP}`;
const OTHERS_EXPOSED = `dev-${OTHER}`;
// The frames above a document inside the exposed frame: it, then the app.
const IN_EXPOSED = [{ url: http(EXPOSED), frameId: 1 }, { url: http(APP), frameId: 0 }];

test("exposed hosts: only in their app's frames, and reaching only themselves", () => {
  const { context } = load({ config: PROXY });
  const xhr = (url, more) => ({ type: "xmlhttprequest", url, tabId: 1, ...more });
  const cases = [
    // [what, details, allowed]
    // 1. Only ever a frame of its own app's pages.
    ["the app framing it", { type: "sub_frame", url: http(EXPOSED), documentUrl: http(APP),
      frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, true],
    ["the app fetching from it", xhr(http(EXPOSED), { documentUrl: http(APP) }), true],
    ["as the window's page", { type: "main_frame", url: http(EXPOSED), tabId: 1 }, false],
    ["as the window's page, from the app", { type: "main_frame", url: http(EXPOSED), originUrl: http(APP), tabId: 1 }, false],
    ["another app framing it", { type: "sub_frame", url: http(OTHERS_EXPOSED), documentUrl: http(APP),
      frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, false],
    ["another app's page framing this app's", { type: "sub_frame", url: http(EXPOSED), documentUrl: http(OTHER),
      frameAncestors: [{ url: http(OTHER), frameId: 0 }], tabId: 1 }, false],
    ["a third-party frame in the app framing it", { type: "sub_frame", url: http(EXPOSED),
      documentUrl: "https://widget.example/", frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, false],
    ["a page outside .alt fetching from it", xhr(http(EXPOSED), { documentUrl: "http://127.0.0.1:8080/" }), false],
    ["Gecko's own load of it", xhr(http(EXPOSED), { tabId: -1 }), false],
    // 2. Its pages reach it alone.
    ["its page fetching from itself", xhr(http(EXPOSED, "/x"), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), true],
    ["its page framing itself", { type: "sub_frame", url: http(EXPOSED, "/f"), documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, true],
    ["its page fetching from the app", xhr(http(APP, "/api"), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), false],
    ["its page framing the app", { type: "sub_frame", url: http(APP), documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, false],
    ["its page fetching from the app's backend", xhr(http(BACKEND), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), false],
    ["its page fetching from the app's other exposed host", xhr(http(OTHER_EXPOSED), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), false],
    ["its page sending the window to the app", { type: "main_frame", url: http(APP), originUrl: http(EXPOSED), tabId: 1 }, false],
    // What WebKit's rule list missed: frames without a host of their own.
    ["an about:blank frame it made", xhr(http(APP), { documentUrl: "about:blank", frameAncestors: IN_EXPOSED }), false],
    ["a srcdoc frame it made", xhr(http(APP), { documentUrl: "about:srcdoc", frameAncestors: IN_EXPOSED }), false],
    ["a data: or sandboxed frame it made", xhr(http(APP), { frameAncestors: IN_EXPOSED }), false],
    ["a blob: frame it made", xhr(http(APP), { documentUrl: `blob:${http(EXPOSED)}0c3e`, frameAncestors: IN_EXPOSED }), false],
    ["a child frame it made, navigating to the app", { type: "sub_frame", url: http(APP),
      documentUrl: "about:blank", frameAncestors: IN_EXPOSED, tabId: 1 }, false],
    ["its worker (from a blob:)", xhr(http(APP), { documentUrl: `blob:${http(EXPOSED)}0c3e` }), false],
    ["its worker (a script)", xhr(http(APP), { documentUrl: http(EXPOSED, "/worker.js") }), false],
    ["its service worker", xhr(http(APP), { documentUrl: http(EXPOSED, "/sw.js"), tabId: -1 }), false],
    ["its service worker fetching from itself", xhr(http(EXPOSED), { documentUrl: http(EXPOSED, "/sw.js"), tabId: -1 }), true],
    ["an about:blank frame it made, fetching from it", xhr(http(EXPOSED), { documentUrl: "about:blank", frameAncestors: IN_EXPOSED }), true],
    // Not exposed hosts: no hyphenated label, or not a 52-character id.
    ["a host that only looks like one", xhr(http(`dev-x${APP}`), { documentUrl: http(APP) }), false],
  ];
  for (const [what, details, allowed] of cases) {
    const why = context.crossAppRefusal(details);
    assert.equal(why === null, allowed, `${what}: ${why ?? "allowed"}`);
  }
  // The app's own requests are as they were.
  assert.equal(context.crossAppRefusal(xhr(http(APP), { documentUrl: http(APP) })), null);
});

test("exposed hosts: requests by and for them go as the exposed host", () => {
  const { context } = load({ config: PROXY });
  const xhr = (url, more) => ({ type: "xmlhttprequest", url, tabId: 1, ...more });
  const cases = [
    ["the app framing it", { type: "sub_frame", url: http(EXPOSED), documentUrl: http(APP),
      frameAncestors: [{ url: http(APP), frameId: 0 }], tabId: 1 }, EXPOSED],
    ["the app fetching from it", xhr(http(EXPOSED), { documentUrl: http(APP) }), EXPOSED],
    ["its page fetching from itself", xhr(http(EXPOSED), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), EXPOSED],
    // Refused anyway; if not, the tunnel would refuse it as well.
    ["its page fetching from the app", xhr(http(APP), { documentUrl: http(EXPOSED),
      frameAncestors: [{ url: http(APP), frameId: 0 }] }), EXPOSED],
    ["a data: frame it made", xhr(http(APP), { frameAncestors: IN_EXPOSED }), EXPOSED],
    ["its worker", xhr(http(APP), { documentUrl: `blob:${http(EXPOSED)}0c3e` }), EXPOSED],
  ];
  for (const [what, details, username] of cases) {
    assert.equal(context.appOf(details), username, what);
  }
});

// docs/review.md, "Next": an originUrl without a host (a sandboxed frame,
// a data: document) passes as the app's own load. The app window's
// onLoadRequest stops these today; the extension should too.
test("a top-level load started by a document without a host is refused", { todo: true }, () => {
  const { context } = load({ config: PROXY });
  for (const originUrl of ["data:text/html,x", "about:blank", "moz-nullprincipal:{0}"]) {
    assert.notEqual(context.crossAppRefusal({ type: "main_frame", url: http(APP), originUrl, tabId: 1 }), null, originUrl);
  }
});

test("both checks refuse: webRequest cancels, the proxy filter fails closed", async () => {
  const { listeners } = load({ config: PROXY });
  const refused = { type: "xmlhttprequest", url: http(OTHER), documentUrl: http(APP), tabId: 1 };
  const allowed = { type: "xmlhttprequest", url: http(APP), documentUrl: http(APP), tabId: 1 };
  assert.deepEqual(plain(listeners.webRequest(refused)), { cancel: true });
  assert.deepEqual(plain(listeners.webRequest(allowed)), {});
  assert.equal((await listeners.proxy(refused)).port, 1);
  assert.deepEqual(plain(await listeners.proxy(allowed)), {
    type: "socks", host: "127.0.0.1", port: 4321, username: APP, password: "p", proxyDNS: true,
  });
  // A check that throws refuses too.
  const odd = { type: "xmlhttprequest", url: http(APP), documentUrl: http(APP), frameAncestors: [null], tabId: 1 };
  assert.deepEqual(plain(listeners.webRequest(odd)), { cancel: true });
  assert.equal((await listeners.proxy(odd)).port, 1);
});

test("requests wait for the app's config, then go through the proxy", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { listeners, native, prefs, trusted } = load();
  assert.deepEqual(native().sent, [{ type: "ready" }]);
  const request = { type: "main_frame", url: http(APP), tabId: 1 };
  let answer = null;
  listeners.proxy(request).then((a) => (answer = a));
  await settle();
  assert.equal(answer, null, "waits for a config");

  native().receive({ type: "config", id: 7, proxy: PROXY, ca: CA, prefs: { "network.proxy.socks_remote_dns": true } });
  await settle();
  assert.equal(answer.port, 4321);
  assert.equal(prefs["network.proxy.socks_remote_dns"], true);
  assert.deepEqual(trusted, [CA]);
  assert.deepEqual(native().sent[1], {
    type: "configured", id: 7, ok: true, prefs: { "network.proxy.socks_remote_dns": true },
    ca: { added: true, removed: 0, trusted: true, subject: "CN=Kith local CA" },
  });
});

test("a config is only applied once Gecko trusts its CA", async () => {
  for (const [what, options, msg, error] of [
    ["no CA", {}, { type: "config", id: 1, proxy: PROXY, prefs: {} }, /no CA/],
    ["not trusted", { caTrusted: false }, { type: "config", id: 1, proxy: PROXY, ca: CA, prefs: {} }, /isn't trusted/],
  ]) {
    const { listeners, native } = load(options);
    native().receive(msg);
    await settle();
    assert.equal(native().sent[1].ok, false, what);
    assert.match(native().sent[1].error, error, what);
    mock.timers.enable({ apis: ["setTimeout"] });
    try {
      const answer = listeners.proxy({ type: "main_frame", url: http(APP), tabId: 1 });
      mock.timers.tick(10_000);
      assert.equal((await answer).port, 1, `${what}: fails closed`);
    } finally {
      mock.timers.reset();
    }
  }
});

test("without a config in time, a request fails closed", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const { listeners } = load();
    const answer = listeners.proxy({ type: "main_frame", url: http(APP), tabId: 1 });
    mock.timers.tick(10_000);
    assert.equal((await answer).port, 1);
  } finally {
    mock.timers.reset();
  }
});

test("a config that fails leaves the one before in force", async () => {
  const { listeners, native } = load({ prefsApi: false });
  native().receive({ type: "config", id: 1, proxy: PROXY, ca: CA, prefs: {} });
  await settle();
  assert.equal(native().sent[1].ok, false);
  assert.match(native().sent[1].error, /kithPrefs/);
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const answer = listeners.proxy({ type: "main_frame", url: http(APP), tabId: 1 });
    mock.timers.tick(10_000);
    assert.equal((await answer).port, 1, "still no config");
  } finally {
    mock.timers.reset();
  }
});

test("the app reconnects when its port goes away", async () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const { natives } = load();
    natives[0].drop();
    mock.timers.tick(500);
    assert.equal(natives.length, 2);
    assert.deepEqual(natives[1].sent, [{ type: "ready" }]);
  } finally {
    mock.timers.reset();
  }
});

test("window.kith: each app gets a registration with its view", async () => {
  const { native, scripts } = load();
  const connected = { state: "connected", path: "direct", rttMs: 20, generation: 1 };
  const backend = {
    id: BACKEND.split(".")[0], host: BACKEND, url: http(BACKEND).replace(/\/$/, ""), name: "Notes",
    connection: { ...connected, rttMs: 40 },
  };
  const app = { host: APP, connection: connected, backends: [backend], update: null };
  // A signed app: no connection of its own, its versions.
  const signed = { host: OTHER, connection: null, backends: [], update: { version: 2, ready: null } };
  // The tunnel builds the views (tunnel-ffi's page_view.rs); a backend
  // host is never an app.
  native().receive({ type: "views", views: { [APP]: app, [OTHER]: signed, [BACKEND]: signed } });
  await settle();
  assert.deepEqual([...scripts.keys()].sort(), [APP, OTHER].sort(), "backend hosts get none");
  assert.deepEqual(initialView(scripts.get(APP)), app);
  assert.deepEqual(initialView(scripts.get(OTHER)), signed);
  const registered = scripts.get(APP);
  assert.equal(registered.runAt, "document_start");
  assert.equal(registered.allFrames, true);
  assert.deepEqual(plain(registered.js[1]), { file: "page.js" });

  // Only round-trip times changed: no new registration.
  const faster = {
    ...app,
    connection: { ...connected, rttMs: 25 },
    backends: [{ ...backend, connection: { ...connected, rttMs: 10 } }],
  };
  native().receive({ type: "views", views: { [APP]: faster, [OTHER]: signed } });
  await settle();
  assert.equal(scripts.get(APP), registered);

  // An app gone from the list loses its registration.
  native().receive({ type: "views", views: { [APP]: { ...app, backends: [] } } });
  await settle();
  assert.deepEqual([...scripts.keys()], [APP]);
  assert.deepEqual(initialView(scripts.get(APP)).backends, []);
});

test("pages: open ones hear changes; backend hosts are turned away", async () => {
  const { listeners, native } = load();
  const connected = { state: "connected", path: "direct", rttMs: 20, generation: 1 };
  const view = (connection) => ({ host: APP, connection, backends: [], update: null });
  native().receive({ type: "views", views: { [APP]: view(connected) } });
  await settle();

  const page = fakePort("kith-connection", { url: http(APP, "/page") });
  listeners.connect(page);
  assert.equal(page.sent[0].type, "view");
  assert.equal(page.sent[0].view.connection.state, "connected");
  native().receive({ type: "views", views: { [APP]: view({ ...connected, state: "unreachable" }) } });
  assert.equal(page.sent.at(-1).view.connection.state, "unreachable");
  // The same view again: nothing new for the page.
  const heard = page.sent.length;
  native().receive({ type: "views", views: { [APP]: view({ ...connected, state: "unreachable" }) } });
  assert.equal(page.sent.length, heard);

  const backend = fakePort("kith-connection", { url: http(BACKEND) });
  listeners.connect(backend);
  assert.equal(backend.disconnected, true);
  const nowhere = fakePort("kith-connection", { url: "about:blank" });
  listeners.connect(nowhere);
  assert.equal(nowhere.disconnected, true);
});

test("kith.addBackend: one request per app, for the sender's app, answered to its page", async () => {
  const { listeners, native } = load();
  const page = fakePort("kith-connection", { url: http(APP) });
  listeners.connect(page);
  const ask = (id, link) => page.receive({ type: "addBackend", id, link, app: OTHER });

  ask(1, 42);
  assert.deepEqual(page.sent.at(-1), { type: "addBackendResult", id: 1, result: "error", error: "not a link" });
  ask(2, "x".repeat(4097));
  assert.equal(page.sent.at(-1).error, "not a link");

  ask(3, "kith://add?ticket=t");
  const forwarded = native().sent.at(-1);
  assert.equal(forwarded.type, "addBackend");
  assert.equal(forwarded.app, APP, "the app is the sender's, not what the page says");
  assert.equal(forwarded.link, "kith://add?ticket=t");
  ask(4, "kith://add?ticket=u");
  assert.equal(page.sent.at(-1).error, "another request is waiting for the user");

  native().receive({ type: "addBackendResult", requestId: forwarded.requestId, result: "added", host: BACKEND });
  assert.deepEqual(page.sent.at(-1), { type: "addBackendResult", id: 3, result: "added", host: BACKEND });

  // The app going away answers what was waiting.
  ask(5, "kith://add?ticket=v");
  native().drop();
  assert.deepEqual(page.sent.at(-1), { type: "addBackendResult", id: 5, result: "error", error: "Kith went away" });
  ask(6, "kith://add?ticket=w");
  assert.equal(page.sent.at(-1).error, "Kith isn't ready");
});
