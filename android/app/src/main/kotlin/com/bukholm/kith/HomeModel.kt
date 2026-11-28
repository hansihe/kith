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
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.TunnelException
import uniffi.tunnel_ffi.inspectBundle
import uniffi.tunnel_ffi.inspectLink
import java.io.File
import java.io.IOException

/**
 * The home screen's state: the add flow (paste or open a `.kith` file,
 * then confirm) and the app dialogs (info, clear data, remove:
 * [AppDialogHost]). Adding runs in [viewModelScope], so it survives the
 * activity being recreated.
 */
class HomeModel : ViewModel() {
    sealed interface Step {
        /** The paste field, with the error from the last attempt. */
        data class Paste(val text: String = "", val error: String? = null) : Step

        /** Copying and reading a `.kith` file. */
        data object Reading : Step

        /** A `.kith` file that can't be added, and why. */
        data class Failed(val message: String) : Step

        /**
         * What's about to be added; [name] is editable. Without an invite
         * the server is probed first: [probe] is its answer, null while
         * waiting (adding is allowed either way: the server may just be
         * offline). [saved]: the app is on the list already and the link
         * has an invite, so adding pairs it again, or [bundle] has a
         * newer version of it.
         */
        data class Confirm(
            val link: String,
            val info: LinkInfo,
            val name: String,
            val saved: Boolean = false,
            val probe: ProbeResult? = null,
            val adding: Boolean = false,
            val error: String? = null,
            val bundle: BundleFile? = null,
        ) : Step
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
            openRequests.trySend(Open(saved))
            return
        }
        Log.i(TAG, "ADD_CONFIRM host=${info.host} invite=${info.hasInvite} saved=${saved != null}")
        step = Step.Confirm(link, info, saved?.label ?: Kith.defaultName(info.endpointId), saved = saved != null)
        probing?.cancel()
        // A signed app has no server to ask: adding fetches and checks it.
        if (!info.hasInvite && !info.signed) probe(link)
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
            val next = try {
                readBundle(context, uri)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "BUNDLE_INVALID ${e::class.simpleName}: ${e.message}")
                Step.Failed(
                    when (e) {
                        is IOException -> "Couldn't read the file."
                        is TunnelException.InvalidApp -> "This file isn't a Kith app, or it is damaged."
                        else -> Kith.describe(e)
                    },
                )
            }
            if (step == Step.Reading) step = next else (next as? Step.Confirm)?.bundle?.let { File(it.path).delete() }
        }
    }

    private suspend fun readBundle(context: Context, uri: Uri): Step? {
        val copy = withContext(Dispatchers.IO) { copyBundle(context, uri) }
        try {
            val bundle = withContext(Dispatchers.IO) { inspectBundle(copy.path) }
            val info = bundle.app
            val saved = Kith.find(info.host)
            if (saved != null && !saved.signed) {
                copy.delete()
                Log.i(TAG, "BUNDLE_REFUSED host=${info.host}: an iroh app")
                return Step.Failed(
                    "This file has ${saved.label}, which is on your list as an app its server serves. " +
                        "Kith can't switch an app from its server to a file yet.",
                )
            }
            val installed = saved?.let { Kith.signedApp(it.host)?.version }
            Log.i(TAG, "BUNDLE_CONFIRM host=${info.host} version=${bundle.version} installed=$installed")
            if (saved != null && installed != null && bundle.version <= installed) {
                copy.delete()
                openRequests.send(Open(saved))
                return null
            }
            return Step.Confirm(
                link = info.savedLink,
                info = info,
                name = saved?.label ?: Kith.defaultName(info.endpointId),
                saved = saved != null,
                bundle = BundleFile(copy.path, bundle.version, bundle.files, installed),
            )
        } catch (e: Throwable) {
            copy.delete()
            throw e
        }
    }

    /** Copies [uri] into the cache: the tunnel reads a file, and needs to seek in it. */
    private fun copyBundle(context: Context, uri: Uri): File {
        val dir = File(context.cacheDir, BUNDLE_DIR)
        // One file at a time: leftovers of earlier ones go.
        dir.listFiles()?.forEach { it.delete() }
        dir.mkdirs()
        val copy = File.createTempFile("bundle", ".kith", dir)
        try {
            val input = context.contentResolver.openInputStream(uri) ?: throw IOException("no stream for $uri")
            input.use { inp ->
                copy.outputStream().use { out ->
                    val buf = ByteArray(64 * 1024)
                    var total = 0L
                    while (true) {
                        val n = inp.read(buf)
                        if (n < 0) break
                        total += n
                        if (total > MAX_BUNDLE_BYTES) throw IOException("larger than $MAX_BUNDLE_BYTES bytes")
                        out.write(buf, 0, n)
                    }
                }
            }
        } catch (e: Throwable) {
            copy.delete()
            throw e
        }
        return copy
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
                val open = when (val bundle = confirm.bundle) {
                    null -> Open(Kith.add(confirm.link, confirm.info, typed))
                    else -> Kith.addBundle(bundle.path, confirm.info, typed).let { (app, staged) -> Open(app, staged) }
                }
                step = null
                openRequests.send(open)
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
                            Kith.describe(e)
                        },
                    )
                } else {
                    confirm.copy(adding = false, error = Kith.describe(e))
                }
            }
        }
    }

    private companion object {
        const val BUNDLE_DIR = "bundles"

        /** The largest `.kith` file copied: well beyond any web app. */
        const val MAX_BUNDLE_BYTES = 1L shl 30
    }
}
