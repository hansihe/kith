package dev.irohdirect.browser

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.ConnectionPath
import uniffi.tunnel_ffi.ConnectionState

/*
 * An app window's connection status (see ConnectionStatus.kt):
 *
 * - the pill: small, at the top of the page (under the bar, if shown),
 *   while the connection is reconnecting, offline or not paired, after
 *   PROBLEM_DELAY_MS; tapping it opens the sheet;
 * - the bar's dot by the title, under the same condition;
 * - the sheet: the status in plain words, the path and round trip, last
 *   seen, Retry and Reload, and without the bar (standalone, fullscreen)
 *   the app's menu too. Reached from the pill, and when all is well from
 *   the menu's "Connection" item (the bar's, or the list's, which opens
 *   the window with the sheet).
 *
 * Test tags (spike/check.py): status_pill, status_pill_text,
 * bar_status_dot, status_sheet, status_title, status_body, status_path,
 * status_last_seen, status_retry, status_reload, status_add_invite.
 */

/** The pill for [problem] (null: hidden, sliding out), in [AppWindowFrame]'s content box. */
@Composable
fun StatusPill(
    problem: AppConnection.Problem?,
    connection: AppConnection,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    // The last problem, so the pill keeps its words while it slides out.
    var last by remember { mutableStateOf(problem) }
    if (problem != null) last = problem
    AnimatedVisibility(
        visible = problem != null,
        enter = slideInVertically { -it } + fadeIn(),
        exit = slideOutVertically { -it } + fadeOut(),
        modifier = modifier,
    ) {
        val shown = last ?: return@AnimatedVisibility
        val now = rememberNow()
        Surface(
            onClick = onClick,
            shape = CircleShape,
            color = MaterialTheme.colorScheme.inverseSurface,
            contentColor = MaterialTheme.colorScheme.inverseOnSurface,
            shadowElevation = 3.dp,
            modifier = Modifier.padding(top = 8.dp).testTag("status_pill"),
        ) {
            Row(
                Modifier.padding(horizontal = 14.dp, vertical = 7.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (shown == AppConnection.Problem.RECONNECTING) {
                    CircularProgressIndicator(
                        Modifier.size(12.dp),
                        color = LocalContentColor.current,
                        strokeWidth = 1.5.dp,
                    )
                } else {
                    StatusDot(shown)
                }
                Text(
                    connection.pillText(shown, now),
                    style = MaterialTheme.typography.labelLarge,
                    maxLines = 1,
                    modifier = Modifier.testTag("status_pill_text"),
                )
            }
        }
    }
}

/** A small dot in [problem]'s colour: by the bar's title, and in the pill. */
@Composable
fun StatusDot(problem: AppConnection.Problem, modifier: Modifier = Modifier) {
    Box(modifier.size(8.dp).background(problemColor(problem), CircleShape))
}

/**
 * The connection sheet for [app]. [menu]: also the app's menu items (for
 * windows without the bar). [onRetry] dials now (returns once the attempt
 * is over); [onReload] reloads the page; [show] opens an app dialog.
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class)
@Composable
fun StatusSheet(
    app: SavedApp,
    connection: AppConnection,
    menu: Boolean,
    onRetry: suspend () -> Unit,
    onReload: () -> Unit,
    onAddInvite: () -> Unit,
    show: (AppDialog) -> Unit,
    onDismiss: () -> Unit,
) {
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val scope = rememberCoroutineScope()
    var retrying by remember { mutableStateOf(false) }
    // Slides down first, then acts (a dialog it opens comes up on its own).
    val hideThen = { action: () -> Unit ->
        scope.launch { sheet.hide() }.invokeOnCompletion {
            onDismiss()
            action()
        }
    }
    val now = rememberNow()
    val name = app.label
    val state = connection.state
    val (title, body) = when (state) {
        is ConnectionState.Connected -> "Connected" to if (state.path == ConnectionPath.RELAY) {
            "Through a relay: no direct path to $name was found. It works, but can be slower."
        } else {
            "Directly to $name's server."
        }
        ConnectionState.Connecting -> if (connection.reconnecting) {
            "Reconnecting…" to "The connection to $name was lost. Kith is connecting again."
        } else {
            "Connecting…" to "Kith is connecting to $name."
        }
        is ConnectionState.Unreachable -> "Offline" to
            "Kith can't reach $name. Its server may be offline or asleep, or this phone has no path to it. " +
            "Kith keeps trying."
        is ConnectionState.NotPaired -> "Not paired" to
            "$name doesn't accept this phone any more. Ask whoever runs it for a new invite link, then add it."
        ConnectionState.Idle, null -> "Not connected" to "Kith connects when $name needs it."
    }
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheet,
        // A window of its own: a semantics root of its own.
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("status_sheet"),
    ) {
        Column(
            Modifier.padding(horizontal = 24.dp).padding(bottom = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(16.dp), verticalAlignment = Alignment.CenterVertically) {
                AppIcon(app, size = 40.dp)
                Column {
                    Text(name, style = MaterialTheme.typography.bodyMedium)
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                        connection.problem?.let { StatusDot(it) }
                        Text(title, style = MaterialTheme.typography.titleLarge, modifier = Modifier.testTag("status_title"))
                    }
                }
            }
            Text(
                body,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.testTag("status_body"),
            )
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                connection.pathText?.let { InfoRow("Connection", it, tag = "status_path") }
                InfoRow("Last seen", connection.lastSeenText(now), tag = "status_last_seen")
                (state as? ConnectionState.Unreachable)?.let { InfoRow("Reason", it.error) }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                OutlinedButton(
                    onClick = {
                        scope.launch {
                            retrying = true
                            try {
                                onRetry()
                            } finally {
                                retrying = false
                            }
                        }
                    },
                    enabled = !retrying,
                    modifier = Modifier.testTag("status_retry"),
                ) {
                    if (retrying) {
                        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                    } else {
                        Text("Retry")
                    }
                }
                Button(onClick = { hideThen(onReload) }, modifier = Modifier.testTag("status_reload")) { Text("Reload") }
                if (state is ConnectionState.NotPaired) {
                    TextButton(onClick = { hideThen(onAddInvite) }, modifier = Modifier.testTag("status_add_invite")) {
                        Text("Add invite link")
                    }
                }
            }
        }
        if (menu) {
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            // Menu items pad their text by 12 dp: in line with the text above.
            Column(Modifier.padding(start = 12.dp, end = 12.dp, bottom = 8.dp)) {
                AppMenuItems(app, close = { hideThen {} }, show = show)
            }
        }
    }
}
