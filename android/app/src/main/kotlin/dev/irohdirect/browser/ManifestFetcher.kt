package dev.irohdirect.browser

import android.util.Log
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoWebExecutor
import org.mozilla.geckoview.WebRequest
import java.io.ByteArrayOutputStream
import kotlin.time.Duration.Companion.seconds

/**
 * Our own manifest and icon fetches, through Gecko ([GeckoWebExecutor]),
 * so they go through the extension's proxy and the tunnel like the page's
 * own requests. Used when no page is loaded yet (right after adding an
 * app) and to pick up what Gecko's processed manifest drops
 * (display_override).
 *
 * Only ever requests the app's own origin: redirects are followed by hand
 * (at most [MAX_REDIRECTS], same origin only), and the manifest and icon
 * URLs must be on it too. Anonymous (no cookies), as the spec fetches
 * manifests. Bodies are capped while reading.
 *
 * Call from the main thread.
 */
class ManifestFetcher(runtime: GeckoRuntime) {
    private val executor = GeckoWebExecutor(runtime)

    /** A response whose body was read (up to a cap). */
    private class Fetched(val status: Int, val headers: Map<String, String>, val body: ByteArray) {
        fun header(name: String): String? = headers.entries.find { it.key.equals(name, ignoreCase = true) }?.value
    }

    /**
     * The manifest [host]'s start page links to, or null if there is none
     * or it couldn't be fetched (logged as `MANIFEST_FETCH host=… result=…`).
     */
    suspend fun manifest(host: String): AppManifest? {
        val outcome = withTimeoutOrNull(TIMEOUT) {
            try {
                Result.success(fetchManifest(host))
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Result.failure(e)
            }
        }
        return when {
            outcome == null -> null.also { Log.w(TAG, "MANIFEST_FETCH host=$host result=timeout") }
            outcome.isFailure -> null.also { Log.w(TAG, "MANIFEST_FETCH host=$host result=failed (${outcome.exceptionOrNull()})") }
            else -> outcome.getOrNull()
        }
    }

    private suspend fun fetchManifest(host: String): AppManifest? {
        var url = "http://$host/"
        var page: Fetched? = null
        for (hop in 0..MAX_REDIRECTS) {
            val response = get(url, "text/html,application/xhtml+xml", MAX_HTML, truncate = true) ?: return null
            if (response.status !in 300..399) {
                page = response
                break
            }
            val next = response.header("Location")?.let { appUrl(it, url, host) }
            if (next == null) {
                Log.w(TAG, "MANIFEST_FETCH host=$host result=redirect_off_origin")
                return null
            }
            url = next
        }
        if (page == null || page.status !in 200..299) {
            Log.w(TAG, "MANIFEST_FETCH host=$host result=page_status_${page?.status ?: "redirects"}")
            return null
        }
        val href = findManifestLink(page.body.decodeToString())
        if (href == null) {
            Log.i(TAG, "MANIFEST_FETCH host=$host result=no_manifest_link")
            return null
        }
        val manifestUrl = appUrl(href, url, host)
        if (manifestUrl == null) {
            Log.w(TAG, "MANIFEST_FETCH host=$host result=manifest_off_origin")
            return null
        }
        val response = get(manifestUrl, "application/manifest+json,application/json", MAX_MANIFEST, truncate = false)
        if (response == null || response.status !in 200..299) {
            Log.w(TAG, "MANIFEST_FETCH host=$host result=manifest_status_${response?.status ?: "too_big"}")
            return null
        }
        val json = JSONObject(response.body.decodeToString())
        Log.i(TAG, "MANIFEST_FETCH host=$host result=ok url=$manifestUrl")
        return AppManifest.fromRaw(json, manifestUrl, host)
    }

