package dev.irohdirect.browser

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.util.Log
import dev.irohdirect.browser.LaunchConfig.ProxySource
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError
import kotlin.time.Duration.Companion.seconds

/**
 * Debug builds only: the spike's browser for spike/check.py's page checks.
 * A plain GeckoView window on any URL, with a proxy from the intent extras
 * (see [LaunchConfig]): the in-app tunnel after adding links that are NOT
 * saved to the app list, or a proxy on the Mac. Logs TUNNEL_READY and
 * TUNNEL_ADD_FAILED besides the shared markers.
 *
 * The extension config is process-wide ([Engine]), so these switches only
 * work on the process's first activity: check.py always force-stops first.
 */
class TestBrowserActivity : Activity() {
    private lateinit var session: GeckoSession
    private val scope = MainScope()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TAG, "native library: ${uniffi.tunnel_ffi.version()}")

        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "launch: url=${launch.url} source=${launch.source} skip_config=${launch.skipConfig}")
        Engine.configDisabled = launch.skipConfig
        Engine.keepSubmitWarning = launch.keepSubmitWarning
        (launch.source as? ProxySource.External)?.let { Kith.external = Kith.External(it.proxy, it.hosts) }
        Kith.start(this)

        session = GeckoSession().apply {
            progressDelegate = LoggingProgressDelegate()
            contentDelegate = LoggingContentDelegate()
            navigationDelegate = object : GeckoSession.NavigationDelegate {
                override fun onLoadError(
                    session: GeckoSession,
                    uri: String?,
                    error: WebRequestError,
                ): GeckoResult<String>? {
                    Log.w(TAG, "LOAD_ERROR uri=$uri category=${error.category} code=${error.code}")
                    return null
                }
            }
            promptDelegate = LoggingPromptDelegate()
            open(Engine.runtime(this@TestBrowserActivity))
        }
        setContentView(GeckoView(this).apply { setSession(this@TestBrowserActivity.session) })

        scope.launch { start(launch) }
    }

    private suspend fun start(launch: LaunchConfig) {
        val hosts = when (val source = launch.source) {
            is ProxySource.InApp -> addLinks(source.links) ?: return
            is ProxySource.External -> source.hosts
            ProxySource.None -> emptyList()
        }
        // Fail-closed test (or no proxy): load straight away.
        if (!launch.skipConfig && launch.source != ProxySource.None) {
            withTimeoutOrNull(60.seconds) { Engine.awaitHosts(hosts) }
                ?: Log.w(TAG, "extension not configured for $hosts; loading anyway")
        }
        session.loadUri(launch.url)
    }

    /** Adds [links] to the in-app tunnel; null if it isn't running. */
    private suspend fun addLinks(links: List<String>): List<String>? = try {
        val added = Kith.addUnsaved(links)
        val proxy = Kith.tunnel().proxyConfig()
        Log.i(TAG, "TUNNEL_READY port=${proxy.port} hosts=[${added.joinToString(",")}]")
        added
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        Log.e(TAG, "TUNNEL_ADD_FAILED $e", e)
        null
    }

    /**
     * A launch while this activity is on top (`am start --activity-single-top`):
     * add any new links (the extension gets the new host list) and load the
     * URL in this session.
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "new intent: url=${launch.url} source=${launch.source}")
        scope.launch { start(launch.copy(skipConfig = Engine.configDisabled)) }
    }

    override fun onDestroy() {
        scope.cancel()
        session.close()
        super.onDestroy()
    }
}
