package dev.irohdirect.browser

import android.app.Activity
import android.content.Context
import android.os.Bundle
import android.util.Log
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.PromptDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptResponse
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.WebRequestError

const val TAG = "IrohBrowser"

private const val EXTENSION_ID = "tunnel@iroh-direct-browser"
private const val EXTENSION_URI = "resource://android/assets/extension/"

/**
 * Phase 1B spike: GeckoView + built-in extension, proxying *.iroh to a
 * SOCKS5 server reached through `adb reverse`. Logs one-line markers
 * (EXTENSION_CONNECTED, CONFIGURED, PAGE_STOP, LOAD_ERROR, PROMPT, TITLE)
 * that spike/check.py reads from logcat.
 */
class MainActivity : Activity() {
    private lateinit var session: GeckoSession

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i(TAG, "native library: ${uniffi.tunnel_ffi.version()}")

        val launch = LaunchConfig.from(intent)
        Log.i(TAG, "launch: url=${launch.url} proxy=${launch.proxy?.port} hosts=${launch.hosts}")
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

        val bridge = TunnelBridge(launch) {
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

        // Fail-closed test: load straight away, with no proxy config.
        if (launch.proxy == null) session.loadUri(launch.url)
    }

    override fun onDestroy() {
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
