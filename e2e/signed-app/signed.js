// The signed app check (14): this page is served by the phone from files
// signed with `kith sign` (docs/design.md), not by a server. It
// reports to /results through its backend, the test app's "other" server
// at <other id>.<this app's id>.alt, since its own origin only serves
// files.

const params = new URLSearchParams(location.search);
const BACKEND_HOST = params.get("backend");
// An iroh app, another site: unreachable from here.
const OTHER_APP = params.get("other");
const CHECK_TIMEOUT_MS = 15000;
// In a Kith window, which has window.kith: Android's (GeckoView) or the
// Mac's (WebKit). The desktop runs are Firefox, without.
const IN_KITH = /Android/.test(navigator.userAgent) || !/Firefox\//.test(navigator.userAgent);

// Loaded in a frame at an unlisted path (check 14c): say so, and stop.
if (params.has("probe")) {
  parent.postMessage({ probe: params.get("probe"), path: location.pathname }, location.origin);
  throw new Error("probe frame");
}

const ok = (detail = "") => ({ ok: true, detail });
const fail = (detail) => ({ ok: false, detail });

function withTimeout(promise, ms, what) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} timed out after ${ms}ms`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

const checks = {
  "14a signed app: page+assets": async () => {
    const css = getComputedStyle(document.documentElement).getPropertyValue("--css-loaded").trim();
    return css === "1" && window.isSecureContext
      ? ok("signed.js ran, style.css applied, secure context")
      : fail(`--css-loaded=${css}, isSecureContext=${window.isSecureContext}`);
  },

  "14b signed app: manifest, 404, fallback": async () => {
    const manifest = await (await fetch("/kith.manifest")).text();
    const id = location.hostname.split(".")[0];
    if (!manifest.startsWith(`kith-manifest-v1 ${id} `)) return fail(`/kith.manifest: ${manifest.slice(0, 60)}`);
    const missing = await fetch("/missing.js");
    if (missing.status !== 404) return fail(`/missing.js: ${missing.status}`);
    // A navigation to an unlisted path gets the fallback (this page).
    const probe = Math.random().toString(16).slice(2);
    const said = new Promise((resolve) => {
      addEventListener("message", (e) => {
        if (e.origin === location.origin && e.data?.probe === probe) resolve(e.data);
      });
    });
    const frame = document.createElement("iframe");
    frame.src = `/notes/7?probe=${probe}`;
    frame.hidden = true;
    document.body.append(frame);
    const data = await withTimeout(said, 8000, "fallback frame");
    frame.remove();
    return ok(`404 for unlisted files, fallback at ${data.path}`);
  },

  "14c signed app: backend": async () => {
    if (!BACKEND_HOST) return fail("no backend");
    const token = Math.random().toString(16).slice(2);
    const response = await fetch(`https://${BACKEND_HOST}/backend-whoami`, {
      credentials: "include",
      headers: { "X-Kith-Check": token },
    });
    const body = await response.json();
    const right = body.host === BACKEND_HOST && body.origin === location.origin && body.check === token;
    return right ? ok(`Host ${body.host.slice(0, 8)}…, Origin ${body.origin.slice(0, 15)}…`) : fail(JSON.stringify(body));
  },

  "14d signed app: other apps blocked": async () => {
    if (!OTHER_APP) return fail("no other app");
    try {
      await fetch(`https://${OTHER_APP}/whoami`, { mode: "no-cors", signal: AbortSignal.timeout(5000) });
      return fail(`a request to ${OTHER_APP} went through`);
    } catch (e) {
      return ok("refused");
    }
  },

  "14e signed app: window.kith": async () => {
    if (!IN_KITH) return ok("skipped (desktop)");
    const kith = window.kith;
    if (!kith) return fail("window.kith missing");
    if (kith.connection !== undefined) return fail(`kith.connection is ${JSON.stringify(kith.connection)}`);
    const backend = kith.backends.find((b) => b.url === `https://${BACKEND_HOST}`);
    if (!backend) return fail(`backend not listed: ${kith.backends.map((b) => b.url).join(", ") || "none"}`);
    return backend.connection.state === "connected"
      ? ok(`no connection of its own; backend ${backend.id.slice(0, 8)} connected`)
      : fail(`backend ${backend.connection.state}`);
  },

  "14f signed app: window.kith.update": async () => {
    if (!IN_KITH) return ok("skipped (desktop)");
    // Kith may say it a moment after the page loads.
    for (let i = 0; i < 30 && !window.kith?.update; i++) await new Promise((r) => setTimeout(r, 100));
    const update = window.kith?.update;
    if (!update) return fail("kith.update missing");
    const text = await (await fetch("/kith.manifest")).text();
    const version = JSON.parse(text.slice(text.indexOf("\n") + 1)).version;
    if (update.version !== version) return fail(`version ${update.version}, the manifest says ${version}`);
    return update.ready === null ? ok(`version ${version}, none waiting`) : fail(`ready ${update.ready}`);
  },
};

function render(name, result) {
  const row = document.createElement("tr");
  for (const text of [name, result.ok ? "PASS" : "FAIL", result.detail]) {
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
  const report = { url: location.href, userAgent: navigator.userAgent, checks: results };
  window.__results = report;
  if (BACKEND_HOST) {
    try {
      await fetch(`https://${BACKEND_HOST}/results`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(report),
      });
    } catch (e) {
      console.error("failed to report results", e);
    }
  }
}

main();
