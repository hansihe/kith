package dev.irohdirect.browser

import android.app.ActivityManager.TaskDescription
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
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
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.Button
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
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.AllowOrDeny
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.NavigationDelegate.LoadRequest
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError
import uniffi.tunnel_ffi.ProbeResult

/**
 * One app's window: a GeckoSession on `http://<host>/`, in its own task
 * (`documentLaunchMode="intoExisting"` keyed by the intent's data URI, so
 * opening the app again returns to this task).
 *
 * The window never leaves the app's origin: links to other sites open in
 * the default browser, links to another saved app open that app, and an
 * unknown `.alt` host offers to add it.
 *
 * System back goes back in the page's history; at its start it shows the
 * app list (this task stays in Recents).
 *
 * When the main document fails to load, a native offline screen replaces
 * Gecko's error page: it probes the server to say why (unreachable, not
 * paired, or the page itself failed) and tries again with backoff, at once
 * on a network change, on returning to the foreground and on Retry. Pages
 * a service worker serves never fail that way, so they aren't held up.
 *
 * Web dialogs come from [WebPrompts].
 */
class AppActivity : ComponentActivity() {
    private lateinit var host: String
    private lateinit var name: String
    private lateinit var session: GeckoSession
    private lateinit var prompts: WebPrompts
    private var canGoBack = false
    private var painted by mutableStateOf(false)

    /** Why the app's page didn't load; null while it isn't shown. */
    private var offline by mutableStateOf<Offline?>(null)
    private var recovery: Job? = null
    /** Try again now (and start over with the shortest delay). */
    private val wake = Channel<Unit>(Channel.CONFLATED)
    /** A load started by [recover] failed. */
    private val loadFailed = Channel<String>(Channel.CONFLATED)
    private var startedOnce = false

    /** The offline screen's state. */
    data class Offline(
        val status: Status,
        /** The page to load again. */
        val uri: String,
        /** Probing or loading right now. */
        val checking: Boolean = true,
        /** When the next automatic attempt starts ([SystemClock.elapsedRealtime]). */
        val retryAt: Long? = null,
    )

    sealed interface Status {
        /** Not probed yet. */
        data object Unknown : Status
        data class Unreachable(val reason: String) : Status
        data object NotPaired : Status
        /** The server answers, but the page failed anyway. */
        data class LoadFailed(val detail: String) : Status
    }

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
        val name = intent.getStringExtra(EXTRA_NAME) ?: Kith.find(host)?.name ?: host
        this.name = name
        setTask(name)
        prompts = WebPrompts(this, appName = { this.name }, isSameOrigin = { isSameOrigin(Uri.parse(it)) })

