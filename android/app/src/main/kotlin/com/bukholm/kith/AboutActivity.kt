package com.bukholm.kith

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoView

/**
 * About Kith: the version, Kith's licence and source, and the open source
 * licences of what the app is built from (assets/licenses/, written by
 * scripts/update-licenses.sh), plus the browser engine's own list
 * (about:license in a GeckoView).
 *
 * Test tags (e2e/check.py): about_version, about_source, about_license,
 * about_licences, about_engine, licence_list, licence_detail.
 */
class AboutActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        Kith.start(this)
        setContent { KithTheme { AboutScreens(close = ::finish) } }
    }
}

/** One component in the notices: something the app includes, and its licence. */
data class Component(
    val name: String,
    val version: String?,
    val license: String?,
    val url: String?,
    val source: String?,
    /** Maven coordinates, for Android libraries. */
    val artifact: String?,
    val note: String?,
    /** Keys of its licence texts and notices ([Notices.titles]). */
    val texts: List<String>,
)

/** assets/licenses/index.json. */
class Notices(val app: Component, val sections: List<Pair<String, List<Component>>>, val titles: Map<String, String>) {
    val count get() = sections.sumOf { it.second.size }

    companion object {
        private const val DIR = "licenses"

        fun load(context: Context): Notices {
            val index = JSONObject(context.assets.open("$DIR/index.json").bufferedReader().use { it.readText() })
            val sections = index.getJSONArray("sections").let { array ->
                (0 until array.length()).map { i ->
                    val section = array.getJSONObject(i)
                    val components = section.getJSONArray("components")
                    section.getString("title") to (0 until components.length()).map { component(components.getJSONObject(it)) }
                }
            }
            val titles = index.getJSONObject("texts").let { texts -> texts.keys().asSequence().associateWith { texts.getString(it) } }
            return Notices(component(index.getJSONObject("app")), sections, titles)
        }

        fun text(context: Context, key: String): String =
            context.assets.open("$DIR/texts/$key.txt").bufferedReader().use { it.readText() }

        private fun component(json: JSONObject): Component {
            fun opt(name: String) = json.optString(name).takeIf { it.isNotEmpty() }
            val texts = json.optJSONArray("texts")
            return Component(
                name = json.getString("name"),
                version = opt("version"),
                license = opt("license"),
                url = opt("url"),
                source = opt("source"),
                artifact = opt("artifact"),
                note = opt("note"),
                texts = (0 until (texts?.length() ?: 0)).map { texts!!.getString(it) },
            )
        }
    }
}

