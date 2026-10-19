package dev.irohdirect.browser

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.Color
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.delay
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState
import uniffi.tunnel_ffi.ServerState
import java.text.DateFormat
import java.util.Date

/*
 * An app's connection as the UI shows it, from the tunnel's state
 * (Kith.states) and the last seen time saved on the list: the window's
 * pill, sheet and bar dot (StatusPill.kt), the list's status line, the
 * connecting and offline screens and the app info dialog.
 *
 * Only three states are a problem worth a pill: reconnecting, offline and
 * not paired. Relayed is a working connection; it shows in the sheet and
 * the list, not as a problem.
 */

/**
 * [server]: what the tunnel reports (null before it runs); [saved]: the
 * list's last seen time ([SavedApp.lastSeen]).
 */
data class AppConnection(val server: ServerState?, val saved: Long?) {
    val state: ConnectionState? get() = server?.connection

    /** When a connection last worked (ms since the epoch), if ever. */
    val lastSeen: Long? get() = listOfNotNull(server?.lastConnectedMs, saved).maxOrNull()

    /**
     * Connected before in this process, so connecting now is
     * reconnecting (a first dial isn't: the connecting screen covers it).
     */
    val reconnecting: Boolean get() = state == ConnectionState.Connecting && server?.lastConnectedMs != null

    /** What's wrong, if anything worth telling an open window about. */
    val problem: Problem? get() = when {
        state is ConnectionState.Unreachable -> Problem.OFFLINE
        state is ConnectionState.NotPaired -> Problem.NOT_PAIRED
        reconnecting -> Problem.RECONNECTING
        else -> null
    }

    enum class Problem { RECONNECTING, OFFLINE, NOT_PAIRED }

    /** The pill's words: "Reconnecting…", "Offline · last seen 5 min ago", "Not paired". */
    fun pillText(problem: Problem, now: Long): String = when (problem) {
        Problem.RECONNECTING -> "Reconnecting…"
        Problem.OFFLINE -> "Offline" + (lastSeen?.let { " · last seen ${ago(it, now)}" } ?: "")
        Problem.NOT_PAIRED -> "Not paired"
    }

    /**
     * The list's status line, or null for nothing to say: connected (and
     * how), offline, not paired, or for an idle app last seen over an
     * hour ago, when that was.
     */
    fun listText(now: Long): String? = when (val state = state) {
        is ConnectionState.Connected ->
            if (state.path == ConnectionPath.RELAY) "Connected · relayed" else "Connected"
        is ConnectionState.Unreachable -> pillText(Problem.OFFLINE, now)
        is ConnectionState.NotPaired -> "Not paired"
        else -> lastSeen?.takeIf { now - it >= HOUR_MS }?.let { "Last seen ${ago(it, now)}" }
    }

    /** "Direct · 12 ms" or "Relayed · 80 ms" while connected, else null. */
    val pathText: String?
        get() = (state as? ConnectionState.Connected)?.let {
            "${if (it.path == ConnectionPath.RELAY) "Relayed" else "Direct"} · ${it.rttMs} ms"
        }

    /** In a word or two: "Direct · 12 ms", "Offline", "Not connected", … */
    val stateText: String
        get() = pathText ?: when (state) {
            ConnectionState.Connecting -> if (reconnecting) "Reconnecting…" else "Connecting…"
            is ConnectionState.Unreachable -> "Offline"
            is ConnectionState.NotPaired -> "Not paired"
            else -> "Not connected"
        }

    /** "Now" while connected, "5 min ago", or "Not yet" if never. */
    fun lastSeenText(now: Long): String = when {
        state is ConnectionState.Connected -> "Now"
        else -> lastSeen?.let { ago(it, now).replaceFirstChar(Char::uppercase) } ?: "Not yet"
    }
}

/** The app's connection, following the tunnel's reports and the list. */
@Composable
fun rememberConnection(app: SavedApp): AppConnection {
    val states by Kith.states.collectAsStateWithLifecycle()
    return AppConnection(states[app.host], app.lastSeen)
}

/**
 * [problem] once it has lasted [delayMs], so blips don't flash; null at
 * once when there is none. A change from one problem to another shows at
 * once.
 */
@Composable
fun delayedProblem(problem: AppConnection.Problem?, delayMs: Long = PROBLEM_DELAY_MS): AppConnection.Problem? {
    var shown by remember { mutableStateOf<AppConnection.Problem?>(null) }
    LaunchedEffect(problem) {
        if (problem != null && shown == null) delay(delayMs)
        shown = problem
    }
    return shown
}

/** The time now (ms since the epoch), ticking every [stepMs] for "5 min ago". */
@Composable
fun rememberNow(stepMs: Long = 30_000): Long {
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(stepMs) {
        while (true) {
            now = System.currentTimeMillis()
            delay(stepMs)
        }
    }
    return now
}

/** "just now", "5 min ago", "2 h ago", "yesterday", "3 days ago", else a date ("on Oct 12, 2026"). */
fun ago(ms: Long, now: Long): String {
    val minutes = (now - ms).coerceAtLeast(0) / 60_000
    return when {
        minutes < 1 -> "just now"
        minutes < 60 -> "$minutes min ago"
        minutes < 24 * 60 -> "${minutes / 60} h ago"
        minutes < 48 * 60 -> "yesterday"
        minutes < 7 * 24 * 60 -> "${minutes / (24 * 60)} days ago"
        else -> "on " + DateFormat.getDateInstance(DateFormat.MEDIUM).format(Date(ms))
    }
}

/** The dot's colour for [problem]: amber while trying, red for not paired. */
fun problemColor(problem: AppConnection.Problem): Color =
    if (problem == AppConnection.Problem.NOT_PAIRED) Color(0xFFEF5350) else Color(0xFFFFB300)

/** How long a problem lasts before the window shows it. */
const val PROBLEM_DELAY_MS = 1_500L

private const val HOUR_MS = 60 * 60_000L
