package com.bukholm.kith

import android.net.Uri
import android.widget.Toast
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.semantics.toggleableState
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.SignedAppInfo
import uniffi.tunnel_ffi.UpdateResult
import kotlin.coroutines.cancellation.CancellationException

/*
 * An app's menu items and dialogs, shared by the list (long-press and ⋮),
 * the app window's bar menu and its connection sheet: Connection, App
 * info, Servers (its backends), Show navigation bar, Add to home screen,
 * Clear data, Remove. The window adds Reload itself.
 */

/** A dialog about one app (by host: it shows the app as it is now). */
sealed interface AppDialog {
    val host: String

    data class Info(override val host: String) : AppDialog
    data class Backends(override val host: String) : AppDialog
    data class AddBackend(override val host: String) : AppDialog
    data class ClearData(override val host: String) : AppDialog
    data class Remove(override val host: String) : AppDialog
}

/**
 * The menu items for [app], for a DropdownMenu. [close] closes the menu;
 * [show] opens a dialog (shown with [AppDialogHost]). The bar toggle and
 * pinning act at once. [onConnection], if given, adds "Connection" first
 * (the connection sheet).
 */
@Composable
fun AppMenuItems(app: SavedApp, close: () -> Unit, show: (AppDialog) -> Unit, onConnection: (() -> Unit)? = null) {
    val context = LocalContext.current
    // A signed app has no connection of its own.
    if (onConnection != null && !app.signed) {
        DropdownMenuItem(
            text = { Text("Connection") },
            onClick = {
                close()
                onConnection()
            },
            modifier = Modifier.testTag("menu_connection"),
        )
    }
    DropdownMenuItem(
        text = { Text("App info") },
        onClick = {
            close()
            show(AppDialog.Info(app.host))
        },
        modifier = Modifier.testTag("menu_info"),
    )
    DropdownMenuItem(
        text = { Text("Servers") },
        onClick = {
            close()
            show(AppDialog.Backends(app.host))
        },
        modifier = Modifier.testTag("menu_backends"),
    )
    val bar = app.barShown
    DropdownMenuItem(
        text = { Text("Show navigation bar") },
        trailingIcon = { if (bar) Icon(Icons.Filled.Check, contentDescription = null) },
        onClick = {
            close()
            Kith.setShowBar(app.host, !bar)
        },
        modifier = Modifier
            .testTag("menu_toggle_bar")
            .semantics { toggleableState = ToggleableState(bar) },
    )
    DropdownMenuItem(
        text = { Text("Add to home screen") },
        onClick = {
            close()
            Kith.requestPin(app.host) {
                Toast.makeText(context, "Your home screen can't add shortcuts.", Toast.LENGTH_SHORT).show()
            }
        },
        modifier = Modifier.testTag("menu_pin"),
    )
    DropdownMenuItem(
        text = { Text("Clear data") },
        onClick = {
            close()
            show(AppDialog.ClearData(app.host))
        },
        modifier = Modifier.testTag("menu_clear"),
    )
    DropdownMenuItem(
        text = { Text("Remove") },
        onClick = {
            close()
            show(AppDialog.Remove(app.host))
        },
        modifier = Modifier.testTag("remove"),
    )
}

/**
 * Shows [dialog], if any; [show] switches to another one. [onCleared] runs
 * once the app's data is cleared (e.g. the window reloads). Dismisses
 * itself if the app is gone.
 */
