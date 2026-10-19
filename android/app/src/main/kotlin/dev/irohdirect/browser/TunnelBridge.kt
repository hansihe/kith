package dev.irohdirect.browser

import android.util.Log
import org.json.JSONObject
import org.mozilla.geckoview.WebExtension

/**
 * Native-messaging endpoint for the built-in extension ("tunnel"). Sends the
 * proxy config and prefs once both the extension is ready and [configure]
 * has been called, in either order; calls [onConfigured] once the extension
 * confirms they're applied.
 *
 * Use from the main thread (GeckoView calls the delegates there).
 */
class TunnelBridge(
    private val keepSubmitWarning: Boolean,
    private val onConfigured: () -> Unit,
) : WebExtension.MessageDelegate {
    private var port: WebExtension.Port? = null
    private var config: JSONObject? = null
    private var configured = false

    /**
     * Sets the proxy and the hosts to allowlist. Prefs persist in the
     * profile, so [hosts] must be every app's host, not just new ones.
     */
    fun configure(proxy: LaunchConfig.ProxyConfig, hosts: List<String>) {
        config = configMessage(proxy, hosts)
        port?.let { send(it) }
    }

    override fun onConnect(port: WebExtension.Port) {
        Log.i(TAG, "EXTENSION_CONNECTED")
        port.setDelegate(object : WebExtension.PortDelegate {
            override fun onPortMessage(message: Any, port: WebExtension.Port) {
                val msg = message as? JSONObject ?: return
                when (msg.optString("type")) {
                    "ready" -> {
                        this@TunnelBridge.port = port
                        send(port)
                    }
                    "configured" -> {
                        Log.i(TAG, "CONFIGURED $msg")
                        if (msg.optBoolean("ok") && !configured) {
                            configured = true
                            onConfigured()
                        }
                    }
                }
            }

            override fun onDisconnect(port: WebExtension.Port) {
                Log.w(TAG, "extension port disconnected")
                if (this@TunnelBridge.port == port) this@TunnelBridge.port = null
            }
        })
    }

    private fun send(port: WebExtension.Port) {
        config?.let { port.postMessage(it) }
    }

    /** Prefs the extension sets through its irohPrefs experiment API. */
    private fun prefs(hosts: List<String>): Map<String, Any> = buildMap {
        put("dom.securecontext.allowlist", hosts.joinToString(","))
        if (!keepSubmitWarning) put("security.warn_submit_secure_to_insecure", false)
    }

    private fun configMessage(proxy: LaunchConfig.ProxyConfig, hosts: List<String>) = JSONObject()
        .put("type", "config")
        .put(
            "proxy",
            JSONObject()
                .put("port", proxy.port)
                .put("username", proxy.username)
                .put("password", proxy.password),
        )
        .put("prefs", JSONObject(prefs(hosts)))

    companion object {
        const val NATIVE_APP = "tunnel"
    }
}
