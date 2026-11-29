package com.bukholm.kith

import android.content.Context
import android.net.Uri
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.tunnel_ffi.AddOutcome
import uniffi.tunnel_ffi.AddPlan
import uniffi.tunnel_ffi.AddRefusal
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.PlannedAdd
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.TunnelException
import java.io.File
import java.io.IOException

/**
 * What the add flow ([HomeModel]) needs from the tunnel and the app list:
 * [Kith] and the tunnel's functions, or a fake in tests. What a link or
 * file means is the tunnel's decision ([plan]); this shows it.
 */
interface AddBackend {
    /** The tunnel's `plan_add`; reads a file. */
    suspend fun plan(link: String): AddPlan
    fun copyBundle(context: Context, uri: Uri): File
    fun describe(e: Throwable): String
    suspend fun probe(link: String): ProbeResult
    suspend fun add(plan: PlannedAdd, name: String?): AddOutcome
}

/** The real [AddBackend]. */
object KithAddBackend : AddBackend {
    override suspend fun plan(link: String): AddPlan = Kith.planAdd(link)
    override fun copyBundle(context: Context, uri: Uri): File = Bundles.copy(context, uri)
    override fun describe(e: Throwable): String = Kith.describe(e)
    override suspend fun probe(link: String): ProbeResult = Kith.probe(link)
    override suspend fun add(plan: PlannedAdd, name: String?): AddOutcome = Kith.addPlanned(plan, name)
}

/**
 * The home screen's state: the add flow (paste or open a `.kith` file,
 * then confirm) and the app dialogs (info, clear data, remove:
 * [AppDialogHost]). Adding runs in [viewModelScope], so it survives the
 * activity being recreated.
 */
class HomeModel(private val kith: AddBackend = KithAddBackend) : ViewModel() {
    sealed interface Step {
        /** The paste field, with the error from the last attempt. */
        data class Paste(val text: String = "", val error: String? = null) : Step

        /** Copying and reading a `.kith` file. */
        data object Reading : Step

        /** A `.kith` file that can't be added, and why. */
        data class Failed(val message: String) : Step

        /**
         * What's about to be added ([plan], the tunnel's); [name] is
         * editable. Without an invite the server is probed first: [probe]
         * is its answer, null while waiting (adding is allowed either way:
         * the server may just be offline).
         */
        data class Confirm(
            val plan: PlannedAdd,
            val name: String = plan.name,
            val probe: ProbeResult? = null,
            val adding: Boolean = false,
            val error: String? = null,
        ) : Step {
            val link: String get() = plan.link
            val info: LinkInfo get() = plan.info

            /**
             * The app is on the list already: the link has an invite, so
             * adding pairs it again, or [bundle] has a newer version of it,
             * or ([newSource]) it's the signed app's link with another
             * source, to update it from.
             */
            val saved: Boolean get() = plan.saved != null
            val newSource: Boolean get() = plan.newSource
            val bundle: BundleFile? get() = plan.bundle?.let { BundleFile(plan.link, it.version, it.files, it.installed) }
        }
    }

    /**
     * A `.kith` file being added: [path] is a copy in the cache, deleted
     * once added or dismissed. [installed]: the version this phone has.
     */
    data class BundleFile(val path: String, val version: ULong, val files: UInt, val installed: ULong?)

    /** An app to open; [reload] if its window may show an older version. */
    data class Open(val app: SavedApp, val reload: Boolean = false)

    var step by mutableStateOf<Step?>(null)
        private set

    /** The open app dialog, if any. */
    var dialog by mutableStateOf<AppDialog?>(null)

