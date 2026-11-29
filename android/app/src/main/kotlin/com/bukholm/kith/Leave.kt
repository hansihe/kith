package com.bukholm.kith

/**
 * What an app window does with a top-level load off its app's origin
 * ([AppActivity]): the rules alone, from the URL's scheme and host, so
 * they can be tested without Android.
 */
sealed interface Leave {
    /** Nothing happens: see [of]. */
    data class Drop(val why: String) : Leave

    /** Another `.alt` app ([host]): its window, or the sheet to add it. */
    data class App(val host: String) : Leave

    /** Handed to Android: the browser, or the app for [scheme]. */
    data class Out(val scheme: String, val host: String?) : Leave

    /**
     * Where this goes, for the dialog that asks before a leave no tap
     * started; [appLabel] names a saved app.
     */
    fun target(appLabel: (host: String) -> String?): String = when (this) {
        is App -> appLabel(host) ?: "an app that isn't on your list"
        is Out -> when {
            scheme == "kith" -> "a Kith link"
            !host.isNullOrEmpty() -> host
            else -> "a $scheme: link"
        }
        is Drop -> why
    }

    companion object {
        /**
         * Schemes never handed to other apps: they name this app's own
         * files and content (`file:`, `content:`), would let a page pick
         * the receiving component (`intent:`, `android-app:`), or only mean
         * something inside a browser.
         */
        val LOCAL_SCHEMES = setOf(
            "file", "content", "intent", "android-app", "android.resource",
            "javascript", "vbscript", "data", "blob", "about", "view-source",
            "jar", "resource", "chrome", "moz-extension",
        )

        /**
         * - An app's backend (`<backend>.<app>.alt`) is never a page: dropped.
         * - `.alt` hosts are only reachable through the tunnel, as `https`:
         *   other schemes are never handed to another browser.
         * - `https://<id>.alt` is another app.
         * - [LOCAL_SCHEMES], and URLs without a scheme, are dropped.
         * - Anything else goes out.
         */
        fun of(scheme: String?, host: String?): Leave {
            val s = scheme?.lowercase()
            val h = host?.lowercase()?.removeSuffix(".")
            if (h != null && h.endsWith(".alt")) {
                return when {
                    h.count { it == '.' } > 1 -> Drop("a backend")
                    s != "https" -> Drop("an .alt host over $s")
                    else -> App(h)
                }
            }
            return when {
                s.isNullOrEmpty() -> Drop("no scheme")
                s in LOCAL_SCHEMES -> Drop("a local scheme")
                else -> Out(s, h)
            }
        }
    }
}
