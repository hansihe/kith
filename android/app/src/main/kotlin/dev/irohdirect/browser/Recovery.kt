package dev.irohdirect.browser

import android.os.SystemClock
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.tunnel_ffi.ConnectionState

/**
 * The offline screen's logic for the window of [host]: shown when the
 * app's main document fails to load ([failed]), gone once a page loads
 * ([loaded]). [load] loads a URI in the window's session.
 *
 * There is one retry loop, and it is the tunnel's: it dials an unreachable
 * server again in the background (2 s doubling to 30 s, and at once on a
 * network change). This follows its state ([Kith.states]) and loads the
 * page again as soon as the server is connected. On top of that:
 *
 * - [retryNow] (Try again, the sheet's Retry, returning to the
 *   foreground) dials at once ([Kith.retry]);
 * - while the screen is in the foreground, a retry every [KEEP_TRYING_MS]
 *   keeps the server in use: the tunnel stops dialling a server nobody
 *   has used for five minutes;
 * - a page that fails while the server answers (the tunnel can't see
 *   that) is loaded again after 5 s, doubling to 60 s.
 */
class OfflineRecovery(
    private val host: String,
    private val scope: CoroutineScope,
    private val load: (String) -> Unit,
) {
    /** Why the app's page didn't load; null while the screen isn't shown. */
    var offline by mutableStateOf<Offline?>(null)
        private set

    /** Whether the window is in the foreground (started): only then does it keep trying. */
    var foreground = true

    private var job: Job? = null
    /** A load started here failed. */
    private val loadFailed = Channel<String>(Channel.CONFLATED)
    /** Look again: the state changed, or a retry was asked for. */
    private val poke = Channel<Unit>(Channel.CONFLATED)
    private var retryAsked = false

    /** The main document failed to load: show why, and recover. */
    fun failed(uri: String, detail: String) {
        if (job?.isActive == true) {
            loadFailed.trySend(detail)
            return
        }
        Log.i(TAG, "OFFLINE_SHOWN $host $detail")
        offline = Offline(Offline.Status.Unknown, uri)
        retryAsked = false
        loadFailed.tryReceive() // conflated: drops a stale failure
        job = scope.launch { recover(uri, detail) }
    }

    /** A page of the app finished loading. */
    fun loaded() {
        if (offline == null) return
        Log.i(TAG, "OFFLINE_RECOVERED $host")
        job?.cancel()
        job = null
        offline = null
    }

    /** Dial now, and load the page if the server answers. */
    fun retryNow(why: String) {
        if (offline == null) return
        Log.i(TAG, "OFFLINE_RETRY $host $why")
        retryAsked = true
        poke.trySend(Unit)
    }

    private suspend fun recover(uri: String, firstFailure: String) = coroutineScope {
        launch {
            Kith.states.map { it[host]?.connection?.let { c -> c::class } }
                .distinctUntilChanged()
                .drop(1)
                .collect { poke.send(Unit) }
        }
        // The load that brought us here: not to be repeated at once.
        var failure: String? = firstFailure
        var loadBackoff = FIRST_RELOAD_MS
        while (true) {
            var connection = Kith.states.value[host]?.connection
            if (retryAsked || connection == null || connection == ConnectionState.Idle) {
                retryAsked = false
                failure = null
                show(checking = true)
                connection = try {
                    Kith.retry(host).connection
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    ConnectionState.Unreachable(0, Kith.describe(e))
                }
            }
            var wait: Long? = null
            when (connection) {
                is ConnectionState.Connected -> {
                    if (failure == null) {
                        Log.i(TAG, "OFFLINE_RELOAD $host")
                        show(checking = true)
                        load(uri)
                        // Success ends this coroutine (see loaded()).
                        failure = withTimeoutOrNull(LOAD_TIMEOUT_MS) { loadFailed.receive() } ?: "no answer"
                    }
                    wait = loadBackoff
                    show(Offline.Status.LoadFailed(failure), retryAt = SystemClock.elapsedRealtime() + loadBackoff)
                    loadBackoff = minOf(loadBackoff * 2, MAX_RELOAD_MS)
                    failure = null
                }
                is ConnectionState.Unreachable -> {
                    loadBackoff = FIRST_RELOAD_MS
                    show(Offline.Status.Unreachable(connection.error))
                    if (foreground) wait = KEEP_TRYING_MS
                }
                is ConnectionState.NotPaired -> {
                    loadBackoff = FIRST_RELOAD_MS
                    show(Offline.Status.NotPaired)
                    if (foreground) wait = KEEP_TRYING_MS
                }
                // Dialling: its outcome comes as a state change.
                ConnectionState.Connecting, ConnectionState.Idle, null -> show(checking = true)
            }
            Log.i(TAG, "OFFLINE_STATE $host ${offline?.status} wait_ms=$wait")
            val poked = if (wait == null) {
                poke.receive()
            } else {
                withTimeoutOrNull(wait) { poke.receive() }
            }
            if (poked == null && connection !is ConnectionState.Connected) {
                // KEEP_TRYING_MS without news.
                Log.i(TAG, "OFFLINE_RETRY $host keep trying")
                retryAsked = true
            }
        }
    }

    /** Updates the screen: a new [status] (else the current one), [checking] and the next reload. */
    private fun show(status: Offline.Status? = null, checking: Boolean = false, retryAt: Long? = null) {
        offline = offline?.copy(status = status ?: offline!!.status, checking = checking, retryAt = retryAt)
    }

    private companion object {
        const val FIRST_RELOAD_MS = 5_000L
        const val MAX_RELOAD_MS = 60_000L
        /** Below the tunnel's five idle minutes, after which it stops dialling. */
        const val KEEP_TRYING_MS = 4 * 60_000L
        /** How long a reload may take before it counts as failed. */
        const val LOAD_TIMEOUT_MS = 60_000L
    }
}
