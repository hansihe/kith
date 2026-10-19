package com.bukholm.kith

import android.util.Log
import org.mozilla.geckoview.GeckoSession

/*
 * Session delegates that log one-line markers e2e/check.py reads from
 * logcat: PAGE_STOP, TITLE, LOAD_ERROR (in the windows' navigation
 * delegates) and PROMPT (in WebPrompts, and the debug browser's
 * LoggingPromptDelegate). PAGE_STOP and TITLE carry the page's URL and
 * title, so only debug builds log them ([DebugHooks.VERBOSE_LOGS]).
 */

/** Logs PAGE_STOP with the page's URL (debug builds); [onStop] runs after. */
open class LoggingProgressDelegate(
    private val onStop: (success: Boolean) -> Unit = {},
) : GeckoSession.ProgressDelegate {
    private var url: String? = null

    override fun onPageStart(session: GeckoSession, url: String) {
        this.url = url
    }

    override fun onPageStop(session: GeckoSession, success: Boolean) {
        if (DebugHooks.VERBOSE_LOGS) Log.i(TAG, "PAGE_STOP url=$url success=$success")
        onStop(success)
    }
}

/** Logs TITLE (debug builds); [onTitle] runs after. */
open class LoggingContentDelegate(
    private val onTitle: (String?) -> Unit = {},
) : GeckoSession.ContentDelegate {
    override fun onTitleChange(session: GeckoSession, title: String?) {
        if (DebugHooks.VERBOSE_LOGS) Log.i(TAG, "TITLE $title")
        onTitle(title)
    }
}
