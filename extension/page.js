"use strict";

// Content script for an app's pages: window.kith, the connections to its
// own server and its backends (the contract is web/kith.d.ts). Registered
// per app origin by background.js, after a snippet that sets KITH_INITIAL to
// the app's view when the registration was made; live updates come over a
// port.
//
// The objects live in the page's compartment (made with the page's own
// constructors, accessors exported with exportFunction), so page scripts
// use them like any other: addEventListener works, `instanceof
// EventTarget` holds, and no <script> is injected, so the page's CSP
// doesn't matter.

(() => {
  /* global KITH_INITIAL, exportFunction */
  const initial = typeof KITH_INITIAL === "object" ? KITH_INITIAL : null;
  if (!initial || location.hostname !== initial.host) return;
  // Once per page: while background.js replaces a registration, a page can
  // get both (the first is kept up to date the same way).
  if (globalThis.kithInstalled) return;
  globalThis.kithInstalled = true;
  // Top-level pages, and frames of the same app under one.
  if (window !== window.top) {
    try {
      if (window.top.location.hostname !== location.hostname) return;
    } catch {
      return;
    }
  }

  const page = window.wrappedJSObject;
  let view = initial;

  /** A KithConnection whose values come from get(); returns [object, update]. */
  function makeConnection(get) {
    const connection = new page.EventTarget();
    const getters = {
      state: () => get().state,
      path: () => get().path ?? null,
      rttMs: () => get().rttMs ?? null,
      generation: () => get().generation,
    };
    for (const [name, getter] of Object.entries(getters)) {
      Reflect.defineProperty(connection, name, { get: exportFunction(getter, window), enumerable: true });
    }
    return connection;
  }

  const sameState = (a, b) => a.state === b.state && a.path === b.path && a.generation === b.generation;

  const kith = new page.EventTarget();

  // The app's own server. Whether the page was last told `offline` (or
  // loaded while the server was down): `online` follows once it is
  // connected again. "idle" is neither up nor down, so it changes nothing
  // here.
  const down = (state) => state === "unreachable" || state === "not-paired";
  let offline = view.connection ? down(view.connection.state) : false;
  const connection = view.connection ? makeConnection(() => view.connection) : null;
  if (connection) Reflect.defineProperty(kith, "connection", { value: connection, enumerable: true });

  // Backends, by id. Their objects stay the same while they are on the list.
  const backends = new Map();
  let backendList = null;

  function backendObject(id) {
    const entry = { data: null, object: new page.Object() };
    const values = {
      id: () => entry.data.id,
      url: () => entry.data.url,
      name: () => entry.data.name ?? null,
    };
    for (const [name, getter] of Object.entries(values)) {
      Reflect.defineProperty(entry.object, name, { get: exportFunction(getter, window), enumerable: true });
    }
    entry.connection = makeConnection(() => entry.data.connection);
    Reflect.defineProperty(entry.object, "connection", { value: entry.connection, enumerable: true });
    backends.set(id, entry);
    return entry;
  }

  /** Applies view.backends; returns whether the list (ids, order, names) changed. */
  function updateBackends(list) {
    const before = backendList ? [...backends.values()].map((e) => `${e.data.id} ${e.data.name}`) : null;
    const seen = new Set();
    const changed = [];
    const ordered = [];
    for (const data of list) {
      seen.add(data.id);
      const entry = backends.get(data.id) ?? backendObject(data.id);
      if (entry.data && !sameState(entry.data.connection, data.connection)) changed.push(entry);
      entry.data = data;
      ordered.push(entry);
    }
    for (const id of [...backends.keys()]) if (!seen.has(id)) backends.delete(id);
    // Keep the map in list order.
    for (const entry of ordered) {
      backends.delete(entry.data.id);
      backends.set(entry.data.id, entry);
    }
    const after = ordered.map((e) => `${e.data.id} ${e.data.name}`);
    const listChanged = !before || before.join("\n") !== after.join("\n");
    if (listChanged) {
      backendList = page.Object.freeze(page.Array.of(...ordered.map((e) => e.object)));
    }
    for (const entry of changed) entry.connection.dispatchEvent(new page.Event("change"));
    return listChanged && before !== null;
  }

  updateBackends(view.backends ?? []);
  Reflect.defineProperty(kith, "backends", {
    get: exportFunction(() => backendList, window),
    enumerable: true,
  });

  // A signed app's versions: the one served, and one waiting for the next
  // page load (undefined for other apps, and until Kith has said). Fires
  // `updateready` on kith when a new one is waiting.
  const versions = new page.Object();
  const values = {
    version: () => view.update?.version ?? null,
    ready: () => view.update?.ready ?? null,
  };
  for (const [name, getter] of Object.entries(values)) {
    Reflect.defineProperty(versions, name, { get: exportFunction(getter, window), enumerable: true });
  }
  Reflect.defineProperty(kith, "update", {
    get: exportFunction(() => (view.update ? versions : undefined), window),
    enumerable: true,
  });

  function update(next) {
    const before = view;
    view = next;
    if (connection && before.connection && next.connection && !sameState(before.connection, next.connection)) {
      connection.dispatchEvent(new page.Event("change"));
      if (!offline && down(next.connection.state)) {
        offline = true;
        window.dispatchEvent(new page.Event("offline"));
      } else if (offline && next.connection.state === "connected") {
        offline = false;
        window.dispatchEvent(new page.Event("online"));
      }
    }
    if (updateBackends(next.backends ?? [])) kith.dispatchEvent(new page.Event("backendschange"));
    const ready = next.update?.ready ?? null;
    if (ready !== null && ready !== (before.update?.ready ?? null)) {
      kith.dispatchEvent(new page.Event("updateready"));
    }
  }

  // kith.addBackend(link): Kith asks the user; resolves with the backend
  // (once it is on kith.backends) or null if they said no.
  let nextRequest = 1;
  const requests = new Map();

  function answered(msg) {
    const request = requests.get(msg.id);
    if (!request) return;
    requests.delete(msg.id);
    if (msg.result === "added") {
      const id = msg.host?.split(".")[0];
      request.resolve(backends.get(id)?.object ?? null);
    } else if (msg.result === "cancelled") {
      request.resolve(null);
    } else {
      request.reject(new page.Error(`kith.addBackend: ${msg.error ?? "failed"}`));
    }
  }

  function addBackend(link) {
    return new page.Promise(
      exportFunction((resolve, reject) => {
        if (typeof link !== "string") {
          reject(new page.TypeError("kith.addBackend: link must be a string"));
          return;
        }
        if (!port) connect();
        const id = nextRequest++;
        requests.set(id, { resolve, reject });
        port.postMessage({ type: "addBackend", id, link });
      }, window),
    );
  }
  Reflect.defineProperty(kith, "addBackend", {
    value: exportFunction(addBackend, window),
    enumerable: true,
  });

  Reflect.defineProperty(page, "kith", { value: kith, enumerable: true, configurable: true });

  // The port closes when the page goes into the back-forward cache; the
  // view it gets on reconnecting brings it up to date. Requests waiting on
  // a closed port are failed: the answer would go to the old one.
  let port = null;
  function connect() {
    const own = browser.runtime.connect({ name: "kith-connection" });
    port = own;
    own.onMessage.addListener((msg) => {
      if (msg?.type === "view") update({ ...msg.view, host: initial.host });
      else if (msg?.type === "addBackendResult") answered(msg);
    });
    own.onDisconnect.addListener(() => {
      if (port === own) port = null;
      for (const id of [...requests.keys()]) answered({ id, result: "error", error: "page was suspended" });
    });
  }
  connect();
  window.addEventListener("pageshow", (e) => e.persisted && !port && connect());
})();