    private val openRequests = Channel<Open>(Channel.BUFFERED)
    private var probing: Job? = null
    private var reading: Job? = null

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
        val current = step
        if ((current as? Step.Confirm)?.adding != true) {
            probing?.cancel()
            reading?.cancel()
            (current as? Step.Confirm)?.bundle?.let { File(it.path).delete() }
            step = null
        }
    }

    /**
     * A link from the paste field, a `kith://add` intent or a link to an
     * unknown `.alt` host: confirm it, or open the app if it's saved.
     */
    fun submit(text: String) {
        val link = text.trim()
        if ((step as? Step.Confirm)?.adding == true) return
        probing?.cancel()
        reading?.cancel()
        reading = viewModelScope.launch {
            val plan = try {
                kith.plan(link)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "ADD_INVALID $e")
                step = Step.Paste(link, kith.describe(e))
                return@launch
            }
            show(plan)
        }
    }

    /**
     * A `.kith` file, opened from another app or picked: copied to the
     * cache, checked, then confirmed (or the saved app opened, if the
     * phone has this version already).
     */
    fun openBundle(context: Context, uri: Uri) {
        if ((step as? Step.Confirm)?.adding == true) return
        probing?.cancel()
        reading?.cancel()
        (step as? Step.Confirm)?.bundle?.let { File(it.path).delete() }
        step = Step.Reading
        reading = viewModelScope.launch {
            val copy = try {
                withContext(Dispatchers.IO) { kith.copyBundle(context, uri) }
            } catch (e: CancellationException) {
                throw e
            } catch (e: IOException) {
                Log.w(TAG, "BUNDLE_INVALID ${e::class.simpleName}: ${e.message}")
                step = Step.Failed("Couldn't read the file.")
                return@launch
            }
            val plan = try {
                kith.plan(copy.path)
            } catch (e: CancellationException) {
                copy.delete()
                throw e
            } catch (e: Exception) {
                copy.delete()
                Log.w(TAG, "BUNDLE_INVALID ${e::class.simpleName}: ${e.message}")
                step = Step.Failed(
                    when (e) {
                        is IOException -> "Couldn't read the file."
                        is TunnelException.InvalidApp -> "This file isn't a Kith app, or it is damaged."
                        else -> kith.describe(e)
                    },
                )
                return@launch
            }
            if (plan !is AddPlan.Confirm) copy.delete()
            show(plan)
        }
    }

    private fun show(plan: AddPlan) {
        when (plan) {
            is AddPlan.Open -> {
                Log.i(TAG, "ADD_OPEN host=${plan.app.host}")
                step = null
                openRequests.trySend(Open(plan.app))
            }
            is AddPlan.Refused -> {
                val reason = plan.reason
                Log.i(TAG, "ADD_REFUSED $reason")
                step = Step.Failed(
                    when (reason) {
                        is AddRefusal.ServerAppAsFile ->
                            "This file has ${reason.label}, which is on your list as an app its server serves. " +
                                "Kith can't switch an app from its server to a file yet."
                    },
                )
            }
            is AddPlan.Confirm -> {
                val planned = plan.plan
                Log.i(
                    TAG,
                    "ADD_CONFIRM host=${planned.info.host} invite=${planned.info.hasInvite} " +
                        "saved=${planned.saved != null} newSource=${planned.newSource} " +
                        "bundle=${planned.bundle?.version} installed=${planned.bundle?.installed}",
                )
                step = Step.Confirm(planned)
                if (planned.probe) probe(planned.link)
            }
        }
    }

    private fun probe(link: String) {
        probing = viewModelScope.launch {
            val result = try {
                kith.probe(link)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                ProbeResult.Unreachable(kith.describe(e))
            }
            Log.i(TAG, "ADD_PROBE ${result.label()}")
            (step as? Step.Confirm)?.takeIf { it.link == link }?.let { step = it.copy(probe = result) }
        }
    }

    fun confirm() {
        val confirm = step as? Step.Confirm ?: return
        if (confirm.adding) return
        step = confirm.copy(adding = true, error = null)
        viewModelScope.launch {
            try {
                val outcome = kith.add(confirm.plan, confirm.name)
                step = null
                openRequests.send(Open(outcome.app, reload = outcome.staged))
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "ADD_FAILED ${e::class.simpleName}: ${e.message}")
                // The tunnel deleted a bundle's copy: it can't be tried again.
                step = if (confirm.bundle != null) {
                    Step.Failed(
                        if (e is TunnelException.InvalidApp) {
                            "This file isn't a Kith app, or it is damaged."
                        } else {
                            kith.describe(e)
                        },
                    )
                } else {
                    confirm.copy(adding = false, error = kith.describe(e))
                }
            }
        }
    }
}
