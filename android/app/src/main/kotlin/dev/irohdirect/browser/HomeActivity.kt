package dev.irohdirect.browser

import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.irohdirect.browser.HomeModel.Step
import uniffi.tunnel_ffi.ProbeResult

/**
 * The launcher: the list of saved apps, and adding apps from a pasted link
 * or a `kith://add` link (a QR code scanned by the system camera opens
 * one). One instance (`singleTask`); app windows run in their own tasks.
 *
 * Test tags double as resource ids, for spike/check.py's UI check.
 */
class HomeActivity : ComponentActivity() {
    private val model: HomeModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        Kith.start(this)
        if (savedInstanceState == null) handle(intent)
        setContent {
            KithTheme {
                val context = LocalContext.current
                LaunchedEffect(Unit) { model.open.collect { AppActivity.open(context, it) } }
                val apps by Kith.apps.collectAsStateWithLifecycle()
                HomeScreen(apps, model, onOpen = { AppActivity.open(this, it) })
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    private fun handle(intent: Intent) {
        val link = when (intent.action) {
            Intent.ACTION_VIEW -> intent.dataString
            ACTION_ADD -> intent.getStringExtra(EXTRA_LINK) ?: return model.startPaste()
            else -> null
        } ?: return
        model.submit(link)
    }

    companion object {
        /**
         * Add the app in [EXTRA_LINK] (a link, ticket or `.alt` host), or
         * without it, show the paste field (e.g. for a new invite).
         */
        const val ACTION_ADD = "dev.irohdirect.browser.ADD"
        const val EXTRA_LINK = "link"
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class)
@Composable
private fun HomeScreen(apps: List<SavedApp>?, model: HomeModel, onOpen: (SavedApp) -> Unit) {
    Scaffold(
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        topBar = { TopAppBar(title = { Text("Kith") }) },
        floatingActionButton = {
            ExtendedFloatingActionButton(
                onClick = model::startPaste,
                icon = { Icon(Icons.Filled.Add, contentDescription = null) },
                text = { Text("Add app") },
                modifier = Modifier.testTag("add_app"),
            )
        },
    ) { padding ->
        Box(Modifier.fillMaxSize().padding(padding)) {
            when {
                apps == null -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                apps.isEmpty() -> EmptyState(Modifier.align(Alignment.Center))
                else -> LazyColumn(Modifier.fillMaxSize().testTag("app_list")) {
                    items(apps, key = { it.host }) { app ->
                        AppRow(app, onOpen = { onOpen(app) }, onRemove = { model.removing = app })
                    }
                }
            }
        }
    }

    when (val step = model.step) {
        is Step.Paste -> PasteDialog(step, model)
        is Step.Confirm -> ConfirmDialog(step, model)
        null -> {}
    }
    model.removing?.let { RemoveDialog(it, model) }
}

@Composable
private fun EmptyState(modifier: Modifier) {
    Column(
        modifier.padding(32.dp).testTag("empty_state"),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text("No apps yet", style = MaterialTheme.typography.titleLarge)
        Text(
            "To add an app, scan its QR code with your camera, or tap Add app and paste " +
                "its link. Whoever runs the app can make one for you (tunnel serve invite).",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@OptIn(ExperimentalFoundationApi::class, ExperimentalComposeUiApi::class)
@Composable
private fun AppRow(app: SavedApp, onOpen: () -> Unit, onRemove: () -> Unit) {
    var menu by remember { mutableStateOf(false) }
    ListItem(
        headlineContent = { Text(app.name) },
        supportingContent = { Text(app.fingerprint, fontFamily = FontFamily.Monospace) },
        leadingContent = { Monogram(app) },
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        trailingContent = {
            Box {
                IconButton(onClick = { menu = true }, modifier = Modifier.testTag("menu:${app.host}")) {
                    Icon(Icons.Filled.MoreVert, contentDescription = "More for ${app.name}")
                }
                DropdownMenu(
                    expanded = menu,
                    onDismissRequest = { menu = false },
                    // A popup: a semantics root of its own.
                    modifier = Modifier.semantics { testTagsAsResourceId = true },
                ) {
                    DropdownMenuItem(
                        text = { Text("Remove") },
                        onClick = {
                            menu = false
                            onRemove()
                        },
                        modifier = Modifier.testTag("remove"),
                    )
                }
            }
        },
        modifier = Modifier
            .testTag("app:${app.host}")
            .combinedClickable(onClick = onOpen, onLongClick = { menu = true }),
    )
}

/** A placeholder icon: the name's initial on a colour from the endpoint id. */
@Composable
fun Monogram(app: SavedApp, size: Dp = 40.dp) {
    val hue = (app.endpointId.hashCode().toUInt() % 360u).toFloat()
    Box(
        Modifier.size(size).clip(CircleShape).background(Color.hsl(hue, 0.45f, 0.45f)),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            app.name.take(1).uppercase(),
            color = Color.White,
            style = if (size > 48.dp) MaterialTheme.typography.displaySmall else MaterialTheme.typography.titleMedium,
        )
    }
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun PasteDialog(step: Step.Paste, model: HomeModel) {
    AlertDialog(
        onDismissRequest = model::dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        title = { Text("Add an app") },
        text = {
            OutlinedTextField(
                value = step.text,
                onValueChange = model::edit,
                label = { Text("Link or ticket") },
                placeholder = { Text("kith://add?ticket=…") },
                isError = step.error != null,
                supportingText = step.error?.let { { Text(it, Modifier.testTag("add_error")) } },
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Done),
                maxLines = 4,
                modifier = Modifier.fillMaxWidth().testTag("paste_field"),
            )
        },
        confirmButton = {
            TextButton(
                onClick = { model.submit(step.text) },
                enabled = step.text.isNotBlank(),
                modifier = Modifier.testTag("paste_next"),
            ) { Text("Next") }
        },
        dismissButton = { TextButton(onClick = model::dismiss) { Text("Cancel") } },
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun ConfirmDialog(step: Step.Confirm, model: HomeModel) {
    AlertDialog(
        onDismissRequest = model::dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("confirm_dialog"),
        title = { Text(if (step.saved) "Pair ${step.name} again?" else "Add this app?") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text("Fingerprint  ", style = MaterialTheme.typography.bodyMedium)
                    Text(
                        fingerprint(step.info.endpointId),
                        fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.testTag("fingerprint"),
                    )
                }
                Text(
                    when {
                        step.saved -> "Has an invite: this phone will pair with the server again."
                        step.info.hasInvite -> "Has an invite: this phone will pair with the server."
                        else -> "No invite: works if the server is open, or already knows this phone."
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.testTag("invite_info"),
                )
                if (!step.info.hasInvite) ProbeInfo(step.probe)
                OutlinedTextField(
                    value = step.name,
                    onValueChange = model::rename,
                    label = { Text("Name") },
                    singleLine = true,
                    enabled = !step.adding && !step.saved,
                    modifier = Modifier.fillMaxWidth().testTag("name_field"),
                )
                if (step.adding) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(20.dp).testTag("add_progress"), strokeWidth = 2.dp)
                        Text(
                            if (step.info.hasInvite) "  Pairing…" else "  Adding…",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }
                step.error?.let {
                    Text(
                        it,
                        color = MaterialTheme.colorScheme.error,
                        style = MaterialTheme.typography.bodyMedium,
                        modifier = Modifier.testTag("add_error"),
                    )
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = model::confirm,
                enabled = !step.adding,
                modifier = Modifier.testTag("confirm_add"),
            ) { Text(if (step.error != null) "Try again" else "Add") }
        },
        dismissButton = {
            TextButton(onClick = model::dismiss, enabled = !step.adding) { Text("Cancel") }
        },
    )
}

/** What probing the server found, for adding without an invite. */
@Composable
private fun ProbeInfo(probe: ProbeResult?) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        if (probe == null) {
            CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
            Spacer(Modifier.width(8.dp))
        }
        Text(
            when (probe) {
                null -> "Checking the server…"
                ProbeResult.Reachable -> "The server answered: this phone can use it."
                ProbeResult.NotPaired ->
                    "The server answered, but doesn't know this phone. Ask for an invite link to use it."
                is ProbeResult.Unreachable ->
                    "No answer from the server (${probe.reason}). It may just be offline: you can add it anyway."
            },
            style = MaterialTheme.typography.bodyMedium,
            color = when (probe) {
                ProbeResult.Reachable -> MaterialTheme.colorScheme.primary
                null -> MaterialTheme.colorScheme.onSurfaceVariant
                else -> MaterialTheme.colorScheme.error
            },
            modifier = Modifier.testTag("probe_result"),
        )
    }
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun RemoveDialog(app: SavedApp, model: HomeModel) {
    AlertDialog(
        onDismissRequest = { model.removing = null },
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        title = { Text("Remove ${app.name}?") },
        text = {
            Text("Its data on this phone (storage, cookies, cache) is deleted.")
        },
        confirmButton = {
            TextButton(onClick = { model.remove(app) }, modifier = Modifier.testTag("confirm_remove")) {
                Text("Remove")
            }
        },
        dismissButton = { TextButton(onClick = { model.removing = null }) { Text("Cancel") } },
    )
}

@Composable
fun KithTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    val colors = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S ->
            if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        dark -> darkColorScheme()
        else -> lightColorScheme()
    }
    MaterialTheme(colorScheme = colors, content = content)
}
