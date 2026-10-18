// Proxy config for runs without a native app (desktop test runs overwrite
// this file). In GeckoView it stays null and the app sends the config over
// native messaging.
globalThis.TUNNEL_CONFIG = null;
