package dev.irohdirect.browser

import android.util.Log
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSession.PromptDelegate
import org.mozilla.geckoview.GeckoSession.PromptDelegate.PromptResponse

/**
 * Logs and dismisses prompts, so the check runner can see them (e.g.
 * Gecko's insecure form submission warning). The page checks' browser
 * only; app windows answer prompts with [WebPrompts].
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
