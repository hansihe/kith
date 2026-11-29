package com.bukholm.kith

import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.OfflineStatus
import uniffi.tunnel_ffi.OfflineView
import uniffi.tunnel_ffi.Recovery
import uniffi.tunnel_ffi.RecoveryAction
import uniffi.tunnel_ffi.RecoveryUpdate

/**
 * The offline screen of the window of [host]: shown when the app's main
 * document fails to load ([failed]), gone once a page loads ([loaded]).
 * [load] loads a URI in the window's session.
 *
 * What it shows and when the page is loaded again is the tunnel's
 * [Recovery] (tunnel-ffi's `recovery.rs`, which the Mac uses too): this
 * feeds it the server's state ([Kith.states]), dials when it asks
 * ([Kith.retry]), and wakes it when it asked to be.
 */
class OfflineRecovery(
    private val host: String,
    private val scope: CoroutineScope,
    private val load: (String) -> Unit,
) {
    private val recovery = Recovery(host, Kith.states.value[host]?.connection)
    private var wake: Job? = null

    /** Why the app's page didn't load; null while the screen isn't shown. */
    var offline by mutableStateOf<Offline?>(null)
        private set

    /** Whether the window is in the foreground (started): only then does it keep trying. */
    var foreground = true
        set(value) {
            field = value
            recovery.setForeground(value)
        }

    init {
        scope.launch {
            Kith.states.map { it[host]?.connection }.filterNotNull().distinctUntilChanged()
                .collect { apply(recovery.connectionChanged(it, now())) }
        }
    }

    /** The main document failed to load: show why, and recover. */
    fun failed(uri: String, detail: String) = apply(recovery.failed(uri, detail, now()))

    /** A page of the app finished loading. */
    fun loaded() = apply(recovery.loaded())

    /** Dial now, and load the page if the server answers. */
    fun retryNow(why: String) = apply(recovery.retryNow(why, now()))

    private fun apply(update: RecoveryUpdate) {
        offline = update.offline?.let(::toOffline)
        wake?.cancel()
        wake = update.wakeAtMs?.let { at ->
            scope.launch {
                delay(at - now())
                apply(recovery.tick(now()))
            }
        }
        for (action in update.actions) {
            when (action) {
                is RecoveryAction.Load -> load(action.uri)
                RecoveryAction.Retry -> scope.launch {
                    val state = try {
                        Kith.retry(host).connection
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        ConnectionState.Unreachable(0, Kith.describe(e))
                    }
                    apply(recovery.retried(state, now()))
                }
            }
        }
    }

    private fun now() = SystemClock.elapsedRealtime()

    private fun toOffline(view: OfflineView) = Offline(
        status = when (val status = view.status) {
            OfflineStatus.Unknown -> Offline.Status.Unknown
            is OfflineStatus.Unreachable -> Offline.Status.Unreachable(status.reason)
            OfflineStatus.NotPaired -> Offline.Status.NotPaired
            is OfflineStatus.LoadFailed -> Offline.Status.LoadFailed(status.detail)
        },
        uri = view.uri,
        checking = view.checking,
        retryAt = view.retryAtMs,
    )
}
