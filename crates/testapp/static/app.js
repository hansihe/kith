// Runs the checks against whatever origin served this page and
// reports them to /results. Check 9 (non-.alt sites bypass the proxy) is a
// navigation, so the runner does it, not this page; so is 10c (requests to
// apps from a page outside .alt, /xapp-page).

import { attempt, hits } from "/xapp.js";

const params = new URLSearchParams(location.search);
const OTHER_HOST = params.get("other") ?? "otherapp.alt";
// Check 13: the other app's server as a backend of this app,
// <other id>.<this id>.alt (absent: check 13 is skipped).
const BACKEND_HOST = params.get("backend");
// Check 15: the label both servers expose this app as, so this app's
// server exposes <label>-<this host> and the other's <label>-<other host>
// (absent: check 15 is skipped).
const EXPOSED_LABEL = params.get("exposed");
const CHECK_TIMEOUT_MS = 15000;
// In a Kith window, which has window.kith: Android's (GeckoView) or the
// Mac's (WebKit). The desktop runs are Firefox, without.
const IN_KITH = /Android/.test(navigator.userAgent) || !/Firefox\//.test(navigator.userAgent);
// Gecko (Android, desktop Firefox) rather than WebKit (the Mac).
const IN_GECKO = /Firefox\//.test(navigator.userAgent);

const sandbox = document.getElementById("sandbox");

const ok = (detail = "") => ({ ok: true, detail });
const fail = (detail) => ({ ok: false, detail });

function randomBytes(n) {
  const out = new Uint8Array(n);
  // getRandomValues is capped at 64 KiB per call.
  for (let i = 0; i < n; i += 65536) {
    crypto.getRandomValues(out.subarray(i, Math.min(n, i + 65536)));
  }
  return out;
}

function randomToken() {
  return Array.from(randomBytes(8), (b) => b.toString(16).padStart(2, "0")).join("");
}

function fnv1a32(bytes) {
  let h = 0x811c9dc5;
  for (const b of bytes) h = Math.imul(h ^ b, 0x01000193) >>> 0;
  return h >>> 0;
}

