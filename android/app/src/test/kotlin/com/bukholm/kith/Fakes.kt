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

    fun irohInfo(invite: Boolean = true) = LinkInfo(
        host = IROH, endpointId = IROH_ID, fingerprint = fingerprint(IROH_ID), defaultName = defaultName(IROH_ID),
        hasInvite = invite, savedLink = "kith://add?ticket=t", signed = false, source = null,
    )

    fun signedInfo(source: String? = SOURCE) = LinkInfo(
        host = SIGNED, endpointId = SIGNED_ID, fingerprint = fingerprint(SIGNED_ID), defaultName = defaultName(SIGNED_ID),
        hasInvite = false, savedLink = "kith://add?app=$SIGNED_ID", signed = true, source = source,
    )

    fun irohApp(name: String = "Notes") = app(host = IROH, link = "kith://add?ticket=t", name = name, added = 1)

    fun signedApp(name: String = "Recipes") = app(
        host = SIGNED, link = "kith://add?app=$SIGNED_ID&src=https%3A%2F%2Fexample.com%2Fnotes%2F", name = name, added = 2,
    )

    /** As the tunnel's list has it (without a manifest), as far as tests look. */
    fun app(host: String, link: String, name: String, added: Long, named: Boolean = true, lastSeen: Long? = null): SavedApp {
        val endpointId = host.removeSuffix(".alt")
        val signed = link.startsWith("kith://add?app=")
        return SavedApp(
            host = host, link = link, name = name, named = named, addedMs = added, lastSeenMs = lastSeen,
            endpointId = endpointId, fingerprint = fingerprint(endpointId), signed = signed,
            local = signed && "&src=" !in link, label = name, shortLabel = name, display = Display.BROWSER,
            barShown = true, startUrl = "https://$host/",
        )
    }

    /** The tunnel's (tests don't load it). */
    fun fingerprint(endpointId: String) = endpointId.take(8).chunked(4).joinToString("-")

    fun defaultName(endpointId: String) = "App ${fingerprint(endpointId)}"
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
    override fun defaultName(endpointId: String) = Sample.defaultName(endpointId)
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
        return Sample.app(host = info.host, link = info.savedLink, name = name ?: defaultName(info.endpointId), added = 3)
            .also { apps += it }
    }
}
