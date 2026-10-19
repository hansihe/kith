package dev.irohdirect.browser

import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.launch
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.inspectLink

/**
 * The home screen's state: the add flow (paste, then confirm) and the
 * remove confirmation. Adding runs in [viewModelScope], so it survives the
 * activity being recreated.
 */
class HomeModel : ViewModel() {
    sealed interface Step {
        /** The paste field, with the error from the last attempt. */
        data class Paste(val text: String = "", val error: String? = null) : Step

        /** What's about to be added; [name] is editable. */
        data class Confirm(
            val link: String,
            val info: LinkInfo,
            val name: String,
            val adding: Boolean = false,
            val error: String? = null,
        ) : Step
    }

    var step by mutableStateOf<Step?>(null)
        private set

    /** The app whose removal is being confirmed. */
    var removing by mutableStateOf<SavedApp?>(null)

    private val openRequests = Channel<SavedApp>(Channel.BUFFERED)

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
        if ((step as? Step.Confirm)?.adding != true) step = null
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
        Kith.find(info.host)?.let {
            step = null
            openRequests.trySend(it)
            return
        }
        Log.i(TAG, "ADD_CONFIRM host=${info.host} invite=${info.hasInvite}")
        step = Step.Confirm(link, info, Kith.defaultName(info.endpointId))
    }

    fun confirm() {
        val confirm = step as? Step.Confirm ?: return
        if (confirm.adding) return
        step = confirm.copy(adding = true, error = null)
        viewModelScope.launch {
            try {
                val app = Kith.add(confirm.link, confirm.info, confirm.name)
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

    fun remove(app: SavedApp) {
        removing = null
        Kith.remove(app.host)
    }
}
