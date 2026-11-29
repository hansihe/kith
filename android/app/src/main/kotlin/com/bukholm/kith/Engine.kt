package com.bukholm.kith

import android.content.Context
import android.content.pm.ApplicationInfo
import android.util.Base64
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

const val TAG = "Kith"

private const val EXTENSION_ID = "kith@bukholm.com"
private const val EXTENSION_URI = "resource://android/assets/extension/"
private const val NATIVE_APP = "tunnel"

/**
 * Where the extension sends `*.alt` traffic: a SOCKS5 proxy on 127.0.0.1,
 * serving `https://<host>` only, with certificates from the local CA
 * [caDer] (DER), which the extension has Gecko trust. The extension
 * authenticates with [password] and, as the username, the app each request
 * is for; the proxy lets that reach the app's own hosts only.
 */
class ProxyConfig(val port: Int, val password: String, val caDer: ByteArray)

/**
 * The process-wide Gecko side: the one [GeckoRuntime] (GeckoView allows a
 * single runtime per process), the built-in WebExtension and its
 * native-messaging port, and the config it should have.
 *
 * [configure] sets the config (the tunnel's proxy and CA) and sends it at
 * once if the extension is connected, else as soon as it says `ready`.
 * Every window shares this, so a change made from one (adding or removing
 * an app) reaches all of them through [setViews]: each app's view, built
 * by the tunnel, which the extension shows the app's pages as
 * `window.kith` (web/kith.d.ts). A page's `kith.addBackend` comes back to
 * [Kith.backendRequested].
 *
 * Main thread only (GeckoView calls the delegates there).
 */
object Engine {
    private var runtime: GeckoRuntime? = null
    private var port: WebExtension.Port? = null
    private var current: JSONObject? = null
    private var views: JSONObject? = null
    private var nextId = 1

    /** What the extension last confirmed it applied. */
    data class Applied(val id: Int, val proxy: ProxyConfig)

    private val _applied = MutableStateFlow<Applied?>(null)
    val applied: StateFlow<Applied?> = _applied.asStateFlow()
    private val proxies = mutableMapOf<Int, ProxyConfig>()

    /** The runtime, created (and the extension installed) on first use. */
    fun runtime(context: Context): GeckoRuntime = runtime ?: createRuntime(context.applicationContext)

    private fun createRuntime(context: Context): GeckoRuntime {
        val debuggable = context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        val runtime = GeckoRuntime.create(
            context,
            GeckoRuntimeSettings.Builder()
                // Page console output in logcat: debug builds only.
                .consoleOutput(debuggable)
                .remoteDebuggingEnabled(debuggable)
                .aboutConfigEnabled(debuggable)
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
     * Sets the proxy, and the CA Gecko is to trust for `.alt` hosts. The
     * tunnel serves every host it has on this one proxy, so this is only
     * needed once it starts.
     */
    fun configure(proxy: ProxyConfig) {
        if (DebugHooks.skipConfig) {
            Log.i(TAG, "not configuring the extension (skip_config)")
            return
        }
        val id = nextId++
        proxies[id] = proxy
        current = configMessage(id, proxy)
        Log.i(TAG, "config $id: port=${proxy.port}")
        port?.let { send(it) }
    }

    /** Waits until the extension has applied a config. */
    suspend fun awaitConfigured() {
        applied.first { it != null }
    }

    /**
     * Every app's view for its pages' `window.kith`, as the tunnel builds
     * them ([uniffi.tunnel_ffi.Tunnel.pageViews]: JSON, by app host). All of
     * them each time: apps that are missing are gone.
     */
    fun setViews(views: String) {
        val message = JSONObject().put("type", "views").put("views", JSONObject(views))
        if (message.toString() == this.views?.toString()) return
        this.views = message
        port?.postMessage(message)
    }

    /**
     * Answers a page's `kith.addBackend` ([Kith.backendRequested]):
     * [result] is "added" (with the backend's [host]), "cancelled" or
     * "error" (with [error]). Call after [setViews] has the new backend.
     */
    fun backendResult(requestId: Long, result: String, host: String? = null, error: String? = null) {
        val msg = JSONObject()
            .put("type", "addBackendResult")
            .put("requestId", requestId)
            .put("result", result)
        host?.let { msg.put("host", it) }
        error?.let { msg.put("error", it) }
        val port = port
        if (port == null) {
            Log.w(TAG, "no extension port for the addBackend answer $requestId")
            return
        }
        port.postMessage(msg)
    }

    private fun send(port: WebExtension.Port) {
        current?.let { port.postMessage(it) }
        views?.let { port.postMessage(it) }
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
                        "addBackend" -> {
                            val app = msg.optString("app")
                            val link = msg.optString("link")
                            val id = msg.optLong("requestId", -1)
                            if (id >= 0 && app.isNotEmpty()) Kith.backendRequested(id, app, link)
                        }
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
        val proxy = proxies.remove(id)
        // Older configs can't be confirmed any more: this one replaced them.
        proxies.keys.removeAll { it < id }
        if (msg.optBoolean("ok") && proxy != null) {
            _applied.value = Applied(id, proxy)
        }
    }

    /**
     * Prefs the extension sets through its kithPrefs experiment API.
     * Apps are https origins, so they need no secure-context prefs.
     */
    private fun prefs(): Map<String, Any> = buildMap {
        // HTTP/1.1's 6 connections per host would let a few long-lived
        // streams (EventSource, long polls) hold up an app's other
        // requests. Here each is a stream on one iroh connection, and the
        // runtime only shows .alt apps. Through a SOCKS proxy this is the
        // limit that applies (the per-proxy one is for HTTP proxies).
        put("network.http.max-persistent-connections-per-server", 32)
    }

    private fun configMessage(id: Int, proxy: ProxyConfig) = JSONObject()
        .put("type", "config")
        .put("id", id)
        .put(
            "proxy",
            JSONObject()
                .put("port", proxy.port)
                .put("password", proxy.password),
        )
        // The tunnel's local CA, which Gecko must trust before any .alt load.
        .put("ca", Base64.encodeToString(proxy.caDer, Base64.NO_WRAP))
        .put("prefs", JSONObject(prefs()))
}

/** Awaits a [GeckoResult] from a coroutine. */
suspend fun <T> GeckoResult<T>.await(): T? = suspendCancellableCoroutine { cont ->
    accept({ cont.resume(it) }, { e -> cont.resumeWithException(e ?: IllegalStateException("failed")) })
}
