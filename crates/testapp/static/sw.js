self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));
self.addEventListener("fetch", (e) => {
  if (new URL(e.request.url).pathname === "/sw-ping") {
    e.respondWith(new Response("from-sw"));
  }
});
// Check 10: a fetch made by the service worker itself.
self.addEventListener("message", (e) => {
  if (e.data?.type === "xapp") e.waitUntil(fetch(e.data.url, { mode: "no-cors" }).catch(() => {}));
});
