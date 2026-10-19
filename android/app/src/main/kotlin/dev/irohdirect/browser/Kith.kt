package dev.irohdirect.browser

import android.content.Context
import android.util.Log
import androidx.annotation.MainThread
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.StorageController
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.PairRefusal
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.Tunnel
import uniffi.tunnel_ffi.TunnelException
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration.Companion.seconds

/**
 * The process-wide app controller: the saved app list, the in-app tunnel
 * and the extension's config. Started by whichever activity comes first.
 *
 * On start it re-adds every saved app to the tunnel (each on its own, so a
 * bad entry only loses that app), then sends the extension the proxy and
 * every host. Each add or remove sends the new full host list.
 *
 * Use from the main thread.
 */
object Kith {
    private val scope = MainScope()
    private var started = false
    private lateinit var context: Context
    private lateinit var store: AppStore
    /** Serializes changes to the list and the store file. */
    private val changes = Mutex()

    private val tunnel = CompletableDeferred<Tunnel>()
    private val _apps = MutableStateFlow<List<SavedApp>?>(null)

    /** The saved apps, in the order they were added; null until loaded. */
    val apps: StateFlow<List<SavedApp>?> = _apps.asStateFlow()

    /** Test mode: a proxy outside the app (on the Mac) for these hosts. */
    data class External(val proxy: ProxyConfig, val hosts: List<String>)

    /** Set before [start] to use an outside proxy instead of the tunnel. */
    var external: External? = null

    @MainThread
    fun start(context: Context) {
        if (started) return
        started = true
        this.context = context.applicationContext
        store = AppStore(this.context)
        Engine.runtime(this.context)
        external?.let { ext ->
            _apps.value = emptyList()
            tunnel.completeExceptionally(IllegalStateException("in-app tunnel off: external proxy test mode"))
            Engine.configure(ext.proxy, ext.hosts)
            return
        }
        scope.launch {
            val saved = withContext(Dispatchers.IO) {
                WebPrompts.clearUploads(this@Kith.context)
                store.load()
            }
            _apps.value = saved
            val started = try {
                withContext(Dispatchers.IO) { InAppTunnel.get(this@Kith.context) }
            } catch (e: Exception) {
                Log.e(TAG, "TUNNEL_START_FAILED $e", e)
                tunnel.completeExceptionally(e)
                return@launch
            }
            restore(started, saved)
            tunnel.complete(started)
            pushConfig()
        }
    }

    /** Re-adds saved apps (no invites, so nothing is dialled yet). */
    private suspend fun restore(tunnel: Tunnel, saved: List<SavedApp>) {
        val failed = coroutineScope {
            saved.map { app ->
                async {
                    try {
                        tunnel.addLink(app.link)
                        null
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.e(TAG, "RESTORE_FAILED ${app.host}: $e")
                        app.host
                    }
                }
            }.awaitAll().filterNotNull()
        }
        Log.i(TAG, "APPS_RESTORED ${saved.size - failed.size}/${saved.size}")
    }

    /** Sends the extension the proxy and every host the tunnel serves. */
    private suspend fun pushConfig() {
        val tunnel = tunnel.await()
        val proxy = tunnel.proxyConfig()
        Engine.configure(ProxyConfig(proxy.port.toInt(), proxy.username, proxy.password), tunnel.hosts())
    }

    /** Waits for the running tunnel. Throws if it couldn't start. */
    suspend fun tunnel(): Tunnel = tunnel.await()

    fun find(host: String): SavedApp? = apps.value?.find { it.host == host }

    /**
     * Whether the server behind [link] (a link or a saved app's host)
     * answers and lets this phone in. Gives up after 10 s.
     */
    suspend fun probe(link: String): ProbeResult {
        val result = tunnel().probe(link)
        Log.i(TAG, "PROBE ${link.take(60)} ${result.label()}")
        return result
    }

    /**
     * Adds an app from [link] (pairing if it carries an invite) and saves
     * it as [name]. An app that is saved already is returned as is, after
     * pairing again if the link has an invite (e.g. after the server
     * removed this phone).
     *
     * @throws TunnelException with the reason adding failed.
     */
    suspend fun add(link: String, info: LinkInfo, name: String): SavedApp =
        // In Kith's scope, so a pairing that went through is saved even if
        // the screen that asked is gone.
        scope.async { addNow(link, info, name) }.await()

