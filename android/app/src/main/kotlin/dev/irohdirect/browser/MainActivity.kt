package dev.irohdirect.browser

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import dev.irohdirect.browser.LaunchConfig.ProxySource
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.cancel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.PromptDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptResponse
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError
import uniffi.tunnel_ffi.TunnelException

const val TAG = "IrohBrowser"

private const val EXTENSION_ID = "tunnel@iroh-direct-browser"
private const val EXTENSION_URI = "resource://android/assets/extension/"

/**
 * Spike activity: GeckoView + built-in extension, proxying *.alt to a SOCKS5
 * server, either the in-app tunnel (Phase 3) or one on the Mac reached
 * through `adb reverse` (Phase 1B/2); see [LaunchConfig]. Logs one-line
 * markers (TUNNEL_READY, TUNNEL_ADD_FAILED, EXTENSION_CONNECTED, CONFIGURED,
 * PAGE_STOP, LOAD_ERROR, PROMPT, TITLE) that spike/check.py reads from
 * logcat.
 */
class MainActivity : Activity() {
    private lateinit var session: GeckoSession
    private lateinit var bridge: TunnelBridge
    private val scope = MainScope()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TAG, "native library: ${uniffi.tunnel_ffi.version()}")

        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "launch: url=${launch.url} source=${launch.source} skip_config=${launch.skipConfig}")
        val runtime = runtime(this)

        session = GeckoSession().apply {
            progressDelegate = LoggingProgressDelegate()
            contentDelegate = object : GeckoSession.ContentDelegate {
                override fun onTitleChange(session: GeckoSession, title: String?) {
                    Log.i(TAG, "TITLE $title")
                }
            }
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
            open(runtime)
        }
        setContentView(GeckoView(this).apply { setSession(this@MainActivity.session) })

        bridge = TunnelBridge(launch.keepSubmitWarning) {
            runOnUiThread { session.loadUri(launch.url) }
        }
        runtime.webExtensionController
            .ensureBuiltIn(EXTENSION_URI, EXTENSION_ID)
            .accept(
                { ext ->
                    Log.i(TAG, "extension installed: ${ext?.id} ${ext?.metaData?.version}")
                    ext?.setMessageDelegate(bridge, TunnelBridge.NATIVE_APP)
                },
                { e -> Log.e(TAG, "EXTENSION_INSTALL_FAILED", e) },
            )

        val configure = !launch.skipConfig
        when (val source = launch.source) {
            is ProxySource.InApp -> scope.launch { startInApp(source.links, bridge.takeIf { configure }) }
            is ProxySource.External -> if (configure) bridge.configure(source.proxy, source.hosts)
            ProxySource.None -> {}
        }
        // Fail-closed test: load straight away, with no proxy config.
        if (!configure || launch.source == ProxySource.None) session.loadUri(launch.url)
    }

    /**
     * A launch while this activity is on top (`am start --activity-single-top`):
     * the extension is configured already, so add any new links (sending it
     * the new host list) and load the URL in this session.
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "new intent: url=${launch.url} source=${launch.source}")
        scope.launch {
            (launch.source as? ProxySource.InApp)?.let { startInApp(it.links, bridge) }
            session.loadUri(launch.url)
        }
    }

    /**
     * Starts the in-app tunnel, adds [links] (pairing where they carry an
     * invite), then hands the extension the proxy and every app's host.
     */
    private suspend fun startInApp(links: List<String>, bridge: TunnelBridge?) {
        try {
            val tunnel = withContext(Dispatchers.IO) { InAppTunnel.get(applicationContext) }
            val added = coroutineScope { links.map { async { tunnel.addLink(it) } }.awaitAll() }
            val proxy = tunnel.proxyConfig()
            Log.i(TAG, "TUNNEL_READY port=${proxy.port} hosts=[${added.joinToString(",")}]")
            bridge?.configure(
                LaunchConfig.ProxyConfig(proxy.port.toInt(), proxy.username, proxy.password),
                tunnel.hosts().sorted(),
            )
        } catch (e: CancellationException) {
            throw e
        } catch (e: TunnelException) {
            Log.e(TAG, "TUNNEL_ADD_FAILED ${e::class.simpleName}: ${e.message}")
        } catch (e: Exception) {
            Log.e(TAG, "TUNNEL_ADD_FAILED $e", e)
        }
    }

    override fun onDestroy() {
        scope.cancel()
        session.close()
        super.onDestroy()
    }

    private class LoggingProgressDelegate : GeckoSession.ProgressDelegate {
        private var url: String? = null

        override fun onPageStart(session: GeckoSession, url: String) {
            this.url = url
        }

        override fun onPageStop(session: GeckoSession, success: Boolean) {
            Log.i(TAG, "PAGE_STOP url=$url success=$success")
        }
    }

    /** Logs and dismisses prompts, so the check runner can see them. */
    private class LoggingPromptDelegate : PromptDelegate {
        override fun onAlertPrompt(
            session: GeckoSession,
            prompt: PromptDelegate.AlertPrompt,
        ): GeckoResult<PromptResponse> {
            Log.w(TAG, "PROMPT alert: ${prompt.title} / ${prompt.message}")
            return GeckoResult.fromValue(prompt.dismiss())
        }

        override fun onButtonPrompt(
            session: GeckoSession,
            prompt: PromptDelegate.ButtonPrompt,
        ): GeckoResult<PromptResponse> {
            Log.w(TAG, "PROMPT button: ${prompt.title} / ${prompt.message}")
            return GeckoResult.fromValue(prompt.dismiss())
        }
    }

    companion object {
        private var runtime: GeckoRuntime? = null

        /** GeckoView allows a single runtime per process. */
        fun runtime(context: Context): GeckoRuntime = runtime ?: GeckoRuntime.create(
            context.applicationContext,
            GeckoRuntimeSettings.Builder()
                .consoleOutput(true)
                .remoteDebuggingEnabled(true)
                .aboutConfigEnabled(true)
                .allowInsecureConnections(GeckoRuntimeSettings.ALLOW_ALL)
                .build(),
        ).also { runtime = it }
    }
}
