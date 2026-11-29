package com.bukholm.kith

import android.content.pm.ActivityInfo
import org.json.JSONArray
import org.json.JSONObject
import java.net.URI

/*
 * Web app manifests: the validated model, parsing (Gecko's processed
 * manifest, or the raw JSON our own fetch gets) and the cache format.
 *
 * Everything in a manifest comes from the server, so it's untrusted: names
 * lose control and bidi characters and are capped, colours must be strict
 * hex, URLs must be on the app's own origin (http, its host, port 80), and
 * unknown display modes and orientations are dropped. Pure functions: no
 * Context, no I/O.
 */

/** The display modes we support (the spec's four). */
enum class Display(val value: String) {
    FULLSCREEN("fullscreen"),
    STANDALONE("standalone"),
    MINIMAL_UI("minimal-ui"),
    BROWSER("browser"),
    ;

    /** Whether this mode gets our navigation bar (without an override). */
    val hasBar: Boolean get() = this == MINIMAL_UI || this == BROWSER

    companion object {
        fun of(value: String?): Display? = value?.trim()?.lowercase()?.let { v -> entries.find { it.value == v } }
    }
}

/** An icon the manifest offers, as chosen by [chooseIcon]. */
data class CachedIcon(
    /** Absolute, same-origin URL. */
    val src: String,
    /** The largest size the manifest declares for it, if any. */
    val size: Int?,
    /** Its PNG in the app's icons directory, once downloaded. */
    val file: String? = null,
)

/** Which icon: the plain one (purpose "any") or the maskable one. */
enum class IconKind(val purpose: String) { ANY("any"), MASKABLE("maskable") }

/**
 * An app's manifest, validated. [source] says where it came from: Gecko's
 * processed manifest (never has [displayOverride]) or our own fetch.
 */
