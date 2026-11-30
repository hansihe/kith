package com.bukholm.kith

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.ExperimentalFoundationApi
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
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.bukholm.kith.HomeModel.Step
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.ProbeResult

/**
 * The launcher: the list of saved apps, and adding apps from a pasted link
 * or a `kith://add` link (a QR code scanned by the system camera opens
 * one). One instance (`singleTask`); app windows run in their own tasks.
 *
 * Test tags double as resource ids, for e2e/check.py's UI check.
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
                LaunchedEffect(Unit) { model.open.collect { AppActivity.open(context, it.app, reload = it.reload) } }
                val apps by Kith.apps.collectAsStateWithLifecycle()
                HomeScreen(apps, model, onOpen = { app, status -> AppActivity.open(this, app, status) })
            }
        }
    }

    /** The list shows each app's status: dial the unreachable ones now, rather than show old news. */
    override fun onStart() {
        super.onStart()
        Kith.retryUnreachable()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    private fun handle(intent: Intent) {
        val data = intent.data
        // A .kith file. (file:// only from check.py, in debug builds.)
        if (intent.action == Intent.ACTION_VIEW && data != null &&
            (data.scheme == "content" || (data.scheme == "file" && DebugHooks.FILE_BUNDLES))
        ) {
            Log.i(TAG, "BUNDLE_OPEN ${intent.type}")
            return model.openBundle(applicationContext, data)
        }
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
        const val ACTION_ADD = "com.bukholm.kith.ADD"
        const val EXTRA_LINK = "link"
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class)
@Composable
internal fun HomeScreen(apps: List<SavedApp>?, model: HomeModel, onOpen: (SavedApp, status: Boolean) -> Unit) {
    Scaffold(
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        topBar = { TopAppBar(title = { Text("Kith") }, actions = { HomeMenu(apps.orEmpty()) }) },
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
                else -> {
                    val states by Kith.states.collectAsStateWithLifecycle()
                    val signed by Kith.signed.collectAsStateWithLifecycle()
                    val now = rememberNow()
                    LazyColumn(Modifier.fillMaxSize().testTag("app_list")) {
                        items(apps, key = { it.host }) { app ->
                            AppRow(
                                app,
                                if (app.signed) {
                                    signed[app.host]?.listText(now)
                                } else {
                                    AppConnection(states[app.host], app.lastSeenMs).listText(now)
                                },
                                onOpen = { onOpen(app, false) },
                                onConnection = { onOpen(app, true) },
                                show = { model.dialog = it },
                            )
                        }
                    }
                }
            }
        }
    }

    when (val step = model.step) {
        is Step.Paste -> PasteDialog(step, model)
        Step.Reading -> ReadingDialog(model)
        is Step.Failed -> FailedDialog(step, model)
        is Step.Confirm -> ConfirmDialog(step, model)
        null -> {}
    }
    AppDialogHost(model.dialog, dismiss = { model.dialog = null }, show = { model.dialog = it })
}

