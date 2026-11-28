package com.bukholm.kith

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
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
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.inspectLink
import kotlin.coroutines.cancellation.CancellationException

/*
 * An app's backends (docs/design.md, "Backends"): servers its pages talk
 * to besides its own, at <backend id>.<app id>.alt. The list (from the
 * app's menu), adding one by link, and the sheet for a page's
 * kith.addBackend(link).
 */

/** The app's backends, each with its connection and a remove button, and "Add". */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun BackendsDialog(app: SavedApp, dismiss: () -> Unit, add: () -> Unit) {
    val states by Kith.states.collectAsStateWithLifecycle()
    var removing by remember { mutableStateOf<SavedBackend?>(null) }
    removing?.let { backend ->
        AlertDialog(
            onDismissRequest = { removing = null },
            modifier = Modifier.semantics { testTagsAsResourceId = true },
            title = { Text("Remove ${backend.label}?") },
            text = {
                Text(
                    "${app.label} can't reach it any more, and its data on this phone (cookies, cache) " +
                        "is deleted. Adding it again needs a new invite if the server only lets paired phones in.",
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        removing = null
                        Kith.removeBackend(app.host, backend.host)
                    },
                    modifier = Modifier.testTag("confirm_remove_backend"),
                ) { Text("Remove") }
            },
            dismissButton = { TextButton(onClick = { removing = null }) { Text("Cancel") } },
        )
        return
    }
    AlertDialog(
        onDismissRequest = dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("backends_dialog"),
        title = { Text("Servers") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    "Other servers ${app.label} can talk to, as you. Each knows this phone by an identity " +
                        "used only by ${app.label}.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                if (app.backends.isEmpty()) {
                    Text("None yet.", style = MaterialTheme.typography.bodyMedium, modifier = Modifier.testTag("backends_empty"))
                }
                for (backend in app.backends) {
                    val connection = AppConnection(states[backend.host], null)
                    Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.testTag("backend_row")) {
                        Column(Modifier.weight(1f)) {
                            Text(backend.label, style = MaterialTheme.typography.bodyLarge)
                            Text(
                                "${backend.fingerprint} · ${connection.stateText}",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        IconButton(onClick = { removing = backend }, modifier = Modifier.testTag("remove_backend")) {
                            Icon(Icons.Filled.Close, contentDescription = "Remove ${backend.label}")
                        }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = dismiss) { Text("Close") } },
        dismissButton = {
            TextButton(onClick = add, modifier = Modifier.testTag("add_backend")) { Text("Add server") }
        },
    )
}

/** Adding a backend to [app] by pasting its link. [done] returns to the list. */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun AddBackendDialog(app: SavedApp, dismiss: () -> Unit, done: () -> Unit) {
    val scope = rememberCoroutineScope()
    var link by remember { mutableStateOf("") }
    var name by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    var adding by remember { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = { if (!adding) dismiss() },
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("add_backend_dialog"),
        title = { Text("Add a server to ${app.label}") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(
                    value = link,
                    onValueChange = {
                        link = it
                        error = null
                    },
                    label = { Text("Link or ticket") },
                    placeholder = { Text("kith://add?ticket=…") },
                    isError = error != null,
                    supportingText = error?.let { { Text(it, Modifier.testTag("add_backend_error")) } },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Next),
                    maxLines = 4,
                    enabled = !adding,
                    modifier = Modifier.fillMaxWidth().testTag("backend_link_field"),
                )
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it },
                    label = { Text("Name (optional)") },
                    singleLine = true,
                    enabled = !adding,
                    modifier = Modifier.fillMaxWidth().testTag("backend_name_field"),
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    scope.launch {
                        adding = true
                        try {
                            Kith.addBackend(app.host, link.trim(), name)
                            done()
                        } catch (e: CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            error = Kith.describe(e)
                        } finally {
                            adding = false
                        }
                    }
                },
                enabled = link.isNotBlank() && !adding,
                modifier = Modifier.testTag("backend_add_confirm"),
            ) {
                if (adding) CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp) else Text("Add")
            }
        },
        dismissButton = { TextButton(onClick = dismiss, enabled = !adding) { Text("Cancel") } },
    )
}

/**
 * A page of [app] asked to add a backend ([Kith.BackendRequest]): the user
 * allows it (optionally naming it) or not. Nothing reaches the page until
 * they answer. [done] once answered (and any error shown).
 */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun BackendRequestDialog(app: SavedApp, request: Kith.BackendRequest, done: () -> Unit) {
    val scope = rememberCoroutineScope()
    val info: LinkInfo? = remember(request) { runCatching { inspectLink(request.link) }.getOrNull() }
    val existing = info?.let { i -> app.backends.find { it.endpointId == i.endpointId } }
    var name by remember(request) { mutableStateOf("") }
    var adding by remember(request) { mutableStateOf(false) }
    var error by remember(request) { mutableStateOf<String?>(null) }
    val answer = { accepted: Boolean ->
        scope.launch {
            adding = accepted
            error = Kith.answerBackendRequest(request, accepted, name)
            adding = false
            if (error == null) done()
        }
    }
    error?.let { message ->
        AlertDialog(
            onDismissRequest = done,
            modifier = Modifier.semantics { testTagsAsResourceId = true },
            title = { Text("Couldn't add the server") },
            text = { Text(message, Modifier.testTag("backend_request_error")) },
            confirmButton = { TextButton(onClick = done) { Text("OK") } },
        )
        return
    }
    AlertDialog(
        onDismissRequest = { if (!adding) answer(false) },
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("backend_request_dialog"),
        title = { Text("Let ${app.label} use another server?") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    "${app.label} wants to connect to this server as you. The server knows this phone by an " +
                        "identity used only by ${app.label}." +
                        if (info?.hasInvite == true) " This phone pairs with it using the invite in the link." else "",
                    style = MaterialTheme.typography.bodyMedium,
                )
                if (info != null) {
                    InfoRow("Fingerprint", fingerprint(info.endpointId), monospace = true, tag = "backend_request_fingerprint")
                }
                if (existing != null) {
                    Text(
                        "It's one of ${app.label}'s servers already (${existing.label}).",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                } else {
                    OutlinedTextField(
                        value = name,
                        onValueChange = { name = it },
                        label = { Text("Name (optional)") },
                        singleLine = true,
                        enabled = !adding,
                        modifier = Modifier.fillMaxWidth().testTag("backend_request_name"),
                    )
                }
            }
        },
        confirmButton = {
            // A page brings this up: no tap meant for the page confirms it.
            val armed = rememberArmed(request)
            TextButton(
                onClick = { answer(true) },
                enabled = !adding && armed,
                modifier = Modifier.testTag("backend_request_allow"),
            ) {
                if (adding) CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp) else Text("Allow")
            }
        },
        dismissButton = {
            TextButton(
                onClick = { answer(false) },
                enabled = !adding,
                modifier = Modifier.testTag("backend_request_deny"),
            ) { Text("Don't allow") }
        },
    )
}