data class AppManifest(
    val name: String? = null,
    val shortName: String? = null,
    /** Same-origin only. */
    val startUrl: String? = null,
    /** Stored, not enforced: the window never leaves the origin anyway. */
    val scope: String? = null,
    /** Null: not given (the spec's default is browser). */
    val display: Display? = null,
    /** Only the modes we support, in order. */
    val displayOverride: List<Display> = emptyList(),
    /** One of the spec's orientation values, lowercase. */
    val orientation: String? = null,
    /** Opaque ARGB. */
    val themeColor: Int? = null,
    /** Opaque ARGB. */
    val backgroundColor: Int? = null,
    val icon: CachedIcon? = null,
    val maskable: CachedIcon? = null,
    val source: Source = Source.GECKO,
) {
    enum class Source(val value: String) { GECKO("gecko"), FETCH("fetch") }

    /** The first supported mode of display_override, else display, else browser. */
    val effectiveDisplay: Display get() = displayOverride.firstOrNull() ?: display ?: Display.BROWSER

    /** For `Activity.requestedOrientation`. */
    val screenOrientation: Int get() = screenOrientation(orientation)

    fun icon(kind: IconKind): CachedIcon? = when (kind) {
        IconKind.ANY -> icon
        IconKind.MASKABLE -> maskable
    }

    fun withIcon(kind: IconKind, icon: CachedIcon?): AppManifest = when (kind) {
        IconKind.ANY -> copy(icon = icon)
        IconKind.MASKABLE -> copy(maskable = icon)
    }

    /**
     * Same content as [other], ignoring display_override (Gecko never has
     * it), the source and which icon files are downloaded.
     */
    fun sameAs(other: AppManifest): Boolean = comparable() == other.comparable()

    private fun comparable() = copy(
        displayOverride = emptyList(),
        icon = icon?.copy(file = null),
        maskable = maskable?.copy(file = null),
        source = Source.GECKO,
    )

    /** Keeps [cached]'s downloaded icon files where the chosen src is the same. */
    fun keepingFilesOf(cached: AppManifest?): AppManifest = copy(
        icon = icon?.keepingFileOf(cached?.icon),
        maskable = maskable?.keepingFileOf(cached?.maskable),
    )

    /** The cache format (see [AppStore]); [fromCache] reads it back. */
    fun toJson(): JSONObject = JSONObject().apply {
        put("source", source.value)
        name?.let { put("name", it) }
        shortName?.let { put("shortName", it) }
        startUrl?.let { put("startUrl", it) }
        scope?.let { put("scope", it) }
        display?.let { put("display", it.value) }
        if (displayOverride.isNotEmpty()) put("displayOverride", JSONArray(displayOverride.map { it.value }))
        orientation?.let { put("orientation", it) }
        themeColor?.let { put("themeColor", colorString(it)) }
        backgroundColor?.let { put("backgroundColor", colorString(it)) }
        icon?.let { put("icon", it.toJson()) }
        maskable?.let { put("maskable", it.toJson()) }
    }

    companion object {
        /**
         * Gecko's processed manifest (`ContentDelegate.onWebAppManifest`):
         * absolute URLs, sizes and purpose as arrays, colours as
         * `#aarrggbb` (GeckoView reorders Gecko's `#rrggbbaa` for
         * Android's `Color.parseColor`). Null if its start_url isn't on
         * [host]'s origin (not this app's manifest).
         */
        fun fromGecko(json: JSONObject, host: String): AppManifest? {
            val start = json.optStringOrNull("start_url")
            if (start != null && appUrl(start, null, host) == null) return null
            return parse(json, base = null, host = host, source = Source.GECKO)
        }

        /**
         * A manifest as served: relative URLs resolve against
         * [manifestUrl], sizes and purpose are space-separated strings.
         */
        fun fromRaw(json: JSONObject, manifestUrl: String, host: String): AppManifest =
            parse(json, base = manifestUrl, host = host, source = Source.FETCH)

        private fun parse(json: JSONObject, base: String?, host: String, source: Source): AppManifest {
            val icons = iconCandidates(json.opt("icons"), base, host)
            return AppManifest(
                name = cleanName(json.optStringOrNull("name"), MAX_NAME),
                shortName = cleanName(json.optStringOrNull("short_name"), MAX_SHORT_NAME),
                startUrl = json.optStringOrNull("start_url")?.let { appUrl(it, base, host) },
                scope = json.optStringOrNull("scope")?.let { appUrl(it, base, host) },
                display = Display.of(json.optStringOrNull("display")),
                displayOverride = displayList(json.opt("display_override")),
                orientation = orientation(json.optStringOrNull("orientation")),
                themeColor = parseColor(json.optStringOrNull("theme_color"), alphaFirst = source == Source.GECKO),
                backgroundColor = parseColor(json.optStringOrNull("background_color"), alphaFirst = source == Source.GECKO),
                icon = chooseIcon(icons, IconKind.ANY),
                maskable = chooseIcon(icons, IconKind.MASKABLE),
                source = source,
            )
        }

        /** Our own cache entry (validated again: it's only a file). */
        fun fromCache(json: JSONObject, host: String): AppManifest = AppManifest(
            name = cleanName(json.optStringOrNull("name"), MAX_NAME),
            shortName = cleanName(json.optStringOrNull("shortName"), MAX_SHORT_NAME),
            startUrl = json.optStringOrNull("startUrl")?.let { appUrl(it, null, host) },
            scope = json.optStringOrNull("scope")?.let { appUrl(it, null, host) },
            display = Display.of(json.optStringOrNull("display")),
            displayOverride = displayList(json.opt("displayOverride")),
            orientation = orientation(json.optStringOrNull("orientation")),
            themeColor = parseColor(json.optStringOrNull("themeColor")),
            backgroundColor = parseColor(json.optStringOrNull("backgroundColor")),
            icon = json.optJSONObject("icon")?.let { cachedIcon(it, host) },
            maskable = json.optJSONObject("maskable")?.let { cachedIcon(it, host) },
            source = if (json.optString("source") == Source.FETCH.value) Source.FETCH else Source.GECKO,
        )

        private fun cachedIcon(json: JSONObject, host: String): CachedIcon? {
            val src = json.optStringOrNull("src")?.let { appUrl(it, null, host) } ?: return null
            return CachedIcon(
                src = src,
                size = json.optInt("size", 0).takeIf { it > 0 },
                file = json.optStringOrNull("file")?.takeIf { isIconFileName(it) },
            )
        }
    }
}

private fun CachedIcon.keepingFileOf(cached: CachedIcon?): CachedIcon =
    if (file == null && cached != null && cached.src == src) copy(file = cached.file) else this

