package com.bukholm.kith

import android.content.Context
import android.net.Uri
import kotlinx.coroutines.CompletableDeferred
import uniffi.tunnel_ffi.BundleInfo
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.ProbeResult
import uniffi.tunnel_ffi.UpdateResult
import java.io.File

/** Apps and links for tests: an iroh app and a signed one. */
object Sample {
    const val IROH_ID = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio"
    const val SIGNED_ID = "dbctid3oqx1hcb9pgknzzpiu3t5sb4kxc5m5gz6mrqiwe7qnmwro"
    const val IROH = "$IROH_ID.alt"
    const val SIGNED = "$SIGNED_ID.alt"
    const val INVITE_LINK = "kith://add?ticket=t&invite=i"
    const val SOURCE = "https://example.com/notes/"

    fun irohInfo(invite: Boolean = true) =
        LinkInfo(host = IROH, endpointId = IROH_ID, hasInvite = invite, savedLink = "kith://add?ticket=t", signed = false, source = null)

    fun signedInfo(source: String? = SOURCE) = LinkInfo(
        host = SIGNED, endpointId = SIGNED_ID, hasInvite = false, savedLink = "kith://add?app=$SIGNED_ID",
        signed = true, source = source,
    )

    fun irohApp(name: String = "Notes") =
        SavedApp(host = IROH, link = "kith://add?ticket=t", name = name, added = 1, named = true)

    fun signedApp(name: String = "Recipes") = SavedApp(
        host = SIGNED, link = "kith://add?app=$SIGNED_ID&src=https%3A%2F%2Fexample.com%2Fnotes%2F",
        name = name, added = 2, named = true,
    )
}

/**
 * An [AddBackend] that knows the links in [links], has [apps] on its
 * list, and records what it was asked to do. Calls that reach a server
 * wait for [probeAnswer] and [addAnswer].
 */
class FakeAddBackend(
    var links: Map<String, LinkInfo> = emptyMap(),
    val apps: MutableList<SavedApp> = mutableListOf(),
    var sources: Map<String, String> = emptyMap(),
) : AddBackend {
    val probeAnswer = CompletableDeferred<ProbeResult>()
    val addAnswer = CompletableDeferred<Unit>()
    val added = mutableListOf<Triple<String, LinkInfo, String?>>()
    val updated = mutableListOf<Pair<String, String>>()
    val probed = mutableListOf<String>()

    override fun inspectLink(link: String) = links[link] ?: throw IllegalArgumentException("not a link: $link")
    override fun inspectBundle(path: String): BundleInfo = error("no bundles here")
    override fun copyBundle(context: Context, uri: Uri): File = error("no bundles here")
    override fun find(host: String) = apps.find { it.host == host }
    override fun signedSource(host: String) = sources[host]
    override fun defaultName(endpointId: String) = com.bukholm.kith.defaultName(endpointId)
    override fun describe(e: Throwable) = "Failed: ${e.message}"

    override suspend fun probe(link: String): ProbeResult {
        probed += link
        return probeAnswer.await()
    }

    override suspend fun installedVersion(host: String): ULong? = null

    override suspend fun updateFrom(host: String, link: String): UpdateResult {
        updated += host to link
        addAnswer.await()
        return UpdateResult.Staged(2u)
    }

    override suspend fun addBundle(path: String, info: LinkInfo, name: String?) = error("no bundles here")

    override suspend fun add(link: String, info: LinkInfo, name: String?): SavedApp {
        added += Triple(link, info, name)
        addAnswer.await()
        return SavedApp(host = info.host, link = info.savedLink, name = name ?: defaultName(info.endpointId), added = 3)
            .also { apps += it }
    }
}
