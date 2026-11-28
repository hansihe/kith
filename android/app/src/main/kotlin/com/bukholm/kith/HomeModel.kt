package com.bukholm.kith

import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.inspectLink

/**
 * The home screen's state: the add flow (paste, then confirm) and the
 * app dialogs (info, clear data, remove: [AppDialogHost]). Adding runs in [viewModelScope], so it survives the
 * activity being recreated.
 */
class HomeModel : ViewModel() {
    sealed interface Step {
        /** The paste field, with the error from the last attempt. */
        data class Paste(val text: String = "", val error: String? = null) : Step

        /**
         * What's about to be added; [name] is editable. Without an invite
         * the server is probed first: [probe] is its answer, null while
         * waiting (adding is allowed either way: the server may just be
         * offline). [saved]: the app is on the list already and the link
         * has an invite, so adding pairs it again.
         */
        data class Confirm(
            val link: String,
            val info: LinkInfo,
            val name: String,
            val saved: Boolean = false,
            val probe: ProbeResult? = null,
            val adding: Boolean = false,
            val error: String? = null,
        ) : Step
    }

    var step by mutableStateOf<Step?>(null)
        private set

    /** The open app dialog, if any. */
    var dialog by mutableStateOf<AppDialog?>(null)

    private val openRequests = Channel<SavedApp>(Channel.BUFFERED)
    private var probing: Job? = null

    /** Apps to open (the activity does the opening). */
    val open = openRequests.receiveAsFlow()

    fun startPaste() {
        step = Step.Paste()
    }

    fun edit(text: String) {
        (step as? Step.Paste)?.let { step = it.copy(text = text, error = null) }
    }

    fun rename(name: String) {
        (step as? Step.Confirm)?.let { if (!it.adding) step = it.copy(name = name) }
    }

    fun dismiss() {
        if ((step as? Step.Confirm)?.adding != true) {
            probing?.cancel()
            step = null
        }
    }

    /**
     * A link from the paste field, a `kith://add` intent or a link to an
     * unknown `.alt` host: confirm it, or open the app if it's saved.
     */
    fun submit(text: String) {
        val link = text.trim()
        val info = try {
            inspectLink(link)
        } catch (e: Exception) {
            Log.w(TAG, "ADD_INVALID $e")
            step = Step.Paste(link, Kith.describe(e))
            return
        }
        val saved = Kith.find(info.host)
        if (saved != null && !info.hasInvite) {
            step = null
            openRequests.trySend(saved)
            return
        }
        Log.i(TAG, "ADD_CONFIRM host=${info.host} invite=${info.hasInvite} saved=${saved != null}")
        step = Step.Confirm(link, info, saved?.label ?: Kith.defaultName(info.endpointId), saved = saved != null)
        probing?.cancel()
        // A signed app has no server to ask: adding fetches and checks it.
        if (!info.hasInvite && info.source == null) probe(link)
    }

    private fun probe(link: String) {
        probing = viewModelScope.launch {
            val result = try {
                Kith.probe(link)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                ProbeResult.Unreachable(Kith.describe(e))
            }
            Log.i(TAG, "ADD_PROBE ${result.label()}")
            (step as? Step.Confirm)?.takeIf { it.link == link }?.let { step = it.copy(probe = result) }
        }
    }

    fun confirm() {
        val confirm = step as? Step.Confirm ?: return
        if (confirm.adding) return
        step = confirm.copy(adding = true, error = null)
        // Named only if the user typed a name of their own: otherwise the
        // manifest's name shows once known.
        val typed = confirm.name.trim().takeIf { it.isNotEmpty() && it != Kith.defaultName(confirm.info.endpointId) }
        viewModelScope.launch {
            try {
                val app = Kith.add(confirm.link, confirm.info, typed)
                step = null
                openRequests.send(app)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "ADD_FAILED ${e::class.simpleName}: ${e.message}")
                step = confirm.copy(adding = false, error = Kith.describe(e))
            }
        }
    }
}
