"use strict";

// Content script for an app's pages: window.kith, its server connection's
// state (the contract is web/kith.d.ts). Registered per host by
// background.js, after a snippet that sets KITH_INITIAL to that host's
// state when the registration was made; live updates come over a port.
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
  let current = initial;
  // Whether the page was last told `offline` (or loaded while the server
  // was down): `online` follows once it is connected again. "idle" is
  // neither up nor down, so it changes nothing here.
  const down = (state) => state === "unreachable" || state === "not-paired";
  let offline = down(current.state);

  const connection = new page.EventTarget();
  const getters = {
    state: () => current.state,
    path: () => current.path ?? null,
    rttMs: () => current.rttMs ?? null,
    generation: () => current.generation,
  };
  for (const [name, get] of Object.entries(getters)) {
    Reflect.defineProperty(connection, name, { get: exportFunction(get, window), enumerable: true });
  }
  const kith = new page.Object();
  Reflect.defineProperty(kith, "connection", { value: connection, enumerable: true });
  Reflect.defineProperty(page, "kith", { value: kith, enumerable: true, configurable: true });

  function update(next) {
    const before = current;
    current = next;
    if (before.state === next.state && before.path === next.path && before.generation === next.generation) {
      return;
    }
    connection.dispatchEvent(new page.Event("change"));
    if (!offline && down(next.state)) {
      offline = true;
      window.dispatchEvent(new page.Event("offline"));
    } else if (offline && next.state === "connected") {
      offline = false;
      window.dispatchEvent(new page.Event("online"));
    }
  }

  // The port closes when the page goes into the back-forward cache; the
  // state it gets on reconnecting brings it up to date.
  let port = null;
  function connect() {
    port = browser.runtime.connect({ name: "kith-connection" });
    port.onMessage.addListener((msg) => update({ ...msg, host: initial.host }));
    port.onDisconnect.addListener(() => (port = null));
  }
  connect();
  window.addEventListener("pageshow", (e) => e.persisted && !port && connect());
})();
