package com.bukholm.kith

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
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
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
 * manifest's start_url, else `https://<host>/`), in its own task
 * (`documentLaunchMode="intoExisting"` keyed by the intent's data URI, so
 * opening the app again, from the list or a shortcut, returns to this task).
 *
 * The window never leaves the app's origin: links to other sites open in
 * the default browser, links to another saved app open that app, and an
 * unknown `.alt` host offers to add it. Frames can't show another app
 * (the extension also refuses every request from this app's pages to
 * another app, see extension/background.js).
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
 * Gecko's error page ([OfflineRecovery]): it says why (unreachable or not
 * paired, as the tunnel knows already, or the page itself failed) and
 * loads the page again once the tunnel, which keeps dialling, is
 * connected. Pages a service worker serves never fail that way, so they
 * aren't held up.
 *
 * While the page is up, a pill and the bar's dot show a connection that
 * is reconnecting, offline or not paired; the pill and the menu's
 * Connection item open the connection sheet ([StatusPill], [StatusSheet]).
 * Opened with [EXTRA_STATUS], the window shows the sheet at once.
 *
 * A window for an app that isn't on the list shows the removed screen
 * instead; removing the app while its window is open closes the window.
 *
 * Web dialogs come from [WebPrompts]; the app's menu from [AppMenuItems].
 *
 * The window outlives what would otherwise recreate it: configuration
 * changes are handled in place (the manifest's `configChanges`), and when
 * Android kills the page's content process (it does in the background), or
 * it crashes, the session is reopened on its last state. After process
 * death the window comes back with that state too ([onSaveInstanceState]).
 */
class AppActivity : ComponentActivity() {
    private lateinit var host: String

    /** The app as it is on the list now (null: it isn't, see [showRemoved]). */
    private var app by mutableStateOf<SavedApp?>(null)

    /** The app's name (its label, following changes), e.g. for web dialogs. */
    var name by mutableStateOf("")
        private set

    private lateinit var session: GeckoSession
    private lateinit var view: GeckoView
    private lateinit var prompts: WebPrompts
    private var chrome by mutableStateOf(Chrome.PLAIN)
    private var canGoBack by mutableStateOf(false)
    private var canGoForward by mutableStateOf(false)
    private var pageTitle by mutableStateOf<String?>(null)
    private var painted by mutableStateOf(false)
    /** A dialog from the bar's menu or the sheet. */
    private var dialog by mutableStateOf<AppDialog?>(null)

    /** A page's request to add a backend, while its dialog shows. */
    private var backendRequest by mutableStateOf<Kith.BackendRequest?>(null)

    /** A page leaving without a tap, while [LeaveDialog] asks about it. */
    private var leaveAsk by mutableStateOf<Uri?>(null)

    /**
     * The user said no to a page leaving without a tap: until the next page
     * load, such leaves are dropped instead of asked about again.
     */
    private var leavesRefused = false

    /** Whether [Kith.windowVisible] was told this window is visible. */
    private var toldVisible = false
    /** The connection sheet is open. */
    private var sheet by mutableStateOf(false)

    private lateinit var recovery: OfflineRecovery
    private var startedOnce = false

    /** The session's latest state (history, form data, scroll positions). */
    private var sessionState: GeckoSession.SessionState? = null
    /** The content process went away in the background: revive the session on [onStart]. */
    private var reviveOnStart = false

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
        sheet = intent.getBooleanExtra(EXTRA_STATUS, false)
        recovery = OfflineRecovery(host, lifecycleScope) { session.loadUri(it) }
        prompts = WebPrompts(this, appName = { name }, isSameOrigin = { isSameOrigin(Uri.parse(it)) })

        // After process death: the page as it was, if this is still the same app.
        val restored = savedInstanceState?.takeIf { it.getString(SAVED_HOST) == host }
            ?.getString(SAVED_SESSION)
            ?.let { GeckoSession.SessionState.fromString(it) }

        session = GeckoSession().apply {
            progressDelegate = object : LoggingProgressDelegate({ success -> if (success) recovery.loaded() }) {
                /** Gecko collects it at most every 10 s (`browser.sessionstore.interval`). */
                override fun onSessionStateChange(session: GeckoSession, state: GeckoSession.SessionState) {
                    sessionState = state
                    if (DebugHooks.VERBOSE_LOGS) {
                        Log.i(TAG, "SESSION_STATE host=$host entry=${state.currentIndex + 1}/${state.size}")
                    }
                }
            }
            contentDelegate = object : LoggingContentDelegate(onTitle = { pageTitle = it }) {
                override fun onFirstContentfulPaint(session: GeckoSession) {
                    painted = true
                }

                override fun onWebAppManifest(session: GeckoSession, manifest: JSONObject) {
                    manifestSeen(manifest)
                }

                override fun onKill(session: GeckoSession) = contentGone("killed")

                override fun onCrash(session: GeckoSession) = contentGone("crashed")
            }
            navigationDelegate = Navigation()
            promptDelegate = prompts
            open(Engine.runtime(this@AppActivity))
        }
        view = GeckoView(this).apply { setSession(this@AppActivity.session) }

        setContent {
            KithTheme {
                val app = this.app ?: return@KithTheme
                val chrome = chrome
                val offline = recovery.offline
                val connection = rememberConnection(app)
                val problem = delayedProblem(connection.problem)
                // Not over the offline screen, which says it already.
                val pill = problem.takeIf { offline == null }
                LaunchedEffect(pill) {
                    Log.i(TAG, "STATUS_PILL host=$host problem=${pill?.name?.lowercase() ?: "none"}")
                }
                @OptIn(ExperimentalComposeUiApi::class)
                Box(Modifier.fillMaxSize().semantics { testTagsAsResourceId = true }) {
                    AppWindowFrame(
                        chrome,
                        window,
                        bar = {
                            val title = pageTitle?.takeIf { it.isNotBlank() && offline == null } ?: app.label
                            ChromeBar(
                                BarState(title, canGoBack, canGoForward, problem),
                                onBack = ::back,
                                onForward = ::forward,
                                onReload = { reload("bar") },
                            ) { close ->
                                ReloadMenuItem(close) { reload("menu") }
                                AppMenuItems(app, close, show = { dialog = it }, onConnection = ::showSheet)
                            }
                        },
                    ) {
                        AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
                        when {
                            offline != null -> OfflineScreen(
                                offline,
                                app,
                                chrome,
                                connection,
                                onRetry = { recovery.retryNow("button") },
                                onAddInvite = ::addInvite,
                            )
                            !painted -> ConnectingScreen(app, chrome, CONNECTING_DELAY_MS, connection)
                        }
                        StatusPill(pill, connection, onClick = ::showSheet, Modifier.align(Alignment.TopCenter))
                        if (app.signed && offline == null) {
                            UpdateBar(host, onReload = { reload("update") }, Modifier.align(Alignment.BottomCenter))
                        }
                    }
                }
                if (sheet) {
                    StatusSheet(
                        app,
                        connection,
                        menu = !chrome.bar,
                        onRetry = ::retryConnection,
                        onReload = { reload("sheet") },
                        onAddInvite = ::addInvite,
                        show = { dialog = it },
                        onDismiss = { sheet = false },
                    )
                }
                prompts.Dialogs()
                AppDialogHost(dialog, dismiss = { dialog = null }, show = { dialog = it }, onCleared = { reload("cleared") })
                // A page's kith.addBackend: shown until answered, also after
                // Kith takes it off its waiting list.
                val requests by Kith.backendRequests.collectAsStateWithLifecycle()
                val waiting = requests[host]
                LaunchedEffect(waiting) { if (waiting != null) backendRequest = waiting }
                backendRequest?.let { BackendRequestDialog(app, it, done = { backendRequest = null }) }
                leaveAsk?.let { uri ->
                    LeaveDialog(app.label, leaveTarget(uri)) { open ->
                        leaveAsk = null
                        Log.i(TAG, "LEAVE_ANSWER open=$open")
                        if (open) leave(uri) else leavesRefused = true
                    }
                }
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
        // The manifest's start_url (validated: same origin) if it's cached.
        val start = app.startUrl
        lifecycleScope.launch {
            if (!Kith.awaitReady()) Log.w(TAG, "$host not ready; loading anyway (fails closed)")
            if (restored != null) {
                Log.i(TAG, "SESSION_RESTORED host=$host entries=${restored.size}")
                sessionState = restored
                session.restoreState(restored)
            } else {
                Log.i(TAG, "APP_WINDOW_LOAD $host $start")
                session.loadUri(start)
            }
        }
    }

    /**
     * The page as it is, for the window Android recreates after killing the
     * process in the background. Not if it's too big for the bundle (its
     * transaction is limited to about 1 MB, shared with other state):
     * then the window starts over at the start URL.
     */
    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        if (!::host.isInitialized) return
        val state = sessionState?.toString() ?: return
        if (state.length > MAX_SAVED_SESSION) {
            Log.w(TAG, "SESSION_NOT_SAVED host=$host ${state.length} chars")
            return
        }
        outState.putString(SAVED_HOST, host)
        outState.putString(SAVED_SESSION, state)
    }

    /**
     * The content process died (Android kills it in the background, or it
     * crashed). The session is closed then, and the window would stay
     * blank: reopen it on its last state, now if the window is visible,
     * else when it comes back (reviving in the background would only get
     * the process killed again). The page's dialogs went with it.
     */
    private fun contentGone(how: String) {
        Log.w(TAG, "CONTENT_GONE host=$host $how")
        prompts.dismissAll()
        painted = false
        if (lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) revive() else reviveOnStart = true
    }

    private fun revive() {
        reviveOnStart = false
        if (session.isOpen) return
        session.open(Engine.runtime(this))
        // The view drew the closed session's compositor: attach it again.
        view.releaseSession()
        view.setSession(session)
        val state = sessionState
        Log.i(TAG, "SESSION_REVIVED host=$host restored=${state != null}")
        if (state != null) session.restoreState(state) else session.loadUri(app?.startUrl ?: originOf(host) + "/")
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        // Brought back from the list or a shortcut.
        if (::host.isInitialized && app != null) {
            Kith.opened(host)
            if (intent.getBooleanExtra(EXTRA_STATUS, false)) showSheet()
            if (intent.getBooleanExtra(EXTRA_RELOAD, false)) reload("update")
        }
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
        if (DebugHooks.VERBOSE_LOGS) Log.i(TAG, "GECKO_MANIFEST host=$host ${json.toString().take(1500)}")
        val manifest = AppManifest.fromGecko(json, host)
        if (manifest == null) {
            Log.w(TAG, "MANIFEST_IGNORED host=$host start_url=${json.optString("start_url").take(200)}")
            return
        }
        Kith.manifestSeen(host, manifest)
    }

    /**
     * Back in the foreground: dial now if the server was down (the tunnel
     * stops dialling one nobody used for five minutes).
     */
    override fun onStart() {
        super.onStart()
        if (!::recovery.isInitialized) return
        if (!toldVisible) {
            Kith.windowVisible(host, true)
            toldVisible = true
        }
        recovery.foreground = true
        if (reviveOnStart) revive()
        if (startedOnce) {
            if (recovery.offline != null) {
                recovery.retryNow("foreground")
            } else if (serverDown()) {
                lifecycleScope.launch { retryConnection() }
            }
        }
        startedOnce = true
    }

    override fun onStop() {
        if (::recovery.isInitialized) recovery.foreground = false
        if (toldVisible) {
            Kith.windowVisible(host, false)
            toldVisible = false
        }
        super.onStop()
    }

    /** Whether the tunnel reports this app's server unreachable or not paired. */
    private fun serverDown(): Boolean = when (Kith.states.value[host]?.connection) {
        is ConnectionState.Unreachable, is ConnectionState.NotPaired -> true
        else -> false
    }

    private fun showSheet() {
        Log.i(TAG, "STATUS_SHEET host=$host")
        sheet = true
    }

    /** The sheet's Retry: through the offline screen if it's up, so it reloads too. */
    private suspend fun retryConnection() {
        if (recovery.offline != null) {
            recovery.retryNow("sheet")
            return
        }
        try {
            Kith.retry(host)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            Log.w(TAG, "RETRY_FAILED $host: $e")
        }
    }

    private fun isSameOrigin(uri: Uri) =
        uri.scheme == "https" && uri.host == host && (uri.port == -1 || uri.port == 443)

    private fun back() {
        Log.i(TAG, "BAR_ACTION host=$host action=back")
        session.goBack()
    }

    private fun forward() {
        Log.i(TAG, "BAR_ACTION host=$host action=forward")
        session.goForward()
    }

    /** Reload from the bar, its menu or the sheet; on the offline screen, try again now. */
    private fun reload(via: String) {
        Log.i(TAG, "BAR_ACTION host=$host action=reload via=$via")
        if (recovery.offline != null) recovery.retryNow(via) else session.reload()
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
            Log.w(TAG, "LOAD_ERROR uri=${forLog(uri)} category=${error.category} code=${error.code}")
            painted = true
            if (uri != null && isSameOrigin(Uri.parse(uri))) {
                recovery.failed(uri, "error ${error.category}/${error.code}")
            }
            // Gecko's error page stays underneath the offline screen.
            return null
        }

        /**
         * Frames: never another app's pages. Its server would take this
         * window's requests for this phone's own (and the extension refuses
         * them anyway). Other sites' frames are the page's business.
         */
        override fun onSubframeLoadRequest(session: GeckoSession, request: LoadRequest): GeckoResult<AllowOrDeny> {
            val other = Uri.parse(request.uri).host?.lowercase()?.removeSuffix(".")
            if (other != null && other.endsWith(".alt") && other != host) {
                Log.w(TAG, "SUBFRAME_BLOCKED host=$host frame=$other")
                return GeckoResult.fromValue(AllowOrDeny.DENY)
            }
            return GeckoResult.fromValue(AllowOrDeny.ALLOW)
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
                sameOrigin || uri.scheme in setOf("about", "data", "blob") -> {
                    if (sameOrigin) leavesRefused = false
                    AllowOrDeny.ALLOW
                }
                else -> {
                    leaveOrAsk(uri, request.hasUserGesture)
                    AllowOrDeny.DENY
                }
            }.let { GeckoResult.fromValue(it) }
        }
    }

    /**
     * A load off the app's origin. Followed at once from a tap; otherwise (a
     * script, a redirect, the page's first load) it could open other apps,
     * other apps' windows and Kith's own add and update sheets with no one
     * asking for it, so the user is asked first, one at a time.
     */
    private fun leaveOrAsk(uri: Uri, tapped: Boolean) {
        when {
            tapped -> leave(uri)
            leaveAsk != null || leavesRefused -> Log.w(TAG, "LEAVE_DROPPED no tap")
            Leave.of(uri.scheme, uri.host) !is Leave.Drop -> {
                Log.i(TAG, "LEAVE_ASK no tap")
                leaveAsk = uri
            }
        }
    }

    /** Where [uri] goes, for [LeaveDialog]. */
    private fun leaveTarget(uri: Uri): String = Leave.of(uri.scheme, uri.host).target { Kith.find(it)?.label }

    /** A link off the app's origin ([Leave.of] has the rules). */
    private fun leave(uri: Uri) {
        when (val leave = Leave.of(uri.scheme, uri.host)) {
            is Leave.Drop -> Log.w(TAG, "LEAVE_BLOCKED ${leave.why}: ${forLog(uri)}")
            is Leave.App -> {
                val app = Kith.find(leave.host)
                if (app != null) {
                    open(this, app)
                } else {
                    // HomeActivity checks it's a valid id and asks first.
                    startActivity(
                        Intent(this, HomeActivity::class.java)
                            .setAction(HomeActivity.ACTION_ADD)
                            .putExtra(HomeActivity.EXTRA_LINK, leave.host)
                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                    )
                }
            }
            is Leave.Out -> {
                // Where people go is their business: the whole URL in debug builds only.
                Log.i(TAG, "LEAVE_ORIGIN scheme=${leave.scheme} ${forLog(uri)}")
                try {
                    startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
                } catch (_: ActivityNotFoundException) {
                    Toast.makeText(this, "No app can open this link.", Toast.LENGTH_SHORT).show()
                } catch (e: RuntimeException) {
                    // E.g. a SecurityException from an app that won't take it: a page
                    // mustn't be able to crash the window.
                    Log.w(TAG, "LEAVE_FAILED scheme=${leave.scheme}: $e")
                    Toast.makeText(this, "Couldn't open this link.", Toast.LENGTH_SHORT).show()
                }
            }
        }
    }

    companion object {
        private const val CONNECTING_DELAY_MS = 500L

        private const val SAVED_HOST = "kith.host"
        private const val SAVED_SESSION = "kith.session"
        /** Characters of session state saved for process death, at most (UTF-16: twice the bytes). */
        private const val MAX_SAVED_SESSION = 100_000

        /** Boolean extra: open with the connection sheet showing. */
        const val EXTRA_STATUS = "status"

        /**
         * Boolean extra: reload the page if the window was open already
         * (a signed app's new version applies at the next page load).
         */
        const val EXTRA_RELOAD = "reload"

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
        fun open(context: Context, app: SavedApp, status: Boolean = false, reload: Boolean = false) {
            Log.i(TAG, "APP_OPEN ${app.host}" + (if (status) " status" else "") + if (reload) " reload" else "")
            context.startActivity(
                Shortcuts.intent(context, app.host).apply {
                    if (status) putExtra(EXTRA_STATUS, true)
                    if (reload) putExtra(EXTRA_RELOAD, true)
                },
            )
        }
    }
}
