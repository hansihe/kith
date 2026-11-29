/* global ExtensionAPI, ExtensionUtils, Services */
"use strict";

// Privileged experiment API, run in the parent process. GeckoView has no
// public API for arbitrary prefs or the certificate database, so the
// built-in extension sets the prefs we need and trusts the tunnel's CA here.
//
// Only works for privileged extensions, i.e. GeckoView built-ins.

const ALLOWED_PREFS = new Set(["network.http.max-persistent-connections-per-server"]);

const ExtensionError = globalThis.ExtensionUtils?.ExtensionError ?? Error;

function checkAllowed(name) {
  if (!ALLOWED_PREFS.has(name)) {
    throw new ExtensionError(`pref not allowed: ${name}`);
  }
}

// The tunnel's local CA for https://*.alt (name-constrained to .alt, see
// crates/tunnel-core/src/tls.rs). Trusted for TLS servers in this profile's
// certificate database, which persists; any other Kith CA (an earlier
// install's) is removed, so there is only ever one. Gecko uses a change at
// once, without a restart.
const CA_NAME = "Kith local CA";

async function trustCa(base64) {
  const certdb = Cc["@mozilla.org/security/x509certdb;1"].getService(Ci.nsIX509CertDB);
  let removed = 0;
  let present = null;
  // getCerts() returns a promise in recent Gecko.
  for (const cert of await certdb.getCerts()) {
    if (cert.commonName !== CA_NAME) continue;
    if (cert.getBase64DERString() === base64) {
      present = cert;
    } else {
      certdb.deleteCertificate(cert);
      removed++;
    }
  }
  const cert = present ?? certdb.addCertFromBase64(base64, "C,,");
  return {
    added: !present,
    removed,
    trusted: certdb.isCertTrusted(cert, Ci.nsIX509Cert.CA_CERT, Ci.nsIX509CertDB.TRUSTED_SSL),
    subject: cert.subjectName,
  };
}

this.kithPrefs = class extends ExtensionAPI {
  getAPI() {
    return {
      kithPrefs: {
        async trustCa(base64) {
          if (typeof base64 !== "string" || !/^[A-Za-z0-9+/=]+$/.test(base64)) {
            throw new ExtensionError("trustCa: not base64");
          }
          try {
            return await trustCa(base64);
          } catch (e) {
            throw new ExtensionError(`trustCa: ${e}`);
          }
        },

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
