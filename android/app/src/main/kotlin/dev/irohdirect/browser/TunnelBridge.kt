package dev.irohdirect.browser

import android.util.Log
import org.json.JSONObject
import org.mozilla.geckoview.WebExtension

/**
 * Native-messaging endpoint for the built-in extension ("tunnel"). When the
 * extension says it's ready, sends the proxy config and prefs; calls
 * [onConfigured] once the extension confirms they're applied.
 */
class TunnelBridge(
    private val launch: LaunchConfig,
    private val onConfigured: () -> Unit,
) : WebExtension.MessageDelegate {
    private var configured = false

    override fun onConnect(port: WebExtension.Port) {
        Log.i(TAG, "EXTENSION_CONNECTED")
        port.setDelegate(object : WebExtension.PortDelegate {
            override fun onPortMessage(message: Any, port: WebExtension.Port) {
                val msg = message as? JSONObject ?: return
                when (msg.optString("type")) {
                    "ready" -> launch.proxy?.let { port.postMessage(configMessage(it)) }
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
            }
        })
    }

    private fun configMessage(proxy: LaunchConfig.ProxyConfig) = JSONObject()
        .put("type", "config")
        .put(
            "proxy",
            JSONObject()
                .put("port", proxy.port)
                .put("username", proxy.username)
                .put("password", proxy.password),
        )
        .put("prefs", JSONObject(launch.prefs()))

    companion object {
        const val NATIVE_APP = "tunnel"
    }
}