        session = GeckoSession().apply {
            progressDelegate = LoggingProgressDelegate { success -> if (success) loaded() }
            contentDelegate = object : LoggingContentDelegate() {
                override fun onFirstContentfulPaint(session: GeckoSession) {
                    painted = true
                }
            }
            navigationDelegate = Navigation()
            promptDelegate = prompts
            open(Engine.runtime(this@AppActivity))
        }
        val view = GeckoView(this).apply { setSession(this@AppActivity.session) }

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
                    AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
                    val offline = offline
                    when {
                        offline != null -> OfflineScreen(offline)
                        !painted -> Connecting(name)
                    }
                }
                prompts.Dialogs()
            }
        }

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (canGoBack) session.goBack() else showList()
            }
        })

        lifecycleScope.launch {
            // Removed from the list (in another window): close.
            Kith.apps.collect { apps ->
                if (apps != null && apps.none { it.host == host }) finishAndRemoveTask()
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
        lifecycleScope.launch {
            if (!Kith.awaitReady(host)) Log.w(TAG, "$host not ready; loading anyway (fails closed)")
            Log.i(TAG, "APP_WINDOW_LOAD $host")
            session.loadUri("http://$host/")
        }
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
        offline = Offline(Status.Unknown, uri)
        recovery = lifecycleScope.launch { recover() }
    }

    /**
     * Probes the server; if it answers, loads the page again (which ends
     * this through [loaded]). Otherwise waits 2 s, doubling up to 30 s, or
     * until [wake].
     */
    private suspend fun recover() {
        var backoff = FIRST_RETRY_MS
        while (true) {
            val uri = offline?.uri ?: return
            offline = offline?.copy(checking = true, retryAt = null)
            val probe = try {
                Kith.probe(host)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                ProbeResult.Unreachable(Kith.describe(e))
            }
            val status = when (probe) {
                ProbeResult.Reachable -> {
                    Log.i(TAG, "OFFLINE_RELOAD $host")
                    loadFailed.tryReceive() // conflated: drops a stale failure
                    session.loadUri(uri)
                    // Success ends this coroutine (see loaded()).
                    val detail = withTimeoutOrNull(LOAD_TIMEOUT_MS) { loadFailed.receive() } ?: "no answer"
                    Status.LoadFailed(detail)
                }
                ProbeResult.NotPaired -> Status.NotPaired
                is ProbeResult.Unreachable -> Status.Unreachable(probe.reason)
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

    @Composable
    private fun OfflineScreen(state: Offline) {
        val app = Kith.find(host) ?: SavedApp(host, "", name, 0)
        val (title, body) = when (val status = state.status) {
            Status.Unknown -> "Checking $name…" to "The page didn't load. Checking the server."
            is Status.Unreachable -> "Can't reach $name" to
                "It may be offline or asleep, or this phone has no path to it. Kith keeps trying."
            Status.NotPaired -> "This phone isn't paired with $name" to
                "Whoever runs $name may have removed this phone. Ask them for a new invite link, then add it."
            is Status.LoadFailed -> "$name didn't load" to
                "The server answers, but the page failed to load (${status.detail})."
        }
        Surface(Modifier.fillMaxSize().testTag("offline_screen"), color = MaterialTheme.colorScheme.background) {
            OfflineContent(state, app, title, body)
        }
    }

    @Composable
    private fun OfflineContent(state: Offline, app: SavedApp, title: String, body: String) {
        Column(
            Modifier.fillMaxSize().padding(32.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Monogram(app, size = 72.dp)
            Text(
                title,
                style = MaterialTheme.typography.headlineSmall,
                textAlign = TextAlign.Center,
                modifier = Modifier.testTag("offline_title"),
            )
            Text(
                body,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            (state.status as? Status.Unreachable)?.let {
                Text(
                    it.reason,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.outline,
                    textAlign = TextAlign.Center,
                    modifier = Modifier.testTag("offline_reason"),
                )
            }
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Button(
                    onClick = {
                        Log.i(TAG, "OFFLINE_RETRY $host button")
                        wake.trySend(Unit)
                    },
                    enabled = !state.checking,
                    modifier = Modifier.testTag("offline_retry"),
                ) { Text("Retry") }
                if (state.status == Status.NotPaired) {
                    OutlinedButton(onClick = ::addInvite, modifier = Modifier.testTag("offline_add_invite")) {
                        Text("Add invite link")
                    }
                }
            }
            RetryStatus(state)
        }
    }

    @Composable
    private fun RetryStatus(state: Offline) {
        val retryAt = state.retryAt
        if (state.checking || retryAt == null) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                Text(
                    "  Checking…",
                    style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.testTag("offline_status"),
                )
            }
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
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.testTag("offline_status"),
        )
    }

    /** The list's paste field, for a new invite link. */
    private fun addInvite() {
        startActivity(
            Intent(this, HomeActivity::class.java)
                .setAction(HomeActivity.ACTION_ADD)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }

    /** Shows "Connecting…" only if nothing has painted after a moment. */
    @Composable
    private fun Connecting(name: String) {
        var show by remember { mutableStateOf(false) }
        LaunchedEffect(Unit) {
            delay(CONNECTING_DELAY_MS)
            show = true
        }
        if (!show) return
        // A Surface, so text gets the theme's colour on its background.
        Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
            Column(
                verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                CircularProgressIndicator()
                Text("Connecting to $name…", style = MaterialTheme.typography.bodyLarge)
            }
        }
    }

    private fun setTask(name: String) {
        setTaskDescription(
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                TaskDescription.Builder().setLabel(name).build()
            } else {
                @Suppress("DEPRECATION")
                TaskDescription(name)
            },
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
        private const val EXTRA_NAME = "name"
        private const val CONNECTING_DELAY_MS = 500L
        private const val FIRST_RETRY_MS = 2_000L
        private const val MAX_RETRY_MS = 30_000L
        /** How long a reload may take before it counts as failed. */
        private const val LOAD_TIMEOUT_MS = 60_000L

        /**
         * Opens [app] in its own task, or returns to that task. The data
         * URI is what keys the task.
         */
        fun open(context: Context, app: SavedApp) {
            Log.i(TAG, "APP_OPEN ${app.host}")
            context.startActivity(
                Intent(context, AppActivity::class.java)
                    .setData(Uri.parse("kith-app://${app.host}"))
                    .putExtra(EXTRA_NAME, app.name),
            )
        }
    }
}
