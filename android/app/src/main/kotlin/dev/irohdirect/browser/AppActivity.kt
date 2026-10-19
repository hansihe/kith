package dev.irohdirect.browser

import android.app.ActivityManager
import android.app.ActivityManager.TaskDescription
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import org.mozilla.geckoview.AllowOrDeny
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.NavigationDelegate.LoadRequest
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError
import uniffi.tunnel_ffi.ConnectionState

/**
 * One app's window: a GeckoSession on the app's start URL (the cached
 * manifest's start_url, else `http://<host>/`), in its own task
 * (`documentLaunchMode="intoExisting"` keyed by the intent's data URI, so
 * opening the app again, from the list or a shortcut, returns to this task).
 *
 * The window never leaves the app's origin: links to other sites open in
 * the default browser, links to another saved app open that app, and an
 * unknown `.alt` host offers to add it.
 *
 * Its chrome ([Chrome], [AppWindowFrame]) follows the app's entry on the
 * list as it changes: the manifest Gecko reports (passed on to
 * [Kith.manifestSeen]) and the user's "Show navigation bar", without
 * reloading the page. So do the orientation, the task's label, icon and
 * colour in Recents, and [name].
 *
 * System back goes back in the page's history; at its start it shows the
 * app list (this task stays in Recents).
 *
 * When the main document fails to load, a native offline screen replaces
 * Gecko's error page: it says why (unreachable or not paired, as the
 * tunnel knows already, or the page itself failed) and dials again with
 * backoff ([Kith.retry]), at once on a network change, on returning to the
 * foreground and on Retry. Pages
 * a service worker serves never fail that way, so they aren't held up.
 *
 * A window for an app that isn't on the list shows the removed screen
 * instead; removing the app while its window is open closes the window.
 *
 * Web dialogs come from [WebPrompts]; the app's menu from [AppMenuItems].
 */
class AppActivity : ComponentActivity() {
    private lateinit var host: String

    /** The app as it is on the list now (null: it isn't, see [showRemoved]). */
    private var app by mutableStateOf<SavedApp?>(null)

    /** The app's name (its label, following changes), e.g. for web dialogs. */
    var name by mutableStateOf("")
        private set

    private lateinit var session: GeckoSession
    private lateinit var prompts: WebPrompts
    private var chrome by mutableStateOf(Chrome.PLAIN)
    private var canGoBack by mutableStateOf(false)
    private var canGoForward by mutableStateOf(false)
    private var pageTitle by mutableStateOf<String?>(null)
    private var painted by mutableStateOf(false)
    /** A dialog from the bar's menu. */
    private var dialog by mutableStateOf<AppDialog?>(null)

    /** Why the app's page didn't load; null while it isn't shown. */
    private var offline by mutableStateOf<Offline?>(null)
    private var recovery: Job? = null
    /** Try again now (and start over with the shortest delay). */
    private val wake = Channel<Unit>(Channel.CONFLATED)
    /** A load started by [recover] failed. */
    private val loadFailed = Channel<String>(Channel.CONFLATED)
    private var startedOnce = false

    /** What the task description shows now (label, icons, colour), and the job setting it. */
    private var taskShown: Any? = null
    private var taskJob: Job? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        Kith.start(this)
        val host = intent.data?.host
        if (host == null) {
            finishAndRemoveTask()
            return
        }
        this.host = host
        // Kith.start loaded the list synchronously, so this is the saved app
        // (with its cached manifest) even when a shortcut starts a cold
        // process: the first frame has the right chrome.
        val app = Kith.find(host)
        if (app == null) {
            showRemoved()
            return
        }
        this.app = app
        name = app.label
        applyChrome(app, "cache")
        updateTask(app)
        Kith.opened(host)
        prompts = WebPrompts(this, appName = { name }, isSameOrigin = { isSameOrigin(Uri.parse(it)) })

        session = GeckoSession().apply {
            progressDelegate = LoggingProgressDelegate { success -> if (success) loaded() }
            contentDelegate = object : LoggingContentDelegate(onTitle = { pageTitle = it }) {
                override fun onFirstContentfulPaint(session: GeckoSession) {
                    painted = true
                }

                override fun onWebAppManifest(session: GeckoSession, manifest: JSONObject) {
                    manifestSeen(manifest)
                }
            }
            navigationDelegate = Navigation()
            promptDelegate = prompts
            open(Engine.runtime(this@AppActivity))
        }
        val view = GeckoView(this).apply { setSession(this@AppActivity.session) }

