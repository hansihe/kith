package dev.irohdirect.browser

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
    /** Shown in the list and on the window's task; never the hostname. */
    val name: String,
    /** When it was added, in milliseconds since the epoch. */
    val added: Long,
) {
    /** The endpoint id in z-base-32. */
    val endpointId: String get() = host.removeSuffix(".alt")

    val fingerprint: String get() = fingerprint(endpointId)

    val url: String get() = "http://$host/"
}

/**
 * The first 8 characters of a z-base-32 endpoint id, in two groups: enough
 * to compare with what the server shows.
 */
fun fingerprint(endpointId: String): String =
    endpointId.take(8).chunked(4).joinToString("-")

/**
 * The app list, as a small JSON file in app-private storage:
 *
 *     {"version": 1, "apps": [{"host": "<z32>.alt", "link": "kith://add?ticket=…",
 *                              "name": "Notes", "added": 1760000000000}]}
 *
 * Writes replace the file atomically. Not thread-safe: [Kith] serializes
 * access.
 */
class AppStore(context: Context) {
    private val file = AtomicFile(File(context.filesDir, FILE_NAME))

    /** Every saved app, skipping (and logging) entries that don't parse. */
    fun load(): List<SavedApp> {
        if (!file.baseFile.exists()) return emptyList()
        val root = try {
            JSONObject(file.readFully().decodeToString())
        } catch (e: Exception) {
            Log.e(TAG, "APP_STORE_UNREADABLE: $e")
            return emptyList()
        }
        val apps = root.optJSONArray("apps") ?: return emptyList()
        return (0 until apps.length()).mapNotNull { i ->
            try {
                val app = apps.getJSONObject(i)
                SavedApp(
                    host = app.getString("host"),
                    link = app.getString("link"),
                    name = app.getString("name"),
                    added = app.getLong("added"),
                )
            } catch (e: Exception) {
                Log.e(TAG, "APP_STORE_BAD_ENTRY $i: $e")
                null
            }
        }
    }

    fun save(apps: List<SavedApp>) {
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
                            .put("added", it.added)
                    },
                ),
            )
        val out = file.startWrite()
        try {
            out.write(json.toString(2).encodeToByteArray())
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        }
    }

    private companion object {
        const val FILE_NAME = "apps.json"
        const val VERSION = 1
    }
}
