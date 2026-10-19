package dev.irohdirect.browser

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import uniffi.tunnel_ffi.ConnectionState

/*
 * The screens an app window shows instead of the page: Connecting (nothing
 * painted yet), Offline (the main document failed; see OfflineRecovery)
 * and Removed (the app isn't on the list). Connecting and Offline use the
 * app's background_color and icon, and say what the tunnel knows.
 *
 * Test tags (spike/check.py): connecting_screen, connecting_title,
 * offline_screen, offline_title, offline_reason, offline_retry,
 * offline_add_invite, offline_status, removed_screen, removed_open_list.
 */

/** The offline screen's state. */
data class Offline(
    val status: Status,
    /** The page to load again. */
    val uri: String,
    /** Dialling or loading right now. */
    val checking: Boolean = true,
    /**
     * When the page is loaded again ([SystemClock.elapsedRealtime]), for
     * [Status.LoadFailed]; otherwise the tunnel's dialling decides.
     */
    val retryAt: Long? = null,
) {
    sealed interface Status {
        /** Not known yet. */
        data object Unknown : Status
        data class Unreachable(val reason: String) : Status
        data object NotPaired : Status
        /** The server answers, but the page failed anyway. */
        data class LoadFailed(val detail: String) : Status
    }
}

/** A full screen in the app's background_color, with text that reads on it. */
@Composable
private fun AppSurface(chrome: Chrome, modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    val color = chrome.screenColor()
    Surface(modifier.fillMaxSize(), color = color, contentColor = contentColorOn(color), content = content)
}

/** Secondary text on the app's surface. */
@Composable
private fun secondary(chrome: Chrome): Color = contentColorOn(chrome.screenColor()).copy(alpha = 0.72f)

/**
 * Shown only if nothing has painted after [delayMs] (a page a service
 * worker serves from its cache paints without the server): "Connecting
 * to …", or what the tunnel knows already (unreachable, not paired), until
 * the load fails and the offline screen takes over.
 */
@Composable
fun ConnectingScreen(app: SavedApp, chrome: Chrome, delayMs: Long, connection: AppConnection) {
    var show by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        delay(delayMs)
        show = true
    }
    if (!show) return
    val title = when (connection.state) {
        is ConnectionState.Unreachable -> "Can't reach ${app.label}"
        is ConnectionState.NotPaired -> "This phone isn't paired with ${app.label}"
        else -> "Connecting to ${app.label}…"
    }
    AppSurface(chrome, Modifier.testTag("connecting_screen")) {
        Column(
            Modifier.padding(32.dp),
            verticalArrangement = Arrangement.spacedBy(24.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            AppIcon(app, size = 72.dp)
            Text(
                title,
                style = MaterialTheme.typography.bodyLarge,
                textAlign = TextAlign.Center,
                modifier = Modifier.testTag("connecting_title"),
            )
            CircularProgressIndicator(Modifier.size(24.dp), color = secondary(chrome), strokeWidth = 2.dp)
        }
    }
}

/**
 * Why the app's page didn't load, when it was last seen, and what Kith
 * does about it. [onRetry] tries again now; [onAddInvite] opens the paste
 * field for a new invite.
 */
