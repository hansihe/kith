package dev.irohdirect.browser

import android.content.Context
import android.content.pm.ApplicationInfo
import android.util.Log
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.suspendCancellableCoroutine
import org.json.JSONObject
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.WebExtension
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

const val TAG = "IrohBrowser"

private const val EXTENSION_ID = "tunnel@iroh-direct-browser"
private const val EXTENSION_URI = "resource://android/assets/extension/"
private const val NATIVE_APP = "tunnel"

/** Where the extension sends `*.alt` traffic: a SOCKS5 proxy on 127.0.0.1. */
data class ProxyConfig(val port: Int, val username: String, val password: String)

/**
 * The process-wide Gecko side: the one [GeckoRuntime] (GeckoView allows a
 * single runtime per process), the built-in WebExtension and its
 * native-messaging port, and the config it should have.
 *
 * [configure] replaces the config (proxy plus the full host list) and sends
 * it at once if the extension is connected, else as soon as it says
 * `ready`. Every window shares this, so a change made from one (adding or
 * removing an app) reaches all of them.
 *
 * Main thread only (GeckoView calls the delegates there).
 */
object Engine {
    private var runtime: GeckoRuntime? = null
    private var port: WebExtension.Port? = null
    private var current: JSONObject? = null
    private var nextId = 1
    /** Hosts of each config sent and not yet confirmed, by id. */
    private val pending = mutableMapOf<Int, Set<String>>()

    /** What the extension last confirmed it applied. */
    data class Applied(val id: Int, val proxy: ProxyConfig, val hosts: Set<String>)

    private val _applied = MutableStateFlow<Applied?>(null)
    val applied: StateFlow<Applied?> = _applied.asStateFlow()
    private val proxies = mutableMapOf<Int, ProxyConfig>()

    /** Test switch: never send a config, so `*.alt` loads fail closed. */
    var configDisabled = false

    /** Test switch: leave Gecko's insecure-form-submission warning on. */
    var keepSubmitWarning = false

    /** The runtime, created (and the extension installed) on first use. */
    fun runtime(context: Context): GeckoRuntime = runtime ?: createRuntime(context.applicationContext)

    private fun createRuntime(context: Context): GeckoRuntime {
        val debuggable = context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        val runtime = GeckoRuntime.create(
            context,
            GeckoRuntimeSettings.Builder()
                .consoleOutput(true)
                .remoteDebuggingEnabled(debuggable)
                .aboutConfigEnabled(debuggable)
                .allowInsecureConnections(GeckoRuntimeSettings.ALLOW_ALL)
                .build(),
        )
        this.runtime = runtime
        installExtension(runtime)
        return runtime
    }

    private fun installExtension(runtime: GeckoRuntime) {
        runtime.webExtensionController
            .ensureBuiltIn(EXTENSION_URI, EXTENSION_ID)
            .accept(
                { ext ->
                    Log.i(TAG, "extension installed: ${ext?.id} ${ext?.metaData?.version}")
                    ext?.setMessageDelegate(Messages, NATIVE_APP)
                },
                { e -> Log.e(TAG, "EXTENSION_INSTALL_FAILED", e) },
            )
    }

    /**
     * Sets the proxy and the hosts to allowlist. Prefs persist in the
     * profile, so [hosts] must be every app's host, not just new ones.
     */
    fun configure(proxy: ProxyConfig, hosts: Collection<String>) {
        if (configDisabled) {
            Log.i(TAG, "not configuring the extension (skip_config)")
            return
        }
        val id = nextId++
        val sorted = hosts.sorted()
        pending[id] = sorted.toSet()
        proxies[id] = proxy
        current = configMessage(id, proxy, sorted)
        Log.i(TAG, "config $id: port=${proxy.port} hosts=$sorted")
        port?.let { send(it) }
    }

    /**
     * Waits until the extension has applied a config that allows every
     * one of [hosts] (with no hosts: any config).
     */
    suspend fun awaitHosts(hosts: Collection<String>) {
        applied.first { it != null && it.hosts.containsAll(hosts) }
    }

    private fun send(port: WebExtension.Port) {
        current?.let { port.postMessage(it) }
    }

    private object Messages : WebExtension.MessageDelegate {
        override fun onConnect(port: WebExtension.Port) {
            Log.i(TAG, "EXTENSION_CONNECTED")
            port.setDelegate(object : WebExtension.PortDelegate {
                override fun onPortMessage(message: Any, port: WebExtension.Port) {
                    val msg = message as? JSONObject ?: return
                    when (msg.optString("type")) {
                        "ready" -> {
                            Engine.port = port
                            send(port)
                        }
                        "configured" -> onConfigured(msg)
                    }
                }

                override fun onDisconnect(port: WebExtension.Port) {
                    Log.w(TAG, "extension port disconnected")
                    if (Engine.port == port) Engine.port = null
                }
            })
        }
    }

    private fun onConfigured(msg: JSONObject) {
        Log.i(TAG, "CONFIGURED $msg")
        val id = msg.optInt("id", -1)
        val hosts = pending.remove(id)
        val proxy = proxies.remove(id)
        // Older configs can't be confirmed any more: this one replaced them.
        pending.keys.removeAll { it < id }
        proxies.keys.removeAll { it < id }
        if (msg.optBoolean("ok") && hosts != null && proxy != null) {
            _applied.value = Applied(id, proxy, hosts)
        }
    }

    /** Prefs the extension sets through its irohPrefs experiment API. */
    private fun prefs(hosts: List<String>): Map<String, Any> = buildMap {
        put("dom.securecontext.allowlist", hosts.joinToString(","))
        // When an http load is refused (e.g. the server doesn't know this
        // phone), Gecko would try https://<host> instead. `.alt` hosts
        // only exist over the tunnel, as http.
        put("browser.fixup.fallback-to-https", false)
        if (!keepSubmitWarning) put("security.warn_submit_secure_to_insecure", false)
    }

    private fun configMessage(id: Int, proxy: ProxyConfig, hosts: List<String>) = JSONObject()
        .put("type", "config")
        .put("id", id)
        .put(
            "proxy",
            JSONObject()
                .put("port", proxy.port)
                .put("username", proxy.username)
                .put("password", proxy.password),
        )
        .put("prefs", JSONObject(prefs(hosts)))
}

/** Awaits a [GeckoResult] from a coroutine. */
suspend fun <T> GeckoResult<T>.await(): T? = suspendCancellableCoroutine { cont ->
    accept({ cont.resume(it) }, { e -> cont.resumeWithException(e ?: IllegalStateException("failed")) })
}
