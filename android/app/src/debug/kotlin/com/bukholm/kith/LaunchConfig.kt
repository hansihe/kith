package com.bukholm.kith

import android.content.Intent

/**
 * Test configuration for [TestBrowserActivity], passed as intent extras by
 * e2e/check.py. The app runs the proxy and iroh itself, and adds the given
 * links (`kith://add?...` links, tickets; whitespace-separated) before
 * loading the page. They are not saved to the app list:
 *
 *     am start -S -n com.bukholm.kith/.TestBrowserActivity \
 *         --es url https://<id>.alt/ --es add 'kith://add?ticket=… endpoint…'
 *
 * `--es backend '<app host> <link> [<app host> <link> …]'` also adds the
 * server behind each link as a backend of that app (unsaved too, but on
 * the app's `window.kith.backends`).
 *
 * `--ez skip_config true` never configures the extension (fail-closed
 * test); the tunnel still starts and adds the links. Without `url` the
 * page is about:blank.
 */
data class LaunchConfig(
    val url: String,
    /** Links to add to the in-app tunnel. */
    val links: List<String>,
    /** Don't configure the extension (fail-closed test). */
    val skipConfig: Boolean,
    /** App hosts and links to add as their backends. */
    val backends: List<Pair<String, String>>,
) {
    companion object {
        fun from(intent: Intent) = LaunchConfig(
            url = intent.getStringExtra("url") ?: "about:blank",
            links = intent.getStringExtra("add").orEmpty().split(Regex("\\s+")).filter { it.isNotEmpty() },
            skipConfig = intent.getBooleanExtra("skip_config", false),
            backends = intent.getStringExtra("backend").orEmpty().split(Regex("\\s+"))
                .filter { it.isNotEmpty() }.chunked(2).filter { it.size == 2 }.map { it[0] to it[1] },
        )
    }
}