@Composable
fun OfflineScreen(
    state: Offline,
    app: SavedApp,
    chrome: Chrome,
    connection: AppConnection,
    onRetry: () -> Unit,
    onAddInvite: () -> Unit,
) {
    val name = app.label
    val (title, body) = when (val status = state.status) {
        Offline.Status.Unknown -> "Checking $name…" to "The page didn't load. Checking the server."
        is Offline.Status.Unreachable -> "Can't reach $name" to
            "It may be offline or asleep, or this phone has no path to it. Kith keeps trying."
        Offline.Status.NotPaired -> "This phone isn't paired with $name" to
            "Whoever runs $name may have removed this phone. Ask them for a new invite link, then add it."
        is Offline.Status.LoadFailed -> "$name didn't load" to
            "The server answers, but the page failed to load (${status.detail})."
    }
    AppSurface(chrome, Modifier.testTag("offline_screen")) {
        Column(
            Modifier.fillMaxSize().padding(32.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            AppIcon(app, size = 72.dp)
            Text(
                title,
                style = MaterialTheme.typography.headlineSmall,
                textAlign = TextAlign.Center,
                modifier = Modifier.testTag("offline_title"),
            )
            Text(
                body,
                style = MaterialTheme.typography.bodyMedium,
                color = secondary(chrome),
                textAlign = TextAlign.Center,
            )
            (state.status as? Offline.Status.Unreachable)?.let {
                Text(
                    it.reason,
                    style = MaterialTheme.typography.bodySmall,
                    color = secondary(chrome),
                    textAlign = TextAlign.Center,
                    modifier = Modifier.testTag("offline_reason"),
                )
            }
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                // The app's theme colour, if it has one.
                val accent = chrome.themeColor?.let(::Color)
                Button(
                    onClick = onRetry,
                    enabled = !state.checking,
                    colors = if (accent != null) {
                        ButtonDefaults.buttonColors(containerColor = accent, contentColor = contentColorOn(accent))
                    } else {
                        ButtonDefaults.buttonColors()
                    },
                    modifier = Modifier.testTag("offline_retry"),
                ) { Text("Try again") }
                if (state.status == Offline.Status.NotPaired) {
                    OutlinedButton(
                        onClick = onAddInvite,
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = contentColorOn(chrome.screenColor())),
                        modifier = Modifier.testTag("offline_add_invite"),
                    ) {
                        Text("Add invite link")
                    }
                }
            }
            RetryStatus(state, connection, secondary(chrome))
        }
    }
}

/** Checking, the next reload, or when the server was last seen. */
@Composable
private fun RetryStatus(state: Offline, connection: AppConnection, color: Color) {
    val retryAt = state.retryAt
    if (state.checking || (retryAt == null && state.status == Offline.Status.Unknown)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            CircularProgressIndicator(Modifier.size(16.dp), color = color, strokeWidth = 2.dp)
            Text(
                "  Checking…",
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.testTag("offline_status"),
            )
        }
        return
    }
    if (retryAt == null) {
        val lastSeen = connection.lastSeen ?: return
        Text(
            "Last seen ${ago(lastSeen, rememberNow())}",
            style = MaterialTheme.typography.bodySmall,
            color = color,
            modifier = Modifier.testTag("offline_status"),
        )
        return
    }
    var now by remember { mutableLongStateOf(SystemClock.elapsedRealtime()) }
    LaunchedEffect(retryAt) {
        while (true) {
            now = SystemClock.elapsedRealtime()
            delay(500)
        }
    }
    val seconds = ((retryAt - now + 999) / 1000).coerceAtLeast(0)
    Text(
        "Trying again in $seconds s",
        style = MaterialTheme.typography.bodySmall,
        color = color,
        modifier = Modifier.testTag("offline_status"),
    )
}

/**
 * The window of an app that isn't on the list (removed, e.g. from a
 * shortcut or a Recents card left from before). [onOpenList] opens Kith.
 */
@Composable
fun RemovedScreen(onOpenList: () -> Unit) {
    Surface(Modifier.fillMaxSize().testTag("removed_screen"), color = MaterialTheme.colorScheme.background) {
        Column(
            Modifier.fillMaxSize().padding(32.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                "This app was removed",
                style = MaterialTheme.typography.headlineSmall,
                textAlign = TextAlign.Center,
            )
            Text(
                "It's no longer on your Kith list, and its data on this phone was deleted. " +
                    "To use it again, add it from its invite link.",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            Button(onClick = onOpenList, modifier = Modifier.testTag("removed_open_list")) { Text("Open Kith") }
        }
    }
}