@Composable
fun AppDialogHost(
    dialog: AppDialog?,
    dismiss: () -> Unit,
    show: (AppDialog) -> Unit,
    onCleared: () -> Unit = {},
) {
    // Here, not in the dialog: clearing outlives the dialog.
    val scope = rememberCoroutineScope()
    if (dialog == null) return
    val apps by Kith.apps.collectAsStateWithLifecycle()
    val app = apps?.find { it.host == dialog.host }
    if (app == null) {
        LaunchedEffect(dialog) { dismiss() }
        return
    }
    when (dialog) {
        is AppDialog.Info -> AppInfoDialog(app, dismiss)
        is AppDialog.Backends -> BackendsDialog(app, dismiss, add = { show(AppDialog.AddBackend(app.host)) })
        is AppDialog.AddBackend -> AddBackendDialog(app, dismiss, done = { show(AppDialog.Backends(app.host)) })
        is AppDialog.ClearData -> ClearDataDialog(app, dismiss) {
            scope.launch {
                Kith.clearData(app.host)
                onCleared()
            }
        }
        is AppDialog.Remove -> RemoveDialog(app, dismiss)
    }
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun AppInfoDialog(app: SavedApp, dismiss: () -> Unit) {
    val manifest = app.manifest
    val connection = rememberConnection(app)
    val now = rememberNow()
    val scope = rememberCoroutineScope()
    // A signed app: what the tunnel has, and the last update check.
    var signed by remember { mutableStateOf<SignedAppInfo?>(null) }
    var checking by remember { mutableStateOf(false) }
    var checked by remember { mutableStateOf<String?>(null) }
    if (app.signed) {
        LaunchedEffect(app.host, checking) { if (!checking) signed = Kith.signedApp(app.host) }
    }
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("app_info_dialog"),
        icon = { AppIcon(app, size = 48.dp) },
        title = { Text(app.label) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                InfoRow("Fingerprint", app.fingerprint, monospace = true, tag = "info_fingerprint")
                if (app.signed) {
                    val info = signed
                    InfoRow(
                        "Source",
                        when {
                            info == null -> if (app.local) "A file" else "…"
                            // An app from a file has one if its manifest names one.
                            else -> info.source?.let { Uri.parse(it).host } ?: "A file"
                        },
                        tag = "info_source",
                    )
                    InfoRow(
                        "Version",
                        when {
                            info == null -> "Not installed"
                            info.stagedVersion != null ->
                                "${info.version} (${info.stagedVersion} on the next load)"
                            else -> info.version.toString()
                        },
                        tag = "info_version",
                    )
                    checked?.let { InfoRow("Update", it, tag = "info_update") }
                } else {
                    InfoRow("Connection", connection.stateText, tag = "info_connection")
                    InfoRow("Last seen", connection.lastSeenText(now), tag = "info_last_seen")
                }
                InfoRow(
                    "Display",
                    if (manifest == null) "${app.display.value} (no manifest)" else app.display.value,
                    tag = "info_display",
                )
                InfoRow(
                    "Navigation bar",
                    (if (app.barShown) "shown" else "hidden") +
                        if (app.showBar != null) " (your choice)" else " (the app's choice)",
                    tag = "info_bar",
                )
                if (app.named && manifest?.name != null) InfoRow("App's name", manifest.name)
            }
        },
        confirmButton = { TextButton(onClick = dismiss) { Text("Close") } },
        // Without a source, an app updates when a newer file is opened.
        dismissButton = if (app.signed && signed?.source != null) {
            {
                TextButton(
                    onClick = {
                        checking = true
                        scope.launch {
                            checked = try {
                                when (val result = Kith.checkUpdate(app.host)) {
                                    is UpdateResult.UpToDate -> "Up to date"
                                    is UpdateResult.Staged -> "Version ${result.version} is ready: reload to use it"
                                }
                            } catch (e: CancellationException) {
                                throw e
                            } catch (e: Exception) {
                                Kith.describe(e)
                            } finally {
                                checking = false
                            }
                        }
                    },
                    enabled = !checking,
                    modifier = Modifier.testTag("check_update"),
                ) { Text(if (checking) "Checking…" else "Check for updates") }
            }
        } else {
            null
        },
    )
}

/** A label and its value, in the app info dialog and the connection sheet. */
@Composable
fun InfoRow(label: String, value: String, monospace: Boolean = false, tag: String? = null) {
    Row {
        Text(label, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.width(120.dp))
        Text(
            value,
            style = MaterialTheme.typography.bodyMedium,
            fontFamily = if (monospace) FontFamily.Monospace else null,
            modifier = if (tag != null) Modifier.testTag(tag) else Modifier,
        )
    }
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun ClearDataDialog(app: SavedApp, dismiss: () -> Unit, clear: () -> Unit) {
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        title = { Text("Clear data of ${app.label}?") },
        text = { Text("Its storage, cookies and cache on this phone are deleted. It stays on the list.") },
        confirmButton = {
            TextButton(
                onClick = {
                    dismiss()
                    clear()
                },
                modifier = Modifier.testTag("confirm_clear"),
            ) { Text("Clear") }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text("Cancel") } },
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun RemoveDialog(app: SavedApp, dismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        title = { Text("Remove ${app.label}?") },
        text = { Text("Its data on this phone (storage, cookies, cache) is deleted.") },
        confirmButton = {
            TextButton(
                onClick = {
                    dismiss()
                    Kith.remove(app.host)
                },
                modifier = Modifier.testTag("confirm_remove"),
            ) { Text("Remove") }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text("Cancel") } },
    )
}