private fun CachedIcon.toJson(): JSONObject = JSONObject().apply {
    put("src", src)
    size?.let { put("size", it) }
    file?.let { put("file", it) }
}

const val MAX_NAME = 60
const val MAX_SHORT_NAME = 30
private const val MAX_ICONS = 100
private const val MAX_TOKENS = 20
private const val MAX_DISPLAY_OVERRIDE = 16

/** Icon files are ours: `<kind>-<hash>.png`. */
fun isIconFileName(name: String): Boolean = Regex("[a-z]+-[0-9a-f]{1,16}\\.png").matches(name)

private fun JSONObject.optStringOrNull(key: String): String? = (opt(key) as? String)

/** Bidi controls and overrides a name could use to disguise itself. */
private val BIDI_CONTROLS = setOf(0x200E, 0x200F, 0x061C) + (0x202A..0x202E) + (0x2066..0x2069)

/**
 * A name from the server, safe to show: no C0/C1 controls or bidi
 * controls, whitespace collapsed and trimmed, at most [max] code points.
 * Null if nothing is left.
 */
fun cleanName(raw: String?, max: Int): String? {
    if (raw == null) return null
    val out = StringBuilder()
    var space = false
    var i = 0
    while (i < raw.length) {
        val cp = raw.codePointAt(i)
        i += Character.charCount(cp)
        when {
            cp < 0x20 && cp != '\t'.code && cp != '\n'.code && cp != '\r'.code -> {}
            cp in 0x7F..0x9F || cp in BIDI_CONTROLS -> {}
            Character.isWhitespace(cp) || Character.isSpaceChar(cp) -> space = out.isNotEmpty()
            else -> {
                if (space) out.append(' ')
                space = false
                out.appendCodePoint(cp)
            }
        }
    }
    if (out.isEmpty()) return null
    val text = out.toString()
    return if (text.codePointCount(0, text.length) <= max) text else text.substring(0, text.offsetByCodePoints(0, max)).trimEnd()
}

/**
 * `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` (with [alphaFirst]: only
 * `#rrggbb` or `#aarrggbb`, as GeckoView gives them), as opaque ARGB.
 * Null for anything else, and for alpha 0 (transparent: as good as absent).
 */
fun parseColor(raw: String?, alphaFirst: Boolean = false): Int? {
    val hex = raw?.trim()?.removePrefix("#")?.takeIf { raw.trim().startsWith("#") } ?: return null
    val lengths = if (alphaFirst) setOf(6, 8) else setOf(3, 4, 6, 8)
    if (hex.length !in lengths || !hex.all { it in '0'..'9' || it.lowercaseChar() in 'a'..'f' }) return null
    val full = if (hex.length <= 4) hex.map { "$it$it" }.joinToString("") else hex
    val (rgb, alpha) = when {
        full.length == 6 -> full.toInt(16) to 0xFF
        alphaFirst -> full.substring(2, 8).toInt(16) to full.substring(0, 2).toInt(16)
        else -> full.substring(0, 6).toInt(16) to full.substring(6, 8).toInt(16)
    }
    if (alpha == 0) return null
    return (0xFF shl 24) or rgb
}

/** `#rrggbb`. */
fun colorString(color: Int): String = "#%06x".format(color and 0xFFFFFF)

/**
 * The origin of an app or backend at [host]: the tunnel serves `.alt`
 * hosts over https only (TLS ends in the tunnel, at a CA only Kith's
 * runtime trusts), so this is the one origin each has.
 */
fun originOf(host: String): String = "https://${host.lowercase()}"

/**
 * [raw] resolved against [base] (or absolute when [base] is null), if it
 * is a URL on [host]'s origin ([originOf]: https, port 443, no user info).
 * Normalised: lowercase scheme and host, no default port, no fragment.
 */
fun appUrl(raw: String, base: String?, host: String): String? = try {
    val uri = if (base != null) URI(base).resolve(raw.trim()) else URI(raw.trim())
    val ok = uri.scheme.equals("https", ignoreCase = true) &&
        uri.host.equals(host, ignoreCase = true) &&
        (uri.port == -1 || uri.port == 443) &&
        uri.rawUserInfo == null
    if (!ok) {
        null
    } else {
        originOf(host) + (uri.rawPath?.ifEmpty { "/" } ?: "/") + (uri.rawQuery?.let { "?$it" } ?: "")
    }
} catch (_: Exception) {
    null
}