    private suspend fun addNow(link: String, info: LinkInfo, name: String): SavedApp {
        apps.first { it != null }
        find(info.host)?.let { saved ->
            if (info.hasInvite) {
                tunnel().addLink(link)
                Log.i(TAG, "APP_PAIRED_AGAIN host=${saved.host}")
            }
            return saved
        }
        val host = tunnel().addLink(link)
        val app = SavedApp(
            host = host,
            link = info.savedLink,
            name = name.trim().ifEmpty { defaultName(info.endpointId) },
            added = System.currentTimeMillis(),
        )
        changes.withLock {
            val list = (apps.value.orEmpty().filter { it.host != host }) + app
            withContext(Dispatchers.IO) { store.save(list) }
            _apps.value = list
        }
        Log.i(TAG, "APP_ADDED host=$host name=${app.name}")
        pushConfig()
        return app
    }

    /**
     * Removes an app: from the tunnel, the list and the extension's
     * allowlist, and clears its origin's data (cookies, storage, cache,
     * service workers).
     */
    fun remove(host: String) {
        scope.launch {
            try {
                removeNow(host)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e(TAG, "REMOVE_FAILED $host: $e", e)
            }
        }
    }

    private suspend fun removeNow(host: String) {
        changes.withLock {
            val list = apps.value.orEmpty().filter { it.host != host }
            withContext(Dispatchers.IO) { store.save(list) }
            _apps.value = list
        }
        tunnel().remove(host)
        pushConfig()
        try {
            Engine.runtime(context).storageController
                .clearDataFromHost(host, StorageController.ClearFlags.ALL)
                .await()
        } catch (e: Exception) {
            Log.e(TAG, "clearing data of $host failed: $e")
        }
        Log.i(TAG, "APP_REMOVED host=$host")
    }

    /**
     * Test path: adds links without saving them, each on its own. Returns
     * the hosts of those that worked, in order, and logs the others.
     */
    suspend fun addUnsaved(links: List<String>): List<String> {
        val tunnel = tunnel()
        val hosts = coroutineScope {
            links.map { link ->
                async {
                    try {
                        tunnel.addLink(link)
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.e(TAG, "TUNNEL_ADD_FAILED ${e::class.simpleName}: ${e.message}")
                        null
                    }
                }
            }.awaitAll().filterNotNull()
        }
        pushConfig()
        return hosts
    }

    /**
     * Waits until [host] can load: the tunnel serves it and the extension
     * has it on the allowlist. Returns false on timeout (then a load fails
     * closed rather than going anywhere else).
     */
    suspend fun awaitReady(host: String): Boolean =
        withTimeoutOrNull(READY_TIMEOUT) { Engine.awaitHosts(listOf(host)) } != null

    fun defaultName(endpointId: String) = "App ${fingerprint(endpointId)}"

    /** A message for the user; logs keep the details. */
    fun describe(e: Throwable): String = when (e) {
        is TunnelException.InvalidLink -> "That isn't a Kith link or ticket."
        is TunnelException.PairingRefused -> when (e.reason) {
            PairRefusal.UNKNOWN_INVITE -> "The server doesn't know this invite. It may have been revoked or mistyped."
            PairRefusal.EXPIRED -> "This invite has expired. Ask for a new one."
            PairRefusal.USED_UP -> "This invite has been used already. Ask for a new one."
            PairRefusal.DENIED -> "The server refused this phone."
        }
        is TunnelException.NotPaired -> "This phone isn't paired with that server. Ask for an invite."
        is TunnelException.Unreachable -> "Couldn't reach the server. It may be offline; try again later."
        is TunnelException.Other -> "Something went wrong: ${e.detail}"
        else -> "Something went wrong: ${e.message ?: e::class.simpleName}"
    }

    private val READY_TIMEOUT = 30.seconds
}

/** For logs: `reachable`, `not_paired` or `unreachable (<reason>)`. */
fun ProbeResult.label(): String = when (this) {
    ProbeResult.Reachable -> "reachable"
    ProbeResult.NotPaired -> "not_paired"
    is ProbeResult.Unreachable -> "unreachable ($reason)"
}
