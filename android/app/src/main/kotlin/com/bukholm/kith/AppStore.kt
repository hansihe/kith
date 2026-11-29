package com.bukholm.kith

import android.content.Context
import android.util.AtomicFile
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** An app on the list. */
data class SavedApp(
    /** `<endpoint id>.alt`: the app's origin, and its key on the list. */
    val host: String,
    /**
     * The `kith://add` link to add it again on each start, without the
     * invite (spent once the app was added).
     */
    val link: String,
    /**
     * The name the user typed when adding it if [named], else the default
     * ([defaultName]). What to show is [label].
     */
    val name: String,
    /** When it was added, in milliseconds since the epoch. */
    val added: Long,
    /** The user chose [name]: it wins over the manifest's names. */
    val named: Boolean = false,
    /** The app's manifest as last seen (cached, so the list works offline). */
    val manifest: AppManifest? = null,
    /** "Show navigation bar": the user's override; null follows the manifest. */
    val showBar: Boolean? = null,
    /** When its window was last opened, in milliseconds since the epoch. */
    val lastOpened: Long? = null,
    /**
     * When a connection to its server last worked, in milliseconds since
     * the epoch, as last saved ([Kith] saves it every few minutes while
     * connected and soon after a connection ends). The tunnel only knows
     * this for its own process.
     */
    val lastSeen: Long? = null,
    /** The servers the app's pages talk to besides its own, in the order added. */
    val backends: List<SavedBackend> = emptyList(),
) {
    /** The endpoint id (a signed app's publisher key) in z-base-32. */
    val endpointId: String get() = host.removeSuffix(".alt")

    /**
     * A signed app: served from files the phone keeps, signed by its
     * publisher, rather than by a server. It has no connection of its own
     * (only its backends do). Its [link] is `kith://add?app=…&src=…`, or
     * without `src` if it is [local].
     */
    val signed: Boolean get() = link.startsWith("kith://add?app=")

    /**
     * A signed app installed from a `.kith` file: it has no source to
     * update from or install again from, only newer files the user opens.
     */
    val local: Boolean get() = signed && "&src=" !in link

    val fingerprint: String get() = fingerprint(endpointId)

    val url: String get() = originOf(host) + "/"

    /**
     * Shown in the list and on the window's task; never the hostname: the
     * user's name, else the manifest's name or short name, else the default.
     */
    val label: String get() = if (named) name else manifest?.name ?: manifest?.shortName ?: name

    /** For a shortcut's short label: like [label], preferring short_name. */
    val shortLabel: String get() = if (named) name else manifest?.shortName ?: manifest?.name ?: name

    /** The manifest's effective display mode (browser without one). */
    val display: Display get() = manifest?.effectiveDisplay ?: Display.BROWSER

    /** Whether the window shows our navigation bar: the override, else the display mode. */
    val barShown: Boolean get() = showBar ?: display.hasBar

    /** Where the window starts: the manifest's start_url (validated), else `/`. */
    val startUrl: String get() = manifest?.startUrl ?: url
}

/**
 * A server an app's pages use besides the app's own: reached at
 * `<backend id>.<app id>.alt`, with the phone's identity for this (app,
 * backend) pair. See docs/design.md, "Backends".
 */
data class SavedBackend(
    /** `<backend id>.<app id>.alt`: its origin, and its key in the app's list. */
    val host: String,
    /** The `kith://add` link to add it again on each start, without the invite. */
    val link: String,
    /** What the user called it; null if they didn't. */
    val name: String?,
    /** When it was added, in milliseconds since the epoch. */
    val added: Long,
) {
    /** The backend's endpoint id in z-base-32. */
    val endpointId: String get() = host.substringBefore('.')

    val fingerprint: String get() = fingerprint(endpointId)

    /** The name, else "Server <fingerprint>". */
    val label: String get() = name ?: "Server $fingerprint"
}

/** The name of an app the user didn't name, before its manifest is known. */
fun defaultName(endpointId: String) = "App ${fingerprint(endpointId)}"

/**
 * The first 8 characters of a z-base-32 endpoint id, in two groups: enough
 * to compare with what the server shows.
 */
fun fingerprint(endpointId: String): String =
    endpointId.take(8).chunked(4).joinToString("-")