private val ORIENTATIONS = setOf(
    "any", "natural", "landscape", "portrait",
    "portrait-primary", "portrait-secondary", "landscape-primary", "landscape-secondary",
)

private fun orientation(raw: String?): String? = raw?.trim()?.lowercase()?.takeIf { it in ORIENTATIONS }

/**
 * A manifest orientation as `ActivityInfo.SCREEN_ORIENTATION_*`. "portrait"
 * and "landscape" let the sensor pick either way round (as the user's
 * rotation lock allows); the -primary/-secondary ones are fixed.
 */
fun screenOrientation(orientation: String?): Int = when (orientation) {
    "portrait" -> ActivityInfo.SCREEN_ORIENTATION_USER_PORTRAIT
    "landscape" -> ActivityInfo.SCREEN_ORIENTATION_USER_LANDSCAPE
    "portrait-primary" -> ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
    "portrait-secondary" -> ActivityInfo.SCREEN_ORIENTATION_REVERSE_PORTRAIT
    "landscape-primary" -> ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
    "landscape-secondary" -> ActivityInfo.SCREEN_ORIENTATION_REVERSE_LANDSCAPE
    else -> ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED // any, natural, none
}

private fun displayList(raw: Any?): List<Display> {
    val array = raw as? JSONArray ?: return emptyList()
    return (0 until minOf(array.length(), MAX_DISPLAY_OVERRIDE))
        .mapNotNull { Display.of(array.opt(it) as? String) }
        .distinct()
}

/** An icon entry that passed validation. */
private data class IconCandidate(val src: String, val size: Int?, val purposes: Set<String>)

/** Tokens from a JSON array of strings (Gecko) or a space-separated string (raw). */
private fun tokens(raw: Any?): List<String> = when (raw) {
    is JSONArray -> (0 until minOf(raw.length(), MAX_TOKENS)).mapNotNull { raw.opt(it) as? String }
    is String -> raw.trim().split(Regex("\\s+")).take(MAX_TOKENS)
    else -> emptyList()
}.map { it.trim().lowercase() }.filter { it.isNotEmpty() }

private fun iconCandidates(raw: Any?, base: String?, host: String): List<IconCandidate> {
    val array = raw as? JSONArray ?: return emptyList()
    return (0 until minOf(array.length(), MAX_ICONS)).mapNotNull { i ->
        val entry = array.opt(i) as? JSONObject ?: return@mapNotNull null
        val src = entry.optStringOrNull("src")?.let { appUrl(it, base, host) } ?: return@mapNotNull null
        val type = entry.optStringOrNull("type")?.trim()?.lowercase()
        if (type == "image/svg+xml" || src.substringBefore('?').lowercase().endsWith(".svg")) return@mapNotNull null
        // "any" in sizes means scalable (SVG): no pixel size to rank by.
        val size = tokens(entry.opt("sizes"))
            .mapNotNull { Regex("(\\d{1,5})x(\\d{1,5})").matchEntire(it) }
            .maxOfOrNull { maxOf(it.groupValues[1].toInt(), it.groupValues[2].toInt()) }
            ?.takeIf { it > 0 }
        val purposes = tokens(entry.opt("purpose")).toSet().ifEmpty { setOf("any") }
        IconCandidate(src, size, purposes)
    }
}

/**
 * Among icons with [kind]'s purpose: the smallest declared size of at
 * least 192, else the largest; icons without a declared size come last.
 */
private fun chooseIcon(icons: List<IconCandidate>, kind: IconKind): CachedIcon? {
    val matching = icons.filter { kind.purpose in it.purposes }
    val sized = matching.filter { it.size != null }
    val pick = sized.filter { it.size!! >= PREFERRED_ICON_SIZE }.minByOrNull { it.size!! }
        ?: sized.maxByOrNull { it.size!! }
        ?: matching.firstOrNull()
    return pick?.let { CachedIcon(it.src, it.size) }
}

private const val PREFERRED_ICON_SIZE = 192
