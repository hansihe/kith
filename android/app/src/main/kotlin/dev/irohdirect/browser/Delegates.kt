package dev.irohdirect.browser

import android.util.Log
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.PromptDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptResponse

/*
 * Session delegates that log one-line markers spike/check.py reads from
 * logcat: PAGE_STOP, TITLE, LOAD_ERROR (in the windows' navigation
 * delegates) and PROMPT.
 */

/** Logs PAGE_STOP with the page's URL; [onStop] runs after. */
open class LoggingProgressDelegate(
    private val onStop: (success: Boolean) -> Unit = {},
) : GeckoSession.ProgressDelegate {
    private var url: String? = null

    override fun onPageStart(session: GeckoSession, url: String) {
        this.url = url
    }

    override fun onPageStop(session: GeckoSession, success: Boolean) {
        Log.i(TAG, "PAGE_STOP url=$url success=$success")
        onStop(success)
    }
}

/** Logs TITLE; [onTitle] runs after. */
open class LoggingContentDelegate(
    private val onTitle: (String?) -> Unit = {},
) : GeckoSession.ContentDelegate {
    override fun onTitleChange(session: GeckoSession, title: String?) {
        Log.i(TAG, "TITLE $title")
        onTitle(title)
    }
}

/**
 * Logs and dismisses prompts, so the check runner can see them. Real
 * dialogs come with the browser features step.
 */
class LoggingPromptDelegate : PromptDelegate {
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
