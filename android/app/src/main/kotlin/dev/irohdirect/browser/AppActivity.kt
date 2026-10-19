package dev.irohdirect.browser

import android.app.ActivityManager.TaskDescription
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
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
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.mozilla.geckoview.AllowOrDeny
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.NavigationDelegate.LoadRequest
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError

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
 */
class AppActivity : ComponentActivity() {
    private lateinit var host: String
    private lateinit var session: GeckoSession
    private var canGoBack = false
    private var painted by mutableStateOf(false)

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
        setTask(name)

        session = GeckoSession().apply {
            progressDelegate = LoggingProgressDelegate()
            contentDelegate = object : LoggingContentDelegate() {
                override fun onFirstContentfulPaint(session: GeckoSession) {
                    painted = true
                }
            }
            navigationDelegate = Navigation()
            promptDelegate = LoggingPromptDelegate()
            open(Engine.runtime(this@AppActivity))
        }
        val view = GeckoView(this).apply { setSession(this@AppActivity.session) }

        setContent {
            KithTheme {
                Box(
                    Modifier
                        .fillMaxSize()
                        .background(MaterialTheme.colorScheme.background)
                        .windowInsetsPadding(WindowInsets.safeDrawing),
                ) {
                    AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
                    if (!painted) Connecting(name)
                }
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
            if (!Kith.awaitReady(host)) Log.w(TAG, "$host not ready; loading anyway (fails closed)")
            Log.i(TAG, "APP_WINDOW_LOAD $host")
            session.loadUri("http://$host/")
        }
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
        Column(
            Modifier.fillMaxSize().background(MaterialTheme.colorScheme.background),
            verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            CircularProgressIndicator()
            Text("Connecting to $name…", style = MaterialTheme.typography.bodyLarge)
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
        if (::session.isInitialized) session.close()
        super.onDestroy()
    }

    private inner class Navigation : GeckoSession.NavigationDelegate {
        override fun onCanGoBack(session: GeckoSession, canGoBack: Boolean) {
            this@AppActivity.canGoBack = canGoBack
        }

        override fun onLoadError(session: GeckoSession, uri: String?, error: WebRequestError): GeckoResult<String>? {
            Log.w(TAG, "LOAD_ERROR uri=$uri category=${error.category} code=${error.code}")
            painted = true
            return null
        }

        /** Top-level loads only (frames have their own callback). */
        override fun onLoadRequest(session: GeckoSession, request: LoadRequest): GeckoResult<AllowOrDeny> {
            val uri = Uri.parse(request.uri)
            val sameOrigin = uri.scheme == "http" && uri.host == host && (uri.port == -1 || uri.port == 80)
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
