package dev.irohdirect.browser

import android.content.Intent

/**
 * Spike configuration, passed as intent extras by spike/check.py. Two ways
 * to get a proxy:
 *
 * In-app (Phase 3): the app runs the proxy and iroh itself, and adds the
 * given links (`kith://add?...` links, tickets; whitespace-separated)
 * before loading the page:
 *
 *     am start -S -n dev.irohdirect.browser/.MainActivity \
 *         --es url http://<id>.alt/ --es add 'kith://add?ticket=… endpoint…'
 *
 * External: a proxy on the Mac reached through `adb reverse`, with fixed
 * hosts:
 *
 *     am start -S -n dev.irohdirect.browser/.MainActivity \
 *         --es url http://myapp.alt/ --ei socks_port 1080 \
 *         --es socks_user U --es socks_pass P --es hosts myapp.alt,otherapp.alt
 *
 * `--ez skip_config true` never configures the extension (fail-closed
 * test); with `add` the tunnel still starts.
 */
data class LaunchConfig(
    val url: String,
    val source: ProxySource,
    /** Don't configure the extension (fail-closed test). */
    val skipConfig: Boolean,
    /** Keep Gecko's insecure-form-submission warning (to reproduce it). */
    val keepSubmitWarning: Boolean,
) {
    data class ProxyConfig(val port: Int, val username: String, val password: String)

    sealed interface ProxySource {
        /** The in-app tunnel, after adding these links. */
        data class InApp(val links: List<String>) : ProxySource

        /** A proxy outside the app, serving these hosts. */
        data class External(val proxy: ProxyConfig, val hosts: List<String>) : ProxySource

        /** No proxy: every *.alt load fails closed. */
        data object None : ProxySource
    }

    companion object {
        fun from(intent: Intent): LaunchConfig {
            val links = intent.getStringExtra("add").orEmpty().split(Regex("\\s+")).filter { it.isNotEmpty() }
            val port = intent.getIntExtra("socks_port", 0)
            val source = when {
                links.isNotEmpty() -> ProxySource.InApp(links)
                port != 0 -> ProxySource.External(
                    ProxyConfig(
                        port = port,
                        username = intent.getStringExtra("socks_user").orEmpty(),
                        password = intent.getStringExtra("socks_pass").orEmpty(),
                    ),
                    hosts = (intent.getStringExtra("hosts") ?: "myapp.alt,otherapp.alt")
                        .split(",").map { it.trim() }.filter { it.isNotEmpty() },
                )
                else -> ProxySource.None
            }
            return LaunchConfig(
                url = intent.getStringExtra("url") ?: "http://myapp.alt/",
                source = source,
                skipConfig = intent.getBooleanExtra("skip_config", false),
                keepSubmitWarning = intent.getBooleanExtra("keep_submit_warning", false),
            )
        }
    }
}
