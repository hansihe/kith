package com.bukholm.kith

import android.content.Context
import android.content.pm.ApplicationInfo
import android.util.Log
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.suspendCancellableCoroutine
import org.json.JSONArray
import org.json.JSONObject
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.WebExtension
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.ServerState
import uniffi.tunnel_ffi.SignedAppInfo
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

const val TAG = "Kith"

private const val EXTENSION_ID = "kith@bukholm.com"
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
 * removing an app) reaches all of them. Likewise [setStates] passes on
 * every host's connection state and every app's backends, which the
 * extension shows the app's pages as `window.kith` (web/kith.d.ts); a
 * page's `kith.addBackend` comes back to [Kith.backendRequested].
 *
 * Main thread only (GeckoView calls the delegates there).
 */
object Engine {
    private var runtime: GeckoRuntime? = null
    private var port: WebExtension.Port? = null
    private var current: JSONObject? = null
    private var states: JSONObject? = null
    private var nextId = 1
    /** Hosts of each config sent and not yet confirmed, by id. */
    private val pending = mutableMapOf<Int, Set<String>>()

    /** What the extension last confirmed it applied. */
    data class Applied(val id: Int, val proxy: ProxyConfig, val hosts: Set<String>)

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
        if (DebugHooks.skipConfig) {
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

    /**
     * Every host's connection state (apps' own servers and backends), and
     * every app's backends (an empty list for none), by app host, for the
     * pages' `window.kith`. The full maps each time: hosts that are
     * missing are gone.
     */
    fun setStates(
        states: Map<String, ServerState>,
        backends: Map<String, List<SavedBackend>>,
        signed: Map<String, SignedAppInfo> = emptyMap(),
    ) {
        val json = JSONObject()
        for ((host, state) in states) json.put(host, pageState(state))
        val lists = JSONObject()
        // Every app, also without backends: the extension gives the pages
        // of each app listed here or in [states] their window.kith (a
        // signed app has no state of its own).
        for ((app, list) in backends) {
            lists.put(
                app,
                JSONArray(
                    list.map {
                        JSONObject().put("host", it.host).put("name", it.name ?: JSONObject.NULL)
                    },
                ),
            )
        }
        // Signed apps' versions, for window.kith.update.
        val updates = JSONObject()
        for ((app, info) in signed) {
            updates.put(
                app,
                JSONObject()
                    .put("version", info.version.toLong())
                    .put("ready", info.stagedVersion?.toLong() ?: JSONObject.NULL),
            )
        }
        this.states = JSONObject().put("type", "states").put("states", json).put("backends", lists)
            .put("updates", updates)
        port?.let { port -> this.states?.let { port.postMessage(it) } }
    }

    /**
     * Answers a page's `kith.addBackend` ([Kith.backendRequested]):
     * [result] is "added" (with the backend's [host]), "cancelled" or
     * "error" (with [error]). Call after [setStates] has the new backend.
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
        states?.let { port.postMessage(it) }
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
        val hosts = pending.remove(id)
        val proxy = proxies.remove(id)
        // Older configs can't be confirmed any more: this one replaced them.
        pending.keys.removeAll { it < id }
        proxies.keys.removeAll { it < id }
        if (msg.optBoolean("ok") && hosts != null && proxy != null) {
            _applied.value = Applied(id, proxy, hosts)
        }
    }

    /** Prefs the extension sets through its kithPrefs experiment API. */
    private fun prefs(hosts: List<String>): Map<String, Any> = buildMap {
        put("dom.securecontext.allowlist", hosts.joinToString(","))
        // When an http load is refused (e.g. the server doesn't know this
        // phone), Gecko would try https://<host> instead. `.alt` hosts
        // only exist over the tunnel, as http.
        put("browser.fixup.fallback-to-https", false)
        // Gecko's insecure-form warning ignores the allowlist, so it would
        // show for every form an app posts to its own http origin.
        put("security.warn_submit_secure_to_insecure", false)
        // HTTP/1.1's 6 connections per host would let a few long-lived
        // streams (EventSource, long polls) hold up an app's other
        // requests. Here each is a stream on one iroh connection, and the
        // runtime only shows .alt apps. Through a SOCKS proxy this is the
        // limit that applies (the per-proxy one is for HTTP proxies).
        put("network.http.max-persistent-connections-per-server", 32)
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

/** What `window.kith.connection` says for [state] (see web/kith.d.ts). */
private fun pageState(state: ServerState): JSONObject {
    val connection = state.connection
    val json = JSONObject()
        .put(
            "state",
            when (connection) {
                // No connection open, none failing: the next request dials.
                ConnectionState.Idle -> "idle"
                ConnectionState.Connecting -> "connecting"
                is ConnectionState.Connected -> "connected"
                is ConnectionState.Unreachable -> "unreachable"
                is ConnectionState.NotPaired -> "not-paired"
            },
        )
        .put("generation", state.generation.toLong())
    if (connection is ConnectionState.Connected) {
        json.put("path", if (connection.path == ConnectionPath.DIRECT) "direct" else "relay")
        json.put("rttMs", connection.rttMs.toLong())
    } else {
        json.put("path", JSONObject.NULL).put("rttMs", JSONObject.NULL)
    }
    return json
}

/** Awaits a [GeckoResult] from a coroutine. */
suspend fun <T> GeckoResult<T>.await(): T? = suspendCancellableCoroutine { cont ->
    accept({ cont.resume(it) }, { e -> cont.resumeWithException(e ?: IllegalStateException("failed")) })
}