function bytesEqual(a, b) {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

function withTimeout(promise, ms, what) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} timed out after ${ms}ms`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

function loadImage(src) {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.onload = () => resolve(img);
    img.onerror = () => reject(new Error(`failed to load ${src}`));
    img.src = src;
    sandbox.append(img);
  });
}

async function checkImage(src) {
  const img = await loadImage(src);
  return img.naturalWidth === 64 ? ok(src) : fail(`${src}: naturalWidth=${img.naturalWidth}`);
}

const checks = {
  // 1. Page and assets load.
  "1 page+assets": async () => {
    const css = getComputedStyle(document.documentElement).getPropertyValue("--css-loaded").trim();
    return css === "1" ? ok("app.js ran, app.css applied") : fail(`--css-loaded=${css}`);
  },

  // 2. Apps are https origins (TLS ended by the tunnel): a secure context.
  "2 isSecureContext": async () =>
    window.isSecureContext ? ok() : fail("window.isSecureContext is false"),

  // 3. Request bodies arrive intact.
  "3a POST json": async () => {
    const body = JSON.stringify({ token: randomToken(), data: "x".repeat(200_000) });
    const res = await fetch("/echo", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body,
    });
    const echoed = await res.text();
    return echoed === body ? ok(`${body.length} bytes`) : fail(`sent ${body.length}, got ${echoed.length}`);
  },

  "3b PUT binary": async () => {
    const body = randomBytes(1024 * 1024);
    const res = await fetch("/echo", { method: "PUT", body });
    const echoed = new Uint8Array(await res.arrayBuffer());
    return bytesEqual(echoed, body) ? ok("1 MiB") : fail(`sent ${body.length}, got ${echoed.length}`);
  },

  "3c multipart fetch": async () => {
    const bytes = randomBytes(1024 * 1024);
    const form = new FormData();
    form.append("note", "hello multipart");
    form.append("blob", new Blob([bytes]), "blob.bin");
    const res = await fetch("/upload", { method: "POST", body: form });
    return verifyUpload(await res.json(), bytes, "hello multipart");
  },

  // A real <form> submission: the reason JS-level patching was rejected.
  "3d HTML form post": async () => {
    const bytes = randomBytes(256 * 1024);
    const iframe = Object.assign(document.createElement("iframe"), { name: "formsink" });
    const form = Object.assign(document.createElement("form"), {
      method: "post",
      action: "/upload?form=true",
      enctype: "multipart/form-data",
      target: "formsink",
    });
    const text = Object.assign(document.createElement("input"), {
      type: "text",
      name: "note",
      value: "hello form",
    });
    const file = Object.assign(document.createElement("input"), { type: "file", name: "blob" });
    const dt = new DataTransfer();
    dt.items.add(new File([bytes], "blob.bin", { type: "application/octet-stream" }));
    file.files = dt.files;
    form.append(text, file);
    sandbox.append(iframe, form);

    const result = new Promise((resolve, reject) => {
      addEventListener("message", function onMessage(e) {
        if (e.data?.type !== "form-result") return;
        removeEventListener("message", onMessage);
        resolve(e.data.result);
      });
      // The success page posts a message before its load event; anything
      // else (an error page) lands here.
      iframe.addEventListener("load", () => {
        setTimeout(() => {
          const text = iframe.contentDocument?.body?.textContent ?? "(cross-origin)";
          reject(new Error(`form response without result: ${text.slice(0, 200)}`));
        }, 500);
      });
    });
    form.submit();
    return verifyUpload(await result, bytes, "hello form");
  },

  // 4. WebSocket echo, text and binary.
  "4 WebSocket echo": async () => {
    const ws = new WebSocket(`wss://${location.host}/ws`);
    ws.binaryType = "arraybuffer";
    const text = `hello ${randomToken()}`;
    const binary = randomBytes(64 * 1024);
    const received = [];
    await new Promise((resolve, reject) => {
      ws.onerror = () => reject(new Error("WebSocket error"));
      ws.onclose = (e) => reject(new Error(`closed early: code ${e.code}`));
      ws.onopen = () => {
        ws.send(text);
        ws.send(binary);
      };
      ws.onmessage = (e) => {
        received.push(e.data);
        if (received.length === 2) resolve();
      };
    });
    ws.onclose = null;
    ws.close();
    const [gotText, gotBinary] = received;
    if (gotText !== text) return fail(`text mismatch: ${gotText}`);
    if (!bytesEqual(new Uint8Array(gotBinary), binary)) return fail("binary mismatch");
    return ok("text + 64 KiB binary");
  },

  // 5. Service worker registers and controls the page.
  "5 service worker": async () => {
    if (!("serviceWorker" in navigator)) return fail("navigator.serviceWorker missing");
    const reg = await navigator.serviceWorker.register("/sw.js", { scope: "/" });
    await navigator.serviceWorker.ready;
    if (!navigator.serviceWorker.controller) {
      // sw.js calls clients.claim() on activate.
      await new Promise((resolve) =>
        navigator.serviceWorker.addEventListener("controllerchange", resolve, { once: true })
      );
    }
    const pong = await (await fetch("/sw-ping")).text();
    return pong === "from-sw" ? ok(`scope ${reg.scope}`) : fail(`/sw-ping returned "${pong}"`);
  },

  // 6. WebCrypto.
  "6 crypto.subtle": async () => {
    if (!crypto.subtle) return fail("crypto.subtle missing");
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode("abc"));
    const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
    if (hex !== "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad") {
      return fail(`bad SHA-256: ${hex}`);
    }
    const key = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, false, [
      "sign",
      "verify",
    ]);
    const alg = { name: "ECDSA", hash: "SHA-256" };
    const data = new TextEncoder().encode("payload");
    const sig = await crypto.subtle.sign(alg, key.privateKey, data);
    const valid = await crypto.subtle.verify(alg, key.publicKey, sig, data);
    return valid ? ok("SHA-256 + ECDSA P-256") : fail("signature did not verify");
  },

  // 7. A Secure cookie is stored and sent back.
  "7 Secure cookie": async () => {
    const v = randomToken();
    await fetch(`/set-cookie?v=${v}`);
    const sent = await (await fetch("/echo-cookie")).text();
    if (!sent.includes(`sec=${v}`)) return fail(`server got cookie header "${sent}"`);
    if (!document.cookie.includes(`sec=${v}`)) return fail("not visible in document.cookie");
    return ok();
  },

  // 8. Images load (mixed-content upgrade bug 1918915). Images from the
  // other app are refused, like all its requests (10a).
  "8a image relative": () => checkImage(`/img.png?r=${randomToken()}`),
  "8b image absolute": () => checkImage(`https://${location.host}/img.png?r=${randomToken()}`),

  // Extras: other request types that bypass fetch/XHR.
  "x EventSource": async () => {
    const es = new EventSource("/sse");
    const got = [];
    await new Promise((resolve, reject) => {
      es.onmessage = (e) => {
        got.push(e.data);
        if (got.length === 3) resolve();
      };
      es.onerror = () => got.length < 3 && reject(new Error(`error after ${got.length} events`));
    });
    es.close();
    return ok(got.join(", "));
  },

  "x sendBeacon": async () => {
    const id = randomToken();
    if (!navigator.sendBeacon(`/beacon?id=${id}`, "ping")) return fail("sendBeacon returned false");
    for (let i = 0; i < 30; i++) {
      const { seen } = await (await fetch(`/beacon-status?id=${id}`)).json();
      if (seen) return ok();
      await new Promise((r) => setTimeout(r, 100));
    }
    return fail("beacon never arrived");
  },

  // 10. No request of this page reaches the other app: its server would
  // take it as this phone's (the tunnel attaches the phone's identity).
  // The same requests to this app's own server go through.
  "10a cross-app requests blocked": async () => {
    const { cross } = await crossApp();
    const arrived = cross.hits.map((h) => h.v);
    return arrived.length === 0
      ? ok(`${cross.sent.length} ways, none arrived`)
      : fail(`got through: ${arrived.join(", ")}`);
  },

  "10b same-app requests work": async () => {
    const { same } = await crossApp();
    const arrived = new Set(same.hits.filter((h) => h.host === location.host).map((h) => h.v));
    const missing = same.sent.filter((v) => !arrived.has(v));
    return missing.length === 0 ? ok(same.sent.join(", ")) : fail(`missing: ${missing.join(", ")}`);
  },

  // 11. The app's connection state (web/kith.d.ts): in Kith's windows,
  // never in desktop Firefox.
  "11 window.kith": async () => {
    if (!IN_KITH) {
      return window.kith === undefined ? ok("absent (desktop)") : fail("window.kith is defined");
    }
    const c = window.kith?.connection;
    if (!c) return fail("window.kith.connection missing");
    if (!(c instanceof EventTarget)) return fail("not an EventTarget");
    c.addEventListener("change", () => {});
    const shown = `${c.state} ${c.path} ${c.rttMs} ms, generation ${c.generation}`;
    const right = c.state === "connected" && ["direct", "relay"].includes(c.path)
      && Number.isInteger(c.rttMs) && Number.isInteger(c.generation);
    return right ? ok(shown) : fail(shown);
  },

  // 12. Long-lived streams don't hold up other requests: Gecko's default of
  // 6 connections per host would queue the fetch behind them.
  "12 fetch beside 10 open streams": async () => {
    const streams = Array.from({ length: 10 }, () => new EventSource(`/sse?hold=20&r=${randomToken()}`));
    // Closed whatever the fetch does: where the limit holds (WebKit) the
    // fetch can hang past its abort, and open streams (which reconnect)
    // would starve every later request to this host, the results too.
    const close = () => streams.forEach((es) => es.close());
    const guard = setTimeout(close, 9000);
    try {
      let open = 0;
      await new Promise((resolve) => {
        for (const es of streams) es.addEventListener("message", () => ++open === streams.length && resolve(), { once: true });
        setTimeout(resolve, 3000);
      });
      const started = performance.now();
      try {
        await (await fetch("/whoami", { signal: AbortSignal.timeout(4000) })).text();
      } catch (e) {
        return fail(`${open}/10 streams open; fetch: ${e.message}`);
      }
      const ms = Math.round(performance.now() - started);
      return open === streams.length ? ok(`10 streams open, fetch took ${ms} ms`) : fail(`${open}/10 streams open`);
    } finally {
      clearTimeout(guard);
      close();
    }
  },

  // 13. A backend of this app (docs/design.md, "Backends"): the same site,
  // so this page's requests reach it, except as a document (frames); and a
  // cross-origin fetch with credentials and a preflight works with its
  // CORS headers.
  "13a backend: requests work, frames refused": async () => {
    if (!BACKEND_HOST) return ok("skipped (no backend)");
    const id = randomToken();
    const sent = attempt(BACKEND_HOST, id);
    const documents = new Set(["iframe", "form"]);
    const expected = sent.filter((v) => !documents.has(v));
    let arrived = new Set();
    const deadline = Date.now() + 8000;
    do {
      await new Promise((resolve) => setTimeout(resolve, 300));
      arrived = new Set((await hits(id)).filter((h) => h.host === BACKEND_HOST).map((h) => h.v));
    } while (expected.some((v) => !arrived.has(v)) && Date.now() < deadline);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    arrived = new Set((await hits(id)).map((h) => h.v));
    const missing = expected.filter((v) => !arrived.has(v));
    const framed = [...documents].filter((v) => arrived.has(v));
    if (missing.length) return fail(`missing: ${missing.join(", ")}`);
    if (framed.length) return fail(`loaded as documents: ${framed.join(", ")}`);
    return ok(`${expected.length} arrived, ${documents.size} document loads refused`);
  },

  "13b backend: CORS with credentials": async () => {
    if (!BACKEND_HOST) return ok("skipped (no backend)");
    const token = randomToken();
    const response = await fetch(`https://${BACKEND_HOST}/backend-whoami`, {
      credentials: "include",
      headers: { "X-Kith-Check": token },
    });
    const body = await response.json();
    const right = body.host === BACKEND_HOST && body.origin === location.origin && body.check === token;
    return right ? ok(`Host ${body.host}, Origin ${body.origin}`) : fail(JSON.stringify(body));
  },

  "13c window.kith.backends": async () => {
    if (!BACKEND_HOST) return ok("skipped (no backend)");
    if (!IN_KITH) return ok("skipped (desktop)");
    const backends = window.kith?.backends;
    if (!Array.isArray(backends)) return fail("window.kith.backends missing");
    const backend = backends.find((b) => b.url === `https://${BACKEND_HOST}`);
    if (!backend) return fail(`not listed: ${backends.map((b) => b.url).join(", ") || "none"}`);
    const c = backend.connection;
    const shown = `${backend.id.slice(0, 8)} ${c.state} ${c.path}, generation ${c.generation}`;
    return backend.id === BACKEND_HOST.split(".")[0] && c.state === "connected" && Object.isFrozen(backends)
      ? ok(shown)
      : fail(shown);
  },

  // 15. What this app's server exposes (docs/design.md, "Exposed hosts"):
  // another site, shown in this page's frame. None of its requests reach
  // this app, also from the frames it makes and its workers; its requests
  // to itself work.
  "15a exposed host: framed, never reaching the app": async () => {
    if (!EXPOSED_LABEL) return ok("skipped (nothing exposed)");
    const exposed = `${EXPOSED_LABEL}-${location.host}`;
    const id = randomToken();
    const own = randomToken();
    const report = await new Promise((resolve) => {
      const done = (value) => {
        removeEventListener("message", onMessage);
        resolve(value);
      };
      const onMessage = (e) => {
        if (e.origin === `https://${exposed}` && e.data?.type === "exposed") done(e.data);
      };
      addEventListener("message", onMessage);
      setTimeout(() => done(null), 8000);
      const frame = document.createElement("iframe");
      frame.src = `https://${exposed}/exposed?app=${location.host}&id=${id}&own=${own}`;
      sandbox.append(frame);
    });
    if (!report) return fail("it didn't load in a frame");
    if (report.kith) return fail("window.kith is defined in it");
    let arrived = new Set();
    const deadline = Date.now() + 5000;
    do {
      await new Promise((resolve) => setTimeout(resolve, 300));
      arrived = new Set((await hits(own)).filter((h) => h.host === exposed).map((h) => h.v));
    } while (report.own.some((v) => !arrived.has(v)) && Date.now() < deadline);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    const reached = await hits(id);
    const missing = report.own.filter((v) => !arrived.has(v));
    // WebKit's rule list can't see frames the exposed page makes without a
    // host of their own (docs/design.md, "Framing"): their requests arrive,
    // as cross-site ones, which the server's cross_site_guard refuses (this
    // test app has none, to see what the shell lets through). Gecko lets
    // nothing through.
    const guarded = IN_GECKO ? [] : reached.filter((h) => h.site === "cross-site");
    const leaked = reached.filter((h) => !guarded.includes(h));
    if (leaked.length) return fail(`reached the app: ${leaked.map((h) => `${h.v} (${h.site || "no Sec-Fetch-Site"})`).join(", ")}`);
    if (missing.length) return fail(`its own requests missing: ${missing.join(", ")}`);
    const server = guarded.length ? `, ${guarded.length} left to the server (${guarded.map((h) => h.v).join(", ")})` : "";
    return ok(`${report.sent.length - guarded.length} of ${report.sent.length} ways to the app refused${server};`
      + ` ${report.own.length} to itself arrived; storage access: ${report.storageAccess}`);
  },

  "15b another app's exposed host: refused": async () => {
    if (!EXPOSED_LABEL) return ok("skipped (nothing exposed)");
    const id = randomToken();
    const sent = attempt(`${EXPOSED_LABEL}-${OTHER_HOST}`, id);
    await new Promise((resolve) => setTimeout(resolve, 5000));
    const arrived = (await hits(id)).map((h) => h.v);
    return arrived.length === 0
      ? ok(`${sent.length} ways, none arrived`)
      : fail(`got through: ${arrived.join(", ")}`);
  },
};