/** The list's own menu (⋮ in the bar): About Kith. */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun HomeMenu(apps: List<SavedApp>) {
    val context = LocalContext.current
    var menu by remember { mutableStateOf(false) }
    Box {
        IconButton(onClick = { menu = true }, modifier = Modifier.testTag("home_menu")) {
            Icon(Icons.Filled.MoreVert, contentDescription = "More")
        }
        DropdownMenu(
            expanded = menu,
            onDismissRequest = { menu = false },
            modifier = Modifier.semantics { testTagsAsResourceId = true },
        ) {
            if (apps.any { it.signed }) {
                DropdownMenuItem(
                    text = { Text("Check for updates") },
                    onClick = {
                        menu = false
                        Kith.checkAllUpdatesAndSay(context)
                    },
                    modifier = Modifier.testTag("menu_check_all"),
                )
            }
            DropdownMenuItem(
                text = { Text("About Kith") },
                onClick = {
                    menu = false
                    context.startActivity(Intent(context, AboutActivity::class.java))
                },
                modifier = Modifier.testTag("menu_about"),
            )
        }
    }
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
                "its link. Whoever runs the app can make one for you (kith serve invite). " +
                "An app's .kith file adds it too: open it with Kith.",
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/**
 * One app on the list: icon, name, [status] (connected, offline, not
 * paired, last seen; see [AppConnection.listText]) and fingerprint, and
 * its menu (⋮ and long-press).
 */
@OptIn(ExperimentalFoundationApi::class, ExperimentalComposeUiApi::class)
@Composable
private fun AppRow(
    app: SavedApp,
    status: String?,
    onOpen: () -> Unit,
    onConnection: () -> Unit,
    show: (AppDialog) -> Unit,
) {
    var menu by remember { mutableStateOf(false) }
    ListItem(
        headlineContent = { Text(app.label) },
        supportingContent = {
            Column {
                if (status != null) Text(status, modifier = Modifier.testTag("status:${app.host}"))
                Text(app.fingerprint, fontFamily = FontFamily.Monospace)
            }
        },
        leadingContent = { AppIcon(app) },
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        trailingContent = {
            Box {
                IconButton(onClick = { menu = true }, modifier = Modifier.testTag("menu:${app.host}")) {
                    Icon(Icons.Filled.MoreVert, contentDescription = "More for ${app.label}")
                }
                DropdownMenu(
                    expanded = menu,
                    onDismissRequest = { menu = false },
                    // A popup: a semantics root of its own.
                    modifier = Modifier.semantics { testTagsAsResourceId = true },
                ) {
                    AppMenuItems(app, close = { menu = false }, show = show, onConnection = onConnection)
                }
            }
        },
        modifier = Modifier
            .testTag("app:${app.host}")
            .combinedClickable(onClick = onOpen, onLongClick = { menu = true }),
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun PasteDialog(step: Step.Paste, model: HomeModel) {
    val context = LocalContext.current
    // Any type: providers rarely know .kith files' type.
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        uri?.let { model.openBundle(context.applicationContext, it) }
    }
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
        dismissButton = {
            Row {
                TextButton(
                    onClick = { pick.launch(arrayOf("*/*")) },
                    modifier = Modifier.testTag("pick_file"),
                ) { Text("Open file") }
                TextButton(onClick = model::dismiss) { Text("Cancel") }
            }
        },
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun ReadingDialog(model: HomeModel) {
    AlertDialog(
        onDismissRequest = model::dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("reading_dialog"),
        title = { Text("Add an app") },
        text = {
            Row(verticalAlignment = Alignment.CenterVertically) {
                CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
                Text("  Reading the file…", style = MaterialTheme.typography.bodyMedium)
            }
        },
        confirmButton = { TextButton(onClick = model::dismiss) { Text("Cancel") } },
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun FailedDialog(step: Step.Failed, model: HomeModel) {
    AlertDialog(
        onDismissRequest = model::dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("failed_dialog"),
        title = { Text("Can't add this file") },
        text = { Text(step.message, Modifier.testTag("add_error")) },
        confirmButton = { TextButton(onClick = model::dismiss) { Text("OK") } },
    )
}

@OptIn(ExperimentalComposeUiApi::class)
@Composable
private fun ConfirmDialog(step: Step.Confirm, model: HomeModel) {
    AlertDialog(
        onDismissRequest = model::dismiss,
        modifier = Modifier.semantics { testTagsAsResourceId = true }.testTag("confirm_dialog"),
        title = {
            Text(
                when {
                    (step.bundle != null || step.newSource) && step.saved -> "Update ${step.name}?"
                    step.saved -> "Pair ${step.name} again?"
                    else -> "Add this app?"
                },
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text("Fingerprint  ", style = MaterialTheme.typography.bodyMedium)
                    Text(
                        step.info.fingerprint,
                        fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.testTag("fingerprint"),
                    )
                }
                val source = step.info.source
                val bundle = step.bundle
                Text(
                    when {
                        step.newSource && step.info.shared ->
                            "Updates this app from the computer sharing it, which becomes where it gets " +
                                "updates. A newer version is used from the app's next page load."
                        step.info.shared ->
                            "A signed app, shared from a computer. Its files come from that computer and " +
                                "are checked against the publisher's signature, then kept on this phone. It " +
                                "gets updates when the computer shares a newer version."
                        step.newSource && source != null ->
                            "Gets this app from ${Uri.parse(source).host} from now on, if it has the app " +
                                "signed by the same key, in this version or newer. A newer version there is " +
                                "used from the app's next page load."
                        bundle?.installed != null ->
                            "Version ${bundle.version} of this app, from a file. This phone has version " +
                                "${bundle.installed}; the new one is used from the app's next page load."
                        bundle != null ->
                            "A signed app from a file: version ${bundle.version}, ${bundle.files} files. " +
                                "They are checked against the publisher's signature, then kept on this " +
                                "phone. It updates when you open a newer file of it."
                        source != null ->
                            "A signed app. Its files come from ${Uri.parse(source).host} and are checked " +
                                "against the publisher's signature, then kept on this phone."
                        step.saved -> "Has an invite: this phone will pair with the server again."
                        step.info.hasInvite -> "Has an invite: this phone will pair with the server."
                        else -> "No invite: works if the server is open, or already knows this phone."
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.testTag("invite_info"),
                )
                if (!step.info.hasInvite && !step.info.signed) ProbeInfo(step.probe)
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
                            when {
                                step.info.hasInvite -> "  Pairing…"
                                step.info.signed -> "  Installing…"
                                else -> "  Adding…"
                            },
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
            // Links and files can arrive while this shows (from a page or
            // another app) and replace what it asks about.
            val armed = rememberArmed(Triple(step.link, step.newSource, step.bundle?.path))
            TextButton(
                onClick = model::confirm,
                enabled = !step.adding && armed,
                modifier = Modifier.testTag("confirm_add"),
            ) {
                Text(
                    when {
                        step.error != null -> "Try again"
                        (step.bundle != null || step.newSource) && step.saved -> "Update"
                        else -> "Add"
                    },
                )
            }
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
