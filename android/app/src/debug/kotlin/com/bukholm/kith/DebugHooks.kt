package com.bukholm.kith

import android.content.Context
import android.net.Uri
import android.util.Log
import java.io.File

/**
 * Debug builds only (release builds have a version that does nothing):
 * hooks for e2e/check.py.
 */
object DebugHooks {
    /**
     * Test switch, set by [TestBrowserActivity] (`skip_config`): never
     * configure the extension, so `*.alt` loads fail closed.
     */
    var skipConfig = false

    /**
     * Page URLs and titles (PAGE_STOP, TITLE), whole manifests and
     * outside links in logcat: check.py reads them. Release builds leave
     * them out.
     */
    const val VERBOSE_LOGS = true

    /**
     * `.kith` files from `file://` URIs, which check.py uses for one in the
     * app's cache (pushed there with run-as). Release builds only take
     * `content://`: another app could name Kith's own private files.
     */
    const val FILE_BUNDLES = true

    /** Names a file in the app's cache that answers file prompts. */
    private const val FILE_PROMPT_PROP = "debug.kith.file_prompt"

    /**
     * With `adb shell setprop debug.kith.file_prompt <name>`, file prompts
     * are answered with `cache/<name>` (pushed there by the test) instead of
     * opening the system picker. The file still goes through the same copy
     * and GeckoView upload path as a picked one. Null when the property is
     * unset or the file is missing.
     */
    fun filePromptAnswer(context: Context): Uri? {
        val name = getprop(FILE_PROMPT_PROP).takeIf { it.isNotBlank() } ?: return null
        val file = File(context.cacheDir, name)
        if (!file.isFile) {
            Log.w(TAG, "$FILE_PROMPT_PROP names $file, which doesn't exist")
            return null
        }
        return Uri.fromFile(file)
    }

    /**
     * The in-app tunnel's log filter: tunnel-core's per-tunnel lines
     * (`tunnel open`, `connect_ms=`) are at debug level, and check.py reads
     * them from logcat. The `debug.kith.log` property still wins.
     */
    fun tunnelLogFilter(): String? = "info,tunnel_core=debug,tunnel_ffi=debug"

    private fun getprop(name: String): String = try {
        val process = ProcessBuilder("getprop", name).redirectErrorStream(true).start()
        process.inputStream.bufferedReader().use { it.readText() }.trim().also { process.waitFor() }
    } catch (e: Exception) {
        Log.w(TAG, "getprop $name failed: $e")
        ""
    }
}
