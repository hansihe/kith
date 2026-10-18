package dev.irohdirect.browser

import android.content.Intent

/**
 * Spike configuration, passed as intent extras by spike/check.py:
 *
 *     am start -S -n dev.irohdirect.browser/.MainActivity \
 *         --es url http://myapp.iroh/ --ei socks_port 1080 \
 *         --es socks_user U --es socks_pass P --es hosts myapp.iroh,otherapp.iroh
 *
 * Phase 3 replaces the external proxy with the in-app one.
 */
data class LaunchConfig(
    val url: String,
    /** Null means "never configure the extension" (fail-closed test). */
    val proxy: ProxyConfig?,
    val hosts: List<String>,
    /** Keep Gecko's insecure-form-submission warning (to reproduce it). */
    val keepSubmitWarning: Boolean,
) {
    data class ProxyConfig(val port: Int, val username: String, val password: String)

    /** Prefs the extension sets through its irohPrefs experiment API. */
    fun prefs(): Map<String, Any> = buildMap {
        put("dom.securecontext.allowlist", hosts.joinToString(","))
        if (!keepSubmitWarning) put("security.warn_submit_secure_to_insecure", false)
    }

    companion object {
        fun from(intent: Intent): LaunchConfig {
            val port = intent.getIntExtra("socks_port", 0)
            val skipConfig = intent.getBooleanExtra("skip_config", false)
            return LaunchConfig(
                url = intent.getStringExtra("url") ?: "http://myapp.iroh/",
                proxy = if (port == 0 || skipConfig) null else ProxyConfig(
                    port = port,
                    username = intent.getStringExtra("socks_user").orEmpty(),
                    password = intent.getStringExtra("socks_pass").orEmpty(),
                ),
                hosts = (intent.getStringExtra("hosts") ?: "myapp.iroh,otherapp.iroh")
                    .split(",").map { it.trim() }.filter { it.isNotEmpty() },
                keepSubmitWarning = intent.getBooleanExtra("keep_submit_warning", false),
            )
        }
    }
}
