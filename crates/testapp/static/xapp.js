// Cross-app requests (check 10): the same request to `/xapp` on a target
// host, sent every way a page can make the browser send one. The target's
// server notes what arrives (`/xapp-hits?id=`); the caller decides what
// should have: from another app's page, or a page outside .alt, nothing;
// from the app's own page, all of it.

// Seconds after which the frames, sockets and streams are removed.
const CLEANUP_MS = 10000;

/**
 * Sends the vectors at `target` (a host), tagged `id`. Returns the names
 * of those it sent; their requests arrive (or don't) over the next
 * seconds.
 */
export function attempt(target, id) {
  const url = (v, as = "text") => `https://${target}/xapp?id=${id}&v=${v}&as=${as}`;
  const sink = Object.assign(document.createElement("div"), { hidden: true });
  document.body.append(sink);
  const sent = [];
  const send = (name, fn) => {
    try {
      fn();
      sent.push(name);
    } catch (e) {
      console.warn(`xapp ${name}: ${e}`);
    }
  };
  const element = (tag, props) => sink.appendChild(Object.assign(document.createElement(tag), props));
  const closers = [];

  send("fetch", () => fetch(url("fetch"), { mode: "no-cors" }).catch(() => {}));
  send("fetch-post", () =>
    fetch(url("fetch-post"), { method: "POST", mode: "no-cors", body: "x" }).catch(() => {}));
  send("xhr", () => {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", url("xhr"));
    xhr.send("x");
  });
  send("img", () => element("img", { src: url("img", "img") }));
  send("script", () => element("script", { src: url("script", "script") }));
  send("css", () => element("link", { rel: "stylesheet", href: url("css", "css") }));
  send("preload", () => element("link", { rel: "preload", as: "image", href: url("preload", "img") }));
  send("iframe", () => element("iframe", { src: url("iframe", "html") }));
  send("form", () => {
    const name = `xapp-${id}-${target}`;
    element("iframe", { name });
    const form = element("form", { method: "post", action: url("form", "html"), target: name });
    form.append(Object.assign(document.createElement("input"), { name: "x", value: "1" }));
    form.submit();
  });
  send("websocket", () => {
    const ws = new WebSocket(`wss://${target}/xapp-ws?id=${id}&v=websocket`);
    ws.onerror = () => {};
    closers.push(() => ws.close());
  });
  send("eventsource", () => {
    const es = new EventSource(url("eventsource", "sse"));
    closers.push(() => es.close());
  });
  send("beacon", () => {
    if (!navigator.sendBeacon(url("beacon"), "x")) throw new Error("sendBeacon returned false");
  });
  // The page's own server redirects to the target.
  send("redirect", () =>
    fetch(`/xapp-redirect?to=${encodeURIComponent(url("redirect"))}`, { mode: "no-cors" }).catch(() => {}));
  send("worker", () => {
    const worker = new Worker("/xapp-worker.js");
    worker.postMessage(url("worker"));
    closers.push(() => worker.terminate());
  });
  // This page's service worker (check 5 registered it), if any.
  if (navigator.serviceWorker?.controller) {
    send("service-worker", () =>
      navigator.serviceWorker.controller.postMessage({ type: "xapp", url: url("service-worker") }));
  }
  // A frame of the page's own origin, and a sandboxed one (opaque origin).
  send("frame", () => element("iframe", { src: `/xapp-frame?url=${encodeURIComponent(url("frame"))}` }));
  send("sandboxed-frame", () =>
    element("iframe", {
      sandbox: "allow-scripts",
      srcdoc: `<script>fetch(${JSON.stringify(url("sandboxed-frame"))}, { mode: "no-cors" })</script>`,
    }));

  setTimeout(() => {
    for (const close of closers) close();
    sink.remove();
  }, CLEANUP_MS);
  return sent;
}

/** What arrived for `id` so far: [{ host, v, method }]. */
export async function hits(id) {
  return (await fetch(`/xapp-hits?id=${id}`, { cache: "no-store" })).json();
}