/** The pages, as a back stack of routes: about, licences, app, engine, and "c/<section>/<index>". */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class)
@Composable
private fun AboutScreens(close: () -> Unit) {
    val context = LocalContext.current
    var stack by rememberSaveable { mutableStateOf(listOf("about")) }
    val notices by produceState<Notices?>(null) { value = withContext(Dispatchers.IO) { Notices.load(context) } }
    val route = stack.last()
    val back = { if (stack.size > 1) stack = stack.dropLast(1) else close() }
    val open = { next: String -> stack = stack + next }
    BackHandler(enabled = stack.size > 1) { back() }

    val component = notices?.let { n ->
        when {
            route == "app" -> n.app
            route.startsWith("c/") -> route.split("/").let { (_, s, i) -> n.sections[s.toInt()].second[i.toInt()] }
            else -> null
        }
    }
    Scaffold(
        modifier = Modifier.semantics { testTagsAsResourceId = true },
        topBar = {
            TopAppBar(
                title = {
                    Text(
                        when (route) {
                            "about" -> "About Kith"
                            "licences" -> "Open source licences"
                            "engine" -> "Browser engine licences"
                            else -> component?.name.orEmpty()
                        },
                    )
                },
                navigationIcon = {
                    IconButton(onClick = back) { Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back") }
                },
            )
        },
    ) { padding ->
        Box(Modifier.fillMaxSize().padding(padding)) {
            val loaded = notices
            when {
                route == "engine" -> EnginePage()
                loaded == null -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                route == "about" -> AboutPage(loaded, open)
                route == "licences" -> LicenceList(loaded, open)
                component != null -> ComponentPage(component, loaded)
            }
        }
    }
}

@Composable
private fun AboutPage(notices: Notices, open: (String) -> Unit) {
    val context = LocalContext.current
    val app = notices.app
    Column(Modifier.fillMaxSize()) {
        Column(Modifier.padding(horizontal = 16.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text("Kith", style = MaterialTheme.typography.headlineSmall)
            Text(
                "Version ${versionName(context)}",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.testTag("about_version"),
            )
            Text(
                "Web apps over iroh, in GeckoView.",
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        Item("Source code", app.source?.removePrefix("https://"), "about_source") { app.source?.let { openLink(context, it) } }
        Item("Licence", "${app.license}, at your option", "about_license") { open("app") }
        Item("Open source licences", "What Kith is built from: ${notices.count} components", "about_licences") {
            open("licences")
        }
        Item("Browser engine licences", "What GeckoView is built from (about:license)", "about_engine") { open("engine") }
    }
}

@Composable
private fun Item(title: String, detail: String?, tag: String, onClick: () -> Unit) {
    ListItem(
        headlineContent = { Text(title) },
        supportingContent = detail?.let { { Text(it) } },
        modifier = Modifier.testTag(tag).clickable(onClick = onClick),
    )
}

@Composable
private fun LicenceList(notices: Notices, open: (String) -> Unit) {
    LazyColumn(Modifier.fillMaxSize().testTag("licence_list")) {
        notices.sections.forEachIndexed { s, (title, components) ->
            item(key = "s$s") {
                Text(
                    title,
                    style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.primary,
                    modifier = Modifier.padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp),
                )
            }
            itemsIndexed(components, key = { i, _ -> "c/$s/$i" }) { i, component ->
                ListItem(
                    headlineContent = { Text(component.name) },
                    supportingContent = {
                        Text(listOfNotNull(component.version, component.license).joinToString(" · ").ifEmpty { "Licence text" })
                    },
                    modifier = Modifier.clickable { open("c/$s/$i") },
                )
            }
        }
    }
}

/** A component's details, then its licence texts and notices in full. */
@Composable
private fun ComponentPage(component: Component, notices: Notices) {
    val context = LocalContext.current
    val texts by produceState<List<Pair<String, String>>?>(null, component) {
        value = withContext(Dispatchers.IO) {
            component.texts.map { (notices.titles[it] ?: it) to Notices.text(context, it) }
        }
    }
    LazyColumn(
        Modifier.fillMaxSize().testTag("licence_detail"),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        item {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                component.version?.let { InfoRow("Version", it) }
                component.license?.let { InfoRow("Licence", it) }
                component.artifact?.let { InfoRow("Artifact", it) }
                component.url?.let { Link("Website", it) }
                component.source?.let { Link("Source code", it) }
                component.note?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
            }
        }
        val loaded = texts ?: return@LazyColumn
        loaded.forEachIndexed { t, (title, text) ->
            item(key = "t$t") {
                Column {
                    HorizontalDivider(Modifier.padding(vertical = 8.dp))
                    Text(title, style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.Bold)
                }
            }
            // Paragraph by paragraph: some texts are long.
            items(paragraphs(text)) { paragraph ->
                Text(paragraph, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

@Composable
private fun Link(label: String, url: String) {
    val context = LocalContext.current
    Box(Modifier.clickable { openLink(context, url) }) {
        InfoRow(label, url)
    }
}

/**
 * GeckoView's own list of the libraries Firefox is built from, about:license
 * (in the engine's omni.ja, so it always matches the engine).
 */
@Composable
private fun EnginePage() {
    val context = LocalContext.current
    val session = remember {
        GeckoSession().apply {
            open(Engine.runtime(context))
            loadUri("about:license")
        }
    }
    DisposableEffect(session) { onDispose { session.close() } }
    AndroidView(
        factory = { GeckoView(it).apply { setSession(session) } },
        onRelease = { it.releaseSession() },
        modifier = Modifier.fillMaxSize().testTag("engine_licences"),
    )
}

/**
 * Splits a licence text into paragraphs, joining a paragraph's lines where
 * they're only wrapped prose: the texts are wrapped for 80 columns, which
 * a phone wraps again. Indented lines, lists and rules stay as they are.
 */
private fun paragraphs(text: String): List<String> =
    text.trimEnd().split(Regex("\n\\s*\n")).map { paragraph ->
        val lines = paragraph.trimEnd().lines()
        val indent = lines.filter { it.isNotBlank() }.minOfOrNull { it.length - it.trimStart().length } ?: 0
        val body = lines.map { it.drop(indent) }
        val laidOut = body.drop(1).any { it.isEmpty() || it[0].isWhitespace() || LIST_ITEM.matches(it) } ||
            body.any { "---" in it || "===" in it || "***" in it }
        if (laidOut) body.joinToString("\n") else body.joinToString(" ") { it.trim() }
    }

private val LIST_ITEM = Regex("""^([-*•+]|\d+[.)]|\([0-9a-zA-Z]+\))\s.*""")

private fun openLink(context: Context, url: String) {
    try {
        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)).addCategory(Intent.CATEGORY_BROWSABLE))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(context, "No app can open this link.", Toast.LENGTH_SHORT).show()
    }
}

private fun versionName(context: Context): String {
    val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        context.packageManager.getPackageInfo(context.packageName, PackageManager.PackageInfoFlags.of(0))
    } else {
        @Suppress("DEPRECATION")
        context.packageManager.getPackageInfo(context.packageName, 0)
    }
    return info.versionName.orEmpty()
}
