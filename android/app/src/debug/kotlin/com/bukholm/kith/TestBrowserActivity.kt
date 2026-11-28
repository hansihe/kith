package com.bukholm.kith

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.util.Log
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError
import kotlin.time.Duration.Companion.seconds

/**
 * Debug builds only: the browser for e2e/check.py's page checks.
 * A plain GeckoView window on any URL, through the in-app tunnel after
 * adding the links from the intent extras (see [LaunchConfig]), which are
 * NOT saved to the app list. Logs TUNNEL_READY and TUNNEL_ADD_FAILED
 * besides the shared markers.
 *
 * The extension config is process-wide ([Engine]), so `skip_config` only
 * works on the process's first activity: check.py always force-stops first.
 */
class TestBrowserActivity : Activity() {
    private lateinit var session: GeckoSession
    private val scope = MainScope()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TAG, "native library: ${uniffi.tunnel_ffi.version()}")

        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "launch: url=${launch.url} links=${launch.links} skip_config=${launch.skipConfig}")
        DebugHooks.skipConfig = launch.skipConfig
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
        val hosts = addLinks(launch.links, launch.backends) ?: return
        // Fail-closed test: load straight away.
        if (!launch.skipConfig) {
            withTimeoutOrNull(60.seconds) { Engine.awaitHosts(hosts) }
                ?: Log.w(TAG, "extension not configured for $hosts; loading anyway")
        }
        session.loadUri(launch.url)
    }

    /**
     * Adds [links] (and [backends]) to the in-app tunnel; returns every host
     * added, or null if the tunnel isn't running.
     */
    private suspend fun addLinks(links: List<String>, backends: List<Pair<String, String>>): List<String>? = try {
        val added = addUnsaved(links)
        val backendHosts = backends.mapNotNull { (app, link) -> addUnsavedBackend(app, link) }
        val proxy = Kith.tunnel().proxyConfig()
        Log.i(TAG, "TUNNEL_READY port=${proxy.port} hosts=[${added.joinToString(",")}]")
        for (host in backendHosts) Log.i(TAG, "BACKEND_READY host=$host")
        added + backendHosts
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        Log.e(TAG, "TUNNEL_ADD_FAILED $e", e)
        null
    }

    /**
     * Adds [links] to the tunnel without saving them, each on its own.
     * Returns the hosts of those that worked, in order, and logs the others.
     */
    private suspend fun addUnsaved(links: List<String>): List<String> {
        val tunnel = Kith.tunnel()
        val hosts = coroutineScope {
            links.map { link ->
                async {
                    try {
                        tunnel.addLink(link)
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.e(TAG, "TUNNEL_ADD_FAILED ${e::class.simpleName}: ${e.message}")
                        null
                    }
                }
            }.awaitAll().filterNotNull()
        }
        Kith.pushConfig()
        return hosts
    }

    /** Adds [link] as an unsaved backend of [appHost]; its host, or null if that failed. */
    private suspend fun addUnsavedBackend(appHost: String, link: String): String? = try {
        val host = Kith.tunnel().addBackend(appHost, link)
        Kith.addUnsavedBackend(appHost, host)
        Kith.pushConfig()
        host
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        Log.e(TAG, "TUNNEL_ADD_FAILED backend ${e::class.simpleName}: ${e.message}")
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
        Log.i(TAG, "new intent: url=${launch.url} links=${launch.links}")
        scope.launch { start(launch.copy(skipConfig = DebugHooks.skipConfig)) }
    }

    override fun onDestroy() {
        scope.cancel()
        session.close()
        super.onDestroy()
    }
}
