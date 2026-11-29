// window.kith for an app's pages on the Mac (the contract is
// web/kith.d.ts): Gecko's extension/page.js, as a WebKit user script.
//
// AppWindow.swift adds it at document start to the main frame and every
// frame, in the page's own world, as `(<this function>)(<the app's view>,
// "<the app's host>")`. Pages read kith.connection synchronously from the
// start, so the view comes with the script; the window adds the script
// again when the view changes, for the pages after.
//
// Pages already open get changes from the window through a hook on the
// top window (`__kithView`), which passes them on to the app's frames
// below. A page coming back from the back-forward cache missed those, and
// asks for the view. Asking is the `kith` script message handler, which
// answers only the app's own origin; kith.addBackend goes there too.
//
// The page's scripts can reach the hook, and break their own window.kith
// with it; nothing else. The handler is taken before any of them runs.

(initial, appHost) => {
  "use strict";
  if (location.protocol !== "https:" || location.hostname !== appHost) return;
  // Top-level pages, and frames of the same app under one.
  let top = window;
  if (window !== window.top) {
    try {
      if (window.top.location.hostname !== appHost) return;
      top = window.top;
    } catch {
      return;
    }
  }
  const handler = window.webkit?.messageHandlers?.kith;
  if (!handler) return;
  const post = handler.postMessage.bind(handler);

  let view = initial ?? { host: appHost, connection: null, backends: [], update: null };

  /** A KithConnection whose values come from get(). */
  function makeConnection(get) {
    const connection = new EventTarget();
    const getters = {
      state: () => get().state,
      path: () => get().path ?? null,
      rttMs: () => get().rttMs ?? null,
      generation: () => get().generation,
    };
    for (const [name, getter] of Object.entries(getters)) {
      Object.defineProperty(connection, name, { get: getter, enumerable: true });
    }
    return connection;
  }

  const sameState = (a, b) => a.state === b.state && a.path === b.path && a.generation === b.generation;

  const kith = new EventTarget();

  // The app's own server. Whether the page was last told `offline` (or
  // loaded while the server was down): `online` follows once it is
  // connected again. "idle" is neither up nor down.
  const down = (state) => state === "unreachable" || state === "not-paired";
  let offline = view.connection ? down(view.connection.state) : false;
  const connection = view.connection ? makeConnection(() => view.connection) : null;
  if (connection) Object.defineProperty(kith, "connection", { value: connection, enumerable: true });

  // Backends, by id. Their objects stay the same while they are on the list.
  const backends = new Map();
  let backendList = null;

  function backendObject(id) {
    const entry = { data: null, object: {} };
    const values = {
      id: () => entry.data.id,
      url: () => entry.data.url,
      name: () => entry.data.name ?? null,
    };
    for (const [name, getter] of Object.entries(values)) {
      Object.defineProperty(entry.object, name, { get: getter, enumerable: true });
    }
    entry.connection = makeConnection(() => entry.data.connection);
    Object.defineProperty(entry.object, "connection", { value: entry.connection, enumerable: true });
    backends.set(id, entry);
    return entry;
  }

  /** Applies a view's backends; returns whether the list (ids, order, names) changed. */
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
    if (listChanged) backendList = Object.freeze(ordered.map((e) => e.object));
    for (const entry of changed) entry.connection.dispatchEvent(new Event("change"));
    return listChanged && before !== null;
  }

  updateBackends(view.backends ?? []);
  Object.defineProperty(kith, "backends", { get: () => backendList, enumerable: true });

  // A signed app's versions (undefined for other apps). Fires
  // `updateready` on kith when a new one is waiting.
  const versions = {};
  Object.defineProperty(versions, "version", { get: () => view.update?.version ?? null, enumerable: true });
  Object.defineProperty(versions, "ready", { get: () => view.update?.ready ?? null, enumerable: true });
  Object.defineProperty(kith, "update", {
    get: () => (view.update ? versions : undefined),
    enumerable: true,
  });

  /** Backend ids that a kith.addBackend is waiting to see listed. */
  const awaited = new Map();

  function update(next) {
    if (!next) return;
    const before = view;
    view = next;
    if (connection && before.connection && next.connection && !sameState(before.connection, next.connection)) {
      connection.dispatchEvent(new Event("change"));
      if (!offline && down(next.connection.state)) {
        offline = true;
        window.dispatchEvent(new Event("offline"));
      } else if (offline && next.connection.state === "connected") {
        offline = false;
        window.dispatchEvent(new Event("online"));
      }
    }
    if (updateBackends(next.backends ?? [])) kith.dispatchEvent(new Event("backendschange"));
    const ready = next.update?.ready ?? null;
    if (ready !== null && ready !== (before.update?.ready ?? null)) {
      kith.dispatchEvent(new Event("updateready"));
    }
    for (const [id, resolve] of awaited) {
      if (backends.has(id)) resolve(backends.get(id).object);
    }
  }

  // kith.addBackend(link): the window asks the user; resolves with the
  // backend once it is on kith.backends, or null if they said no.
  function listed(id) {
    if (backends.has(id)) return Promise.resolve(backends.get(id).object);
    return new Promise((resolve) => {
      const done = (backend) => {
        awaited.delete(id);
        resolve(backend);
      };
      awaited.set(id, done);
      // The view with it comes with the answer, or just after.
      setTimeout(() => done(backends.get(id)?.object ?? null), 10000);
    });
  }

  async function addBackend(link) {
    if (typeof link !== "string") throw new TypeError("kith.addBackend: link must be a string");
    let answer;
    try {
      answer = await post({ type: "addBackend", link });
    } catch (e) {
      throw new Error(`kith.addBackend: ${e?.message ?? "failed"}`);
    }
    if (answer?.result === "added") {
      const backend = await listed(answer.host?.split(".")[0]);
      if (!backend) throw new Error("kith.addBackend: added, but not listed");
      return backend;
    }
    if (answer?.result === "cancelled") return null;
    throw new Error(`kith.addBackend: ${answer?.error ?? "failed"}`);
  }
  Object.defineProperty(kith, "addBackend", { value: addBackend, enumerable: true });

  Object.defineProperty(window, "kith", { value: kith, enumerable: true, configurable: true });

  // window.close() closes the page's window, whichever it is: WebKit lets
  // a script close only a window a script opened, and the app's windows
  // are all its own (AppProcess.swift). Frames can't, as in browsers.
  if (top === window) {
    Object.defineProperty(window, "close", {
      value: function close() {
        post({ type: "close" }).catch(() => {});
      },
      configurable: true,
      writable: true,
    });
  }

  // Changes, from the window to the top page, and from it to the frames.
  const frames = new Set();
  if (top === window) {
    Object.defineProperty(window, "__kithView", {
      value: (next) => {
        update(next);
        for (const frame of frames) {
          try {
            frame(next);
          } catch {
            frames.delete(frame);
          }
        }
      },
    });
    Object.defineProperty(window, "__kithFrame", {
      value: (frame, add) => (add ? frames.add(frame) : frames.delete(frame)),
    });
  } else {
    const follow = (add) => {
      try {
        top.__kithFrame?.(update, add);
      } catch {}
    };
    follow(true);
    window.addEventListener("pagehide", () => follow(false));
    window.addEventListener("pageshow", (e) => e.persisted && follow(true));
  }

  // Back from the back-forward cache: what changed meanwhile.
  window.addEventListener("pageshow", async (e) => {
    if (!e.persisted) return;
    try {
      update(JSON.parse(await post({ type: "view" })));
    } catch {}
  });
}