// Check 10's requests, at the other app and at this one, sent once for 10a
// and 10b. Done when everything sent to this app arrived (or 8 s), plus a
// moment for stragglers to the other.
let crossAppRun = null;
function crossApp() {
  crossAppRun ??= (async () => {
    const cross = { id: randomToken() };
    const same = { id: randomToken() };
    cross.sent = attempt(OTHER_HOST, cross.id);
    same.sent = attempt(location.host, same.id);
    const deadline = Date.now() + 8000;
    do {
      await new Promise((resolve) => setTimeout(resolve, 300));
      same.hits = await hits(same.id);
    } while (new Set(same.hits.map((h) => h.v)).size < same.sent.length && Date.now() < deadline);
    await new Promise((resolve) => setTimeout(resolve, 1500));
    cross.hits = await hits(cross.id);
    return { cross, same };
  })();
  return crossAppRun;
}

function verifyUpload(result, bytes, note) {
  const file = result.files?.[0];
  if (result.fields?.note !== note) return fail(`note field: ${JSON.stringify(result.fields)}`);
  if (!file) return fail("no file part received");
  if (file.size !== bytes.length) return fail(`size ${file.size}, expected ${bytes.length}`);
  if (file.fnv1a !== fnv1a32(bytes)) return fail("file content hash mismatch");
  return ok(`${file.size} bytes, hash matches`);
}

function render(name, result) {
  const row = document.createElement("tr");
  const cells = [name, result.ok ? "PASS" : "FAIL", result.detail];
  for (const text of cells) {
    const td = document.createElement("td");
    td.textContent = text;
    row.append(td);
  }
  row.children[1].className = result.ok ? "pass" : "fail";
  document.getElementById("results").append(row);
}

async function main() {
  document.getElementById("origin").textContent = `Origin: ${location.origin}`;
  const results = [];
  for (const [name, check] of Object.entries(checks)) {
    let result;
    try {
      result = await withTimeout(Promise.resolve().then(check), CHECK_TIMEOUT_MS, name);
    } catch (e) {
      result = fail(String(e?.message ?? e));
    }
    results.push({ name, ...result });
    render(name, result);
  }

  const passed = results.filter((r) => r.ok).length;
  document.getElementById("summary").textContent = `${passed}/${results.length} passed`;

  const report = {
    url: location.href,
    userAgent: navigator.userAgent,
    checks: results,
  };
  window.__results = report;
  try {
    await fetch("/results", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(report),
    });
  } catch (e) {
    console.error("failed to report results", e);
  }
}

main();