/**
 * The app list, as a small JSON file in app-private storage:
 *
 *     {"version": 2, "apps": [{"host": "<z32>.alt", "link": "kith://add?ticket=…",
 *                              "name": "Notes", "named": true, "added": 1760000000000,
 *                              "lastOpened": 1760000100000, "lastSeen": 1760000200000,
 *                              "showBar": false,
 *                              "manifest": {"source": "gecko", "name": "Notes", "display": "standalone",
 *                                           "themeColor": "#1b5e20", "icon": {"src": "https://…/icon.png",
 *                                           "size": 192, "file": "any-1a2b3c4d.png"}, …},
 *               "backends": [{"host": "<z32>.<z32>.alt", "link": "kith://add?ticket=…",
 *                             "name": "Home", "added": 1760000300000}]}]}
 *
 * (see [AppManifest.toJson]). Version 1 had only host, link, name and
 * added; its names count as the user's unless they are the default.
 * Version 3 added backends (version 2 has none).
 * Icons are PNG files under `files/icons/<host>/` ([AppIcons]).
 *
 * Writes replace the file atomically. Not thread-safe: [Kith] serializes
 * access.
 */
class AppStore(context: Context) {
    private val file = AtomicFile(File(context.filesDir, FILE_NAME))

    /** Every saved app, skipping (and logging) entries that don't parse. */
    fun load(): List<SavedApp> {
        if (!file.baseFile.exists()) return emptyList()
        return decode(file.readFully().decodeToString())
    }

    fun save(apps: List<SavedApp>) {
        val out = file.startWrite()
        try {
            out.write(encode(apps).encodeToByteArray())
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        }
    }

    companion object {
        private const val FILE_NAME = "apps.json"
        private const val VERSION = 3

        /** The apps in [text] (the file's contents), as [load] gives them. */
        fun decode(text: String): List<SavedApp> {
            val root = try {
                JSONObject(text)
            } catch (e: Exception) {
                Log.e(TAG, "APP_STORE_UNREADABLE: $e")
                return emptyList()
            }
            val apps = root.optJSONArray("apps") ?: return emptyList()
            return (0 until apps.length()).mapNotNull { i ->
                try {
                    val app = apps.getJSONObject(i)
                    val host = app.getString("host")
                    val name = app.getString("name")
                    SavedApp(
                        host = host,
                        link = app.getString("link"),
                        name = name,
                        added = app.getLong("added"),
                        named = if (app.has("named")) {
                            app.getBoolean("named")
                        } else {
                            name != defaultName(host.removeSuffix(".alt"))
                        },
                        manifest = app.optJSONObject("manifest")?.let { manifest(it, host, i) },
                        showBar = if (app.has("showBar")) app.getBoolean("showBar") else null,
                        lastOpened = if (app.has("lastOpened")) app.getLong("lastOpened") else null,
                        lastSeen = if (app.has("lastSeen")) app.getLong("lastSeen") else null,
                        backends = app.optJSONArray("backends")?.let { backends(it, i) }.orEmpty(),
                    )
                } catch (e: Exception) {
                    Log.e(TAG, "APP_STORE_BAD_ENTRY $i: $e")
                    null
                }
            }
        }

        /** A bad backend entry loses that backend, not the app. */
        private fun backends(json: JSONArray, i: Int): List<SavedBackend> = (0 until json.length()).mapNotNull { j ->
            try {
                val backend = json.getJSONObject(j)
                SavedBackend(
                    host = backend.getString("host"),
                    link = backend.getString("link"),
                    name = if (backend.has("name")) backend.getString("name") else null,
                    added = backend.getLong("added"),
                )
            } catch (e: Exception) {
                Log.e(TAG, "APP_STORE_BAD_BACKEND $i/$j: $e")
                null
            }
        }

        /** A bad cached manifest only loses the cache, not the app. */
        private fun manifest(json: JSONObject, host: String, i: Int): AppManifest? = try {
            AppManifest.fromCache(json, host)
        } catch (e: Exception) {
            Log.e(TAG, "APP_STORE_BAD_MANIFEST $i: $e")
            null
        }

        /** The file's contents for [apps]. */
        fun encode(apps: List<SavedApp>): String {
            val json = JSONObject()
                .put("version", VERSION)
                .put(
                    "apps",
                    JSONArray(
                        apps.map {
                            JSONObject()
                                .put("host", it.host)
                                .put("link", it.link)
                                .put("name", it.name)
                                .put("named", it.named)
                                .put("added", it.added)
                                .apply {
                                    it.lastOpened?.let { t -> put("lastOpened", t) }
                                    it.lastSeen?.let { t -> put("lastSeen", t) }
                                    it.showBar?.let { b -> put("showBar", b) }
                                    it.manifest?.let { m -> put("manifest", m.toJson()) }
                                    if (it.backends.isNotEmpty()) {
                                        put(
                                            "backends",
                                            JSONArray(
                                                it.backends.map { b ->
                                                    JSONObject()
                                                        .put("host", b.host)
                                                        .put("link", b.link)
                                                        .put("added", b.added)
                                                        .apply { b.name?.let { n -> put("name", n) } }
                                                },
                                            ),
                                        )
                                    }
                                }
                        },
                    ),
                )
            return json.toString(2)
        }
    }
}