        setContent {
            KithTheme {
                val app = this.app ?: return@KithTheme
                val chrome = chrome
                @OptIn(ExperimentalComposeUiApi::class)
                Box(Modifier.fillMaxSize().semantics { testTagsAsResourceId = true }) {
                    AppWindowFrame(
                        chrome,
                        window,
                        bar = {
                            val title = pageTitle?.takeIf { it.isNotBlank() && offline == null } ?: app.label
                            ChromeBar(
                                BarState(title, canGoBack, canGoForward),
                                onBack = ::back,
                                onForward = ::forward,
                                onReload = { reload("bar") },
                            ) { close ->
                                ReloadMenuItem(close) { reload("menu") }
                                AppMenuItems(app, close, show = { dialog = it })
                            }
                        },
                    ) {
                        AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
                        val offline = offline
                        when {
                            offline != null -> OfflineScreen(offline, app, chrome, onRetry = ::retry, onAddInvite = ::addInvite)
                            !painted -> ConnectingScreen(app, chrome, CONNECTING_DELAY_MS)
                        }
                    }
                }
                prompts.Dialogs()
                AppDialogHost(dialog, dismiss = { dialog = null }, onCleared = { reload("cleared") })
            }
        }

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (canGoBack) session.goBack() else showList()
            }
        })

        lifecycleScope.launch {
            Kith.apps.collect { apps ->
                val now = apps?.find { it.host == host }
                if (apps != null && now == null) {
                    // Removed from the list (in another window): close.
                    finishAndRemoveTask()
                    return@collect
                }
                if (now != null) appChanged(now)
            }
        }
        lifecycleScope.launch {
            InAppTunnel.networkChanges.collect {
                if (offline != null) {
                    Log.i(TAG, "OFFLINE_RETRY $host network change")
                    wake.trySend(Unit)
                }
            }
        }
        // The manifest's start_url (validated: same origin) if it's cached.
        val start = app.startUrl
        lifecycleScope.launch {
            if (!Kith.awaitReady(host)) Log.w(TAG, "$host not ready; loading anyway (fails closed)")
            Log.i(TAG, "APP_WINDOW_LOAD $host $start")
            session.loadUri(start)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        // Brought back from the list or a shortcut.
        if (::host.isInitialized && app != null) Kith.opened(host)
    }

    /** The app's entry changed (manifest, override, name, icons): follow it, without a reload. */
    private fun appChanged(now: SavedApp) {
        val before = app
        if (now == before) return
        app = now
        name = now.label
        if (Chrome.of(now) != chrome) {
            applyChrome(now, if (before != null && before.showBar != now.showBar) "override" else "manifest")
        }
        updateTask(now)
    }

    /** Shows [app]'s chrome (the frame animates to it) and its orientation. */
    private fun applyChrome(app: SavedApp, source: String) {
        val next = Chrome.of(app)
        chrome = next
        if (requestedOrientation != next.orientation) requestedOrientation = next.orientation
        Log.i(
            TAG,
            "CHROME host=$host display=${next.display.value} bar=${next.bar} source=$source " +
                "fullscreen=${next.immersive} theme=${next.themeColor?.let(::colorString) ?: "none"} " +
                "orientation=${app.manifest?.orientation ?: "none"}",
        )
    }

    /**
     * The task's card in Recents: label, icon (the manifest's, else the
     * generated one) and theme colour. Only when one of them changed.
     */
    private fun updateTask(app: SavedApp) {
        val color = app.manifest?.themeColor
        val shown = listOf(app.label, app.manifest?.icon?.file, app.manifest?.maskable?.file, color)
        if (shown == taskShown) return
        taskShown = shown
        taskJob?.cancel()
        taskJob = lifecycleScope.launch {
            val size = getSystemService(ActivityManager::class.java).launcherLargeIconSize
            val icon = withContext(Dispatchers.IO) { AppIcons.manifestBitmap(this@AppActivity, app, size) }
            val bitmap = icon ?: AppIcons.generated(app.label, app.endpointId, size, adaptive = false)
            setTaskDescription(taskDescription(app.label, bitmap, color))
            Log.i(TAG, "TASK_DESCRIPTION host=$host label=${app.label} icon=${if (icon != null) "manifest" else "generated"}")
        }
    }

    /**
     * A window for an app that isn't on the list: the removed screen, no
     * session. If the app is added again meanwhile, this becomes its window.
     */
    private fun showRemoved() {
        Log.i(TAG, "APP_REMOVED_SCREEN host=$host")
        setTaskDescription(taskDescription("Removed app", null, null))
        val close = {
            showList()
            finishAndRemoveTask()
        }
        setContent {
            KithTheme {
                @OptIn(ExperimentalComposeUiApi::class)
                Box(
                    Modifier
                        .fillMaxSize()
                        .background(MaterialTheme.colorScheme.background)
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .semantics { testTagsAsResourceId = true },
                ) {
                    RemovedScreen(onOpenList = close)
                }
            }
        }
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = close()
        })
        lifecycleScope.launch {
            Kith.apps.first { apps -> apps?.any { it.host == host } == true }
            Log.i(TAG, "APP_READDED host=$host")
            recreate()
        }
    }

    /**
     * Gecko processed the manifest of a page in this window. Only this
     * app's own manifest counts (its start_url on this origin).
     */
    private fun manifestSeen(json: JSONObject) {
        Log.i(TAG, "GECKO_MANIFEST host=$host ${json.toString().take(1500)}")
        val manifest = AppManifest.fromGecko(json, host)
        if (manifest == null) {
            Log.w(TAG, "MANIFEST_IGNORED host=$host start_url=${json.optString("start_url").take(200)}")
            return
        }
        Kith.manifestSeen(host, manifest)
    }

    override fun onStart() {
        super.onStart()
        if (startedOnce && offline != null) {
            Log.i(TAG, "OFFLINE_RETRY $host foreground")
            wake.trySend(Unit)
        }
        startedOnce = true
    }

    private fun isSameOrigin(uri: Uri) =
        uri.scheme == "http" && uri.host == host && (uri.port == -1 || uri.port == 80)

    private fun back() {
        Log.i(TAG, "BAR_ACTION host=$host action=back")
        session.goBack()
    }

    private fun forward() {
        Log.i(TAG, "BAR_ACTION host=$host action=forward")
        session.goForward()
    }

    /** Reload from the bar or its menu; on the offline screen, try again now. */
    private fun reload(via: String) {
        Log.i(TAG, "BAR_ACTION host=$host action=reload via=$via")
        if (offline != null) wake.trySend(Unit) else session.reload()
    }

    /** A page of the app finished loading. */
    private fun loaded() {
        if (offline == null) return
        Log.i(TAG, "OFFLINE_RECOVERED $host")
        recovery?.cancel()
        recovery = null
        offline = null
    }

    /** The app's main document failed to load: show why, and keep trying. */
    private fun mainDocumentFailed(uri: String, detail: String) {
        if (recovery?.isActive == true) {
            loadFailed.trySend(detail)
            return
        }
        Log.i(TAG, "OFFLINE_SHOWN $host $detail")
        offline = Offline(Offline.Status.Unknown, uri)
        recovery = lifecycleScope.launch { recover() }
    }

    /**
     * Shows what the tunnel knows about the server at once (a load that
     * failed fast, or the dial that failed it). Then dials it ([Kith.retry]);
     * if it answers, loads the page again (which ends this through
     * [loaded]). Otherwise waits 2 s, doubling up to 30 s, or until [wake].
     */
    private suspend fun recover() {
        var backoff = FIRST_RETRY_MS
        var known = Kith.state(host)?.connection
            ?.takeIf { it is ConnectionState.Unreachable || it is ConnectionState.NotPaired }
        while (true) {
            val uri = offline?.uri ?: return
            offline = offline?.copy(checking = true, retryAt = null)
            val connection = known ?: try {
                Kith.retry(host).connection
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                ConnectionState.Unreachable(0, Kith.describe(e))
            }
            known = null
            val status = when (connection) {
                is ConnectionState.Connected -> {
                    Log.i(TAG, "OFFLINE_RELOAD $host")
                    loadFailed.tryReceive() // conflated: drops a stale failure
                    session.loadUri(uri)
                    // Success ends this coroutine (see loaded()).
                    val detail = withTimeoutOrNull(LOAD_TIMEOUT_MS) { loadFailed.receive() } ?: "no answer"
                    Offline.Status.LoadFailed(detail)
                }
                is ConnectionState.NotPaired -> Offline.Status.NotPaired
                is ConnectionState.Unreachable -> Offline.Status.Unreachable(connection.error)
                // Not after a finished attempt.
                ConnectionState.Idle, ConnectionState.Connecting -> Offline.Status.Unreachable("no answer")
            }
            Log.i(TAG, "OFFLINE_STATE $host $status retry_in_ms=$backoff")
            offline = offline?.copy(status = status, checking = false, retryAt = SystemClock.elapsedRealtime() + backoff)
            backoff = if (withTimeoutOrNull(backoff) { wake.receive() } != null) {
                FIRST_RETRY_MS
            } else {
                minOf(backoff * 2, MAX_RETRY_MS)
            }
        }
    }

    /** The offline screen's Retry. */
    private fun retry() {
        Log.i(TAG, "OFFLINE_RETRY $host button")
        wake.trySend(Unit)
    }

    /** The list's paste field, for a new invite link. */
    private fun addInvite() {
        startActivity(
            Intent(this, HomeActivity::class.java)
                .setAction(HomeActivity.ACTION_ADD)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }

    private fun showList() {
        startActivity(Intent(this, HomeActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }

    override fun onDestroy() {
        if (::prompts.isInitialized) prompts.dismissAll()
        if (::session.isInitialized) session.close()
        super.onDestroy()
    }

    private inner class Navigation : GeckoSession.NavigationDelegate {
        override fun onCanGoBack(session: GeckoSession, canGoBack: Boolean) {
            this@AppActivity.canGoBack = canGoBack
        }

        override fun onCanGoForward(session: GeckoSession, canGoForward: Boolean) {
            this@AppActivity.canGoForward = canGoForward
        }

        /** Top-level loads only. */
        override fun onLoadError(session: GeckoSession, uri: String?, error: WebRequestError): GeckoResult<String>? {
            Log.w(TAG, "LOAD_ERROR uri=$uri category=${error.category} code=${error.code}")
            painted = true
            if (uri != null && isSameOrigin(Uri.parse(uri))) {
                mainDocumentFailed(uri, "error ${error.category}/${error.code}")
            }
            // Gecko's error page stays underneath the offline screen.
            return null
        }

        /** Top-level loads only (frames have their own callback). */
        override fun onLoadRequest(session: GeckoSession, request: LoadRequest): GeckoResult<AllowOrDeny> {
            val uri = Uri.parse(request.uri)
            val sameOrigin = isSameOrigin(uri)
            return when {
                sameOrigin && request.target == GeckoSession.NavigationDelegate.TARGET_WINDOW_NEW -> {
                    // One window per app: open it here.
                    session.loadUri(request.uri)
                    AllowOrDeny.DENY
                }
                sameOrigin || uri.scheme in setOf("about", "data", "blob") -> AllowOrDeny.ALLOW
                else -> {
                    leave(uri)
                    AllowOrDeny.DENY
                }
            }.let { GeckoResult.fromValue(it) }
        }
    }

    /** A link off the app's origin. */
    private fun leave(uri: Uri) {
        val other = uri.host?.lowercase()
        if (other != null && other.endsWith(".alt") && uri.scheme != "http") {
            // Only reachable through the tunnel, as http: never hand these
            // to another browser.
            Log.w(TAG, "LEAVE_BLOCKED $uri")
            return
        }
        if (uri.scheme == "http" && other != null && other.endsWith(".alt")) {
            val app = Kith.find(other)
            if (app != null) {
                open(this, app)
            } else {
                // HomeActivity checks it's a valid id and asks first.
                startActivity(
                    Intent(this, HomeActivity::class.java)
                        .setAction(HomeActivity.ACTION_ADD)
                        .putExtra(HomeActivity.EXTRA_LINK, other)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                )
            }
            return
        }
        Log.i(TAG, "LEAVE_ORIGIN $uri")
        try {
            startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, "No app can open this link.", Toast.LENGTH_SHORT).show()
        }
    }

    companion object {
        private const val CONNECTING_DELAY_MS = 500L
        private const val FIRST_RETRY_MS = 2_000L
        private const val MAX_RETRY_MS = 30_000L
        /** How long a reload may take before it counts as failed. */
        private const val LOAD_TIMEOUT_MS = 60_000L

        /**
         * [label], [icon] and [color] for the task's card in Recents. An
         * icon bitmap needs `Builder.setIcon(Icon)` from API 37; below that
         * the only way is the constructor deprecated in API 28 (the
         * builder's other setIcon takes only a resource).
         */
        @Suppress("DEPRECATION")
        private fun taskDescription(label: String, icon: Bitmap?, color: Int?): TaskDescription =
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.CINNAMON_BUN) {
                TaskDescription.Builder().setLabel(label).apply {
                    icon?.let { setIcon(Icon.createWithBitmap(it)) }
                    color?.let { setPrimaryColor(it) }
                }.build()
            } else {
                TaskDescription(label, icon, color ?: 0)
            }

        /**
         * Opens [app] in its own task, or returns to that task. The data
         * URI is what keys the task. The same intent as its shortcuts:
         * once the process is gone, Recents only replaces the old task with
         * the new one if the intents are equal (action included).
         */
        fun open(context: Context, app: SavedApp) {
            Log.i(TAG, "APP_OPEN ${app.host}")
            context.startActivity(Shortcuts.intent(context, app.host))
        }
    }
}
