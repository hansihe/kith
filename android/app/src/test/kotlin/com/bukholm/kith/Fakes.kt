package com.bukholm.kith

import android.content.Context
import android.net.Uri
import kotlinx.coroutines.CompletableDeferred
import uniffi.tunnel_ffi.AddOutcome
import uniffi.tunnel_ffi.AddPlan
import uniffi.tunnel_ffi.GeneratedIcon
import uniffi.tunnel_ffi.LinkInfo
import uniffi.tunnel_ffi.PlannedAdd
import uniffi.tunnel_ffi.ProbeResult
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
            generatedIcon = GeneratedIcon(
                text = name.take(1).uppercase(),
                background = PALETTE[Math.floorMod(endpointId.hashCode(), PALETTE.size)],
                foreground = 0xFFFFFFFFu,
            ),
        )
    }

    /**
     * The tunnel's plan for [link]: confirm adding [info], probing a
     * server's link without an invite, as the tunnel does.
     */
    fun confirm(link: String, info: LinkInfo, saved: SavedApp? = null, newSource: Boolean = false): AddPlan = AddPlan.Confirm(
        PlannedAdd(
            link = link, info = info, saved = saved, newSource = newSource, bundle = null,
            probe = !info.hasInvite && !info.signed, name = saved?.label ?: info.defaultName,
        ),
    )

    /** Some of the tunnel's generated icon colours. */
    private val PALETTE = listOf(0xFF3F51B5u, 0xFF00796Bu, 0xFFC2185Bu)

    /** The tunnel's (tests don't load it). */
    fun fingerprint(endpointId: String) = endpointId.take(8).chunked(4).joinToString("-")

    fun defaultName(endpointId: String) = "App ${fingerprint(endpointId)}"
}

/**
 * An [AddBackend] whose tunnel plans the links in [plans] (others aren't
 * links), and records what it was asked to do. Calls that reach a server
 * wait for [probeAnswer] and [addAnswer].
 */
class FakeAddBackend(var plans: Map<String, AddPlan> = emptyMap()) : AddBackend {
    val probeAnswer = CompletableDeferred<ProbeResult>()
    val addAnswer = CompletableDeferred<Unit>()
    val added = mutableListOf<Pair<PlannedAdd, String?>>()
    val probed = mutableListOf<String>()

    override suspend fun plan(link: String): AddPlan = plans[link] ?: throw IllegalArgumentException("not a link: $link")
    override fun copyBundle(context: Context, uri: Uri): File = error("no bundles here")
    override fun describe(e: Throwable): String = "Failed: ${e.message}"

    override suspend fun probe(link: String): ProbeResult {
        probed += link
        return probeAnswer.await()
    }

    override suspend fun add(plan: PlannedAdd, name: String?): AddOutcome {
        added += plan to name
        addAnswer.await()
        val app = plan.saved ?: Sample.app(
            host = plan.info.host, link = plan.info.savedLink, name = name?.trim() ?: plan.info.defaultName, added = 3,
        )
        return AddOutcome(app, added = plan.saved == null, staged = plan.newSource || plan.bundle != null)
    }
}
