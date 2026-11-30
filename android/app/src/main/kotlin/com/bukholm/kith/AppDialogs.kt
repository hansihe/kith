package com.bukholm.kith

import android.net.Uri
import android.util.Log
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.OutlinedTextField
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import uniffi.tunnel_ffi.BundleResult
import uniffi.tunnel_ffi.CheckResult
import uniffi.tunnel_ffi.TunnelException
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
import kotlinx.coroutines.delay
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

/** How long a confirm button stays disabled after what it confirms appears. */
private const val ARM_DELAY_MS = 500L

/**
 * False for a moment after [key] (what a dialog asks about) appears or
 * changes, then true: for the confirm button of a dialog that a page or
 * another app can bring up or swap, so a tap meant for what was there
 * before doesn't confirm it.
 */
@Composable
fun rememberArmed(key: Any?): Boolean {
    var armed by remember(key) { mutableStateOf(false) }
    LaunchedEffect(key) {
        delay(ARM_DELAY_MS)
        armed = true
    }
    return armed
}

/**
 * A page leaving the app without a tap (a script, a redirect it didn't
 * follow from one): [target] says where to, e.g. "example.com".
 */
@Composable
fun LeaveDialog(appLabel: String, target: String, answer: (Boolean) -> Unit) {
    val armed = rememberArmed(target)
    AlertDialog(
        onDismissRequest = { answer(false) },
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("leave_dialog"),
        title = { Text("Open $target?") },
        text = {
            Text(
                "$appLabel wants to open $target, without a tap on a link.",
                style = MaterialTheme.typography.bodyMedium,
            )
        },
        confirmButton = {
            TextButton(onClick = { answer(true) }, enabled = armed, modifier = Modifier.testTag("leave_open")) {
                Text("Open")
            }
        },
        dismissButton = {
            TextButton(onClick = { answer(false) }, modifier = Modifier.testTag("leave_cancel")) { Text("Cancel") }
        },
    )
}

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
    // A signed app: what the tunnel has (kept current), and what the last
    // action here found.
    val signedApps by Kith.signed.collectAsStateWithLifecycle()
    var fetched by remember { mutableStateOf<SignedAppInfo?>(null) }
    if (app.signed) LaunchedEffect(app.host) { fetched = Kith.signedApp(app.host) }
    val signed = signedApps[app.host] ?: fetched
    var busy by remember { mutableStateOf(false) }
    var said by remember { mutableStateOf<String?>(null) }
    var askLink by remember { mutableStateOf(false) }

    /** Runs [action] (one at a time) and shows what it says, or why it failed. */
    fun act(action: suspend () -> String) {
        busy = true
        scope.launch {
            said = try {
                action()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                when (e) {
                    is TunnelException.InvalidLink -> "That isn't a link to this app, or an https address."
                    is TunnelException.InvalidApp -> "That isn't this app: a signature or a file doesn't match."
                    is java.io.IOException -> "Couldn't read the file."
                    else -> Kith.describe(e)
                }
            } finally {
                busy = false
            }
        }
    }
    val pickFile = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let {
            act {
                when (val result = Kith.updateFromFile(app.host, it)) {
                    is BundleResult.Staged -> "Version ${result.version} is ready: reload to use it"
                    is BundleResult.UpToDate -> "This phone has version ${result.version} already"
                    is BundleResult.Installed -> "Version ${result.version} is installed"
                }
            }
        }
    }
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("app_info_dialog"),
        icon = { AppIcon(app, size = 48.dp) },
        title = { Text(app.label) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                InfoRow("Fingerprint", app.fingerprint, monospace = true, tag = "info_fingerprint")
                if (app.signed) {
                    val info = signed
                    InfoRow(
                        "Source",
                        when {
                            info == null -> if (app.local) "A file" else "…"
                            info.shared -> "Shared from a computer"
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
                    if (info != null && info.checks) {
                        InfoRow("Last check", info.lastCheck?.text(now, info.shared) ?: "Not yet", tag = "info_last_check")
                    }
                    // The computer is mostly off: when it last answered says more than one check.
                    if (info != null && info.shared) {
                        InfoRow("Last reached", info.lastOkMs?.let { ago(it, now) } ?: "Never", tag = "info_last_reached")
                    }
                    (info?.lastCheck?.result as? CheckResult.Failed)?.let {
                        InfoRow("Details", it.detail, small = true, tag = "info_check_detail")
                    }
                    info?.lastCheck?.warning?.let {
                        InfoRow("Note", "A source didn't work: $it", small = true, tag = "info_check_warning")
                    }
                    said?.let { InfoRow("Update", it, tag = "info_update") }
                    Row {
                        TextButton(
                            onClick = { askLink = true },
                            enabled = !busy,
                            modifier = Modifier.testTag("update_from_link"),
                        ) { Text("Update from a link") }
                        TextButton(
                            onClick = { pickFile.launch(arrayOf("*/*")) },
                            enabled = !busy,
                            modifier = Modifier.testTag("update_from_file"),
                        ) { Text("From a file") }
                    }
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
                manifest?.name?.takeIf { app.named }?.let { InfoRow("App's name", it) }
            }
        },
        confirmButton = { TextButton(onClick = dismiss) { Text("Close") } },
        // Without a source, an app updates when a newer file is opened.
        dismissButton = if (app.signed && signed?.checks == true) {
            {
                TextButton(
                    onClick = {
                        act {
                            when (val result = Kith.checkUpdate(app.host)) {
                                is UpdateResult.UpToDate -> "Up to date"
                                is UpdateResult.Staged -> "Version ${result.version} is ready: reload to use it"
                            }
                        }
                    },
                    enabled = !busy,
                    modifier = Modifier.testTag("check_update"),
                ) { Text(if (busy) "Checking…" else "Check for updates") }
            }
        } else {
            null
        },
    )
    if (askLink) {
        UpdateFromLinkDialog(
            dismiss = { askLink = false },
            update = { link ->
                askLink = false
                act {
                    when (val result = Kith.updateFrom(app.host, link)) {
                        is UpdateResult.UpToDate -> "Up to date; it updates from there now"
                        is UpdateResult.Staged -> "Version ${result.version} is ready: reload to use it"
                    }
                }
            },
        )
    }
    LaunchedEffect(said) { said?.let { Log.i(TAG, "APP_INFO_UPDATE host=${app.host} $it") } }
}

/**
 * The escape hatch for a signed app whose source stopped working: the
 * app's link with another source, or the address of one.
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun UpdateFromLinkDialog(dismiss: () -> Unit, update: (String) -> Unit) {
    var text by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("update_link_dialog"),
        title = { Text("Update from a link") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    "The app's link from its publisher, or the https address of its files. Kith " +
                        "checks that the app there is signed by the same key, and no older than this " +
                        "phone's, before using it.",
                    style = MaterialTheme.typography.bodyMedium,
                )
                OutlinedTextField(
                    value = text,
                    onValueChange = { text = it },
                    label = { Text("Link or address") },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Done),
                    maxLines = 4,
                    modifier = Modifier.fillMaxWidth().testTag("update_link_field"),
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = { update(text.trim()) },
                enabled = text.isNotBlank(),
                modifier = Modifier.testTag("update_link_go"),
            ) { Text("Update") }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text("Cancel") } },
    )
}

/** A label and its value, in the app info dialog and the connection sheet. */
@Composable
fun InfoRow(label: String, value: String, monospace: Boolean = false, small: Boolean = false, tag: String? = null) {
    Row {
        Text(label, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.width(120.dp))
        Text(
            value,
            style = if (small) MaterialTheme.typography.bodySmall else MaterialTheme.typography.bodyMedium,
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
