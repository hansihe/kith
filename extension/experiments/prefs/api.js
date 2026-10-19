/* global ExtensionAPI, ExtensionUtils, Services */
"use strict";

// Privileged experiment API, run in the parent process. GeckoView has no
// public API for arbitrary prefs, so the built-in extension sets the ones we
// need here. dom.securecontext.allowlist is re-read on change, so hosts can
// be added without restarting the runtime.
//
// Only works for privileged extensions, i.e. GeckoView built-ins.

const ALLOWED_PREFS = new Set([
  "dom.securecontext.allowlist",
  "security.warn_submit_secure_to_insecure",
  "browser.fixup.fallback-to-https",
  "network.http.max-persistent-connections-per-server",
]);

const ExtensionError = globalThis.ExtensionUtils?.ExtensionError ?? Error;

function checkAllowed(name) {
  if (!ALLOWED_PREFS.has(name)) {
    throw new ExtensionError(`pref not allowed: ${name}`);
  }
}

this.kithPrefs = class extends ExtensionAPI {
  getAPI() {
    return {
      kithPrefs: {
        async set(name, value) {
          checkAllowed(name);
          switch (typeof value) {
            case "string":
              Services.prefs.setStringPref(name, value);
              break;
            case "boolean":
              Services.prefs.setBoolPref(name, value);
              break;
            case "number":
              Services.prefs.setIntPref(name, value);
              break;
            default:
              throw new ExtensionError(`unsupported value for ${name}: ${typeof value}`);
          }
        },

        async get(name) {
          checkAllowed(name);
          switch (Services.prefs.getPrefType(name)) {
            case Services.prefs.PREF_STRING:
              return Services.prefs.getStringPref(name);
            case Services.prefs.PREF_BOOL:
              return Services.prefs.getBoolPref(name);
            case Services.prefs.PREF_INT:
              return Services.prefs.getIntPref(name);
            default:
              return null;
          }
        },
      },
    };
  }
};