    /**
     * An icon's bytes (at most [MAX_ICON]), or null. [src] must be on
     * [host]'s origin; redirects aren't followed.
     */
    suspend fun icon(host: String, src: String): ByteArray? {
        val url = appUrl(src, null, host) ?: return null
        return withTimeoutOrNull(TIMEOUT) {
            try {
                val response = get(url, "image/png,image/webp,image/*;q=0.8", MAX_ICON, truncate = false)
                when {
                    response == null -> {
                        Log.w(TAG, "ICON_FETCH host=$host result=too_big src=$url")
                        null
                    }
                    response.status !in 200..299 -> {
                        Log.w(TAG, "ICON_FETCH host=$host result=status_${response.status} src=$url")
                        null
                    }
                    else -> response.body
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "ICON_FETCH host=$host result=failed ($e) src=$url")
                null
            }
        }
    }

    /**
     * GETs [url] without following redirects. Reads at most [max] bytes of
     * the body: beyond that, keeps what it has if [truncate], else returns
     * null.
     */
    private suspend fun get(url: String, accept: String, max: Int, truncate: Boolean): Fetched? {
        val request = WebRequest.Builder(url)
            .method("GET")
            .header("Accept", accept)
            .cacheMode(WebRequest.CACHE_MODE_NO_CACHE)
            .build()
        val response = executor.fetch(
            request,
            GeckoWebExecutor.FETCH_FLAGS_NO_REDIRECTS or GeckoWebExecutor.FETCH_FLAGS_ANONYMOUS,
        ).await() ?: return null
        val body = withContext(Dispatchers.IO) {
            response.body?.use { stream ->
                response.setReadTimeoutMillis(READ_TIMEOUT_MS)
                val out = ByteArrayOutputStream()
                val buffer = ByteArray(16 * 1024)
                while (true) {
                    val n = stream.read(buffer)
                    if (n < 0) break
                    val room = max - out.size()
                    if (n > room) {
                        if (!truncate) return@withContext null
                        out.write(buffer, 0, room)
                        break
                    }
                    out.write(buffer, 0, n)
                }
                out.toByteArray()
            } ?: ByteArray(0)
        } ?: return null
        return Fetched(response.statusCode, response.headers, body)
    }

    private companion object {
        const val MAX_REDIRECTS = 3
        const val MAX_HTML = 512 * 1024
        const val MAX_MANIFEST = 256 * 1024
        const val MAX_ICON = 1024 * 1024
        const val READ_TIMEOUT_MS = 20_000L
        /** A dial can take 15 s on its own; then up to five requests. */
        val TIMEOUT = 60.seconds
    }
}

/** A `<link …>` tag (no `>` inside attribute values, as in practice). */
private val LINK_TAG = Regex("<link\\b([^>]*)>", RegexOption.IGNORE_CASE)
private val ATTRIBUTE = Regex("([^\\s=/>\"']+)(?:\\s*=\\s*(\"[^\"]*\"|'[^']*'|[^\\s>]+))?")

/**
 * The href of the first `<link rel="manifest">` in [html] (rel is a token
 * list; the href is entity-decoded), or null.
 */
fun findManifestLink(html: String): String? {
    for (tag in LINK_TAG.findAll(html)) {
        val attributes = ATTRIBUTE.findAll(tag.groupValues[1]).associate { match ->
            match.groupValues[1].lowercase() to decodeEntities(match.groupValues[2].trim('"', '\''))
        }
        val rel = attributes["rel"]?.lowercase()?.split(Regex("\\s+")) ?: continue
        if ("manifest" !in rel) continue
        return attributes["href"]?.trim()?.takeIf { it.isNotEmpty() }
    }
    return null
}

/** The entities an href plausibly has: named &amp; &lt; &gt; &quot; &apos; and numeric ones. */
private fun decodeEntities(text: String): String =
    Regex("&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|amp|lt|gt|quot|apos);").replace(text) { m ->
        val entity = m.groupValues[1]
        when {
            entity.startsWith("#x") || entity.startsWith("#X") -> codePoint(entity.substring(2).toInt(16))
            entity.startsWith("#") -> codePoint(entity.substring(1).toInt())
            else -> mapOf("amp" to "&", "lt" to "<", "gt" to ">", "quot" to "\"", "apos" to "'")[entity]!!
        } ?: m.value
    }

private fun codePoint(cp: Int): String? = if (Character.isValidCodePoint(cp)) String(Character.toChars(cp)) else null
