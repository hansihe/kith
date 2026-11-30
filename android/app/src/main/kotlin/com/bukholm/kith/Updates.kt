package com.bukholm.kith

import android.content.Context
import android.net.Uri
import android.util.Log
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.tunnel_ffi.CheckResult
import uniffi.tunnel_ffi.LastCheckInfo
import uniffi.tunnel_ffi.SignedAppInfo
import uniffi.tunnel_ffi.UpdateFailure
import java.io.File
import java.io.IOException
import java.util.concurrent.TimeUnit

/**
 * Signed apps' updates on the phone (docs/design.md, "Updates
 * on the phone"): a daily check in the background, the list's and app
 * info's words for an app's update state, and the window's bar for a
 * version that is ready.
 */
object Updates {
    private const val WORK = "signed-app-updates"

    /**
     * Schedules the daily check while [apps] has a signed app, and cancels
     * it otherwise. Once a day at most (the first after 12 hours), on an
     * unmetered network and not on low battery; an existing schedule is
     * kept.
     */
    fun schedule(context: Context, apps: List<SavedApp>) {
        val work = WorkManager.getInstance(context)
        if (apps.none { it.signed }) {
            work.cancelUniqueWork(WORK)
            return
        }
        val request = PeriodicWorkRequestBuilder<UpdateWorker>(1, TimeUnit.DAYS)
            // An app just added was just downloaded; page loads check too.
            .setInitialDelay(12, TimeUnit.HOURS)
            .setConstraints(
                Constraints.Builder()
                    .setRequiredNetworkType(NetworkType.UNMETERED)
                    .setRequiresBatteryNotLow(true)
                    .build(),
            )
            .build()
        work.enqueueUniquePeriodicWork(WORK, ExistingPeriodicWorkPolicy.KEEP, request)
    }
}

/**
 * The daily check: starts Kith without the GeckoRuntime (the tunnel dials
 * nothing by itself) and checks every signed app that has a source. A new
 * version is downloaded and applies at the app's next page load.
 */
class UpdateWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        withContext(Dispatchers.Main) { Kith.startCore(applicationContext) }
        val checked = Kith.checkAllUpdates()
        Log.i(TAG, "UPDATE_WORK checked=$checked")
        return Result.success()
    }
}

/** `.kith` files from other apps, copied where the tunnel can read them. */
object Bundles {
    private const val DIR = "bundles"

    /** The largest file copied: well beyond any web app. */
    private const val MAX_BYTES = 1L shl 30

    /**
     * Copies [uri] into the cache (the tunnel reads a file, and seeks in
     * it). One at a time: leftovers of earlier copies are deleted. Blocking.
     */
    fun copy(context: Context, uri: Uri): File {
        val dir = File(context.cacheDir, DIR)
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
                        if (total > MAX_BYTES) throw IOException("larger than $MAX_BYTES bytes")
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
}

/**
 * The list's line for a signed app: "Update ready", "Updates failing"
 * (from when the tunnel says they count as failing), else null.
 */
fun SignedAppInfo.listText(now: Long): String? = when {
    stagedVersion != null -> "Update ready"
    failing(now) -> "Updates failing"
    else -> null
}

/** Whether updates count as failing at [now] ([SignedAppInfo.failingFromMs], the tunnel's rule). */
fun SignedAppInfo.failing(now: Long): Boolean = failingFromMs?.let { now >= it } ?: false

/** Whether the app has somewhere to check for updates: a source, or the computer sharing it. */
val SignedAppInfo.checks: Boolean get() = source != null || shared

/**
 * App info's "Last check": "5 min ago: up to date", or why it failed. For
 * an app [shared] from a computer, no answer is the usual: the computer isn't sharing it now.
 */
fun LastCheckInfo.text(now: Long, shared: Boolean = false): String = "${ago(atMs, now)}: " + when (val r = result) {
    is CheckResult.UpToDate -> "up to date"
    is CheckResult.Staged -> "version ${r.version} downloaded"
    is CheckResult.Failed ->
        if (shared && r.reason == UpdateFailure.UNREACHABLE) "the computer isn't sharing it now" else r.reason.text()
}

fun UpdateFailure.text(): String = when (this) {
    UpdateFailure.UNREACHABLE -> "no answer from the source"
    UpdateFailure.INCOMPLETE -> "the source's new release isn't complete yet"
    UpdateFailure.INVALID -> "the source has files that aren't this app's"
    UpdateFailure.NO_SOURCE -> "no source to check"
    UpdateFailure.SECRET_REFUSED -> "the install secret changed: scan the new code"
    UpdateFailure.OTHER -> "something went wrong"
}

/**
 * The window's bar for a signed app whose newer version is downloaded:
 * "Version N is ready", Reload (which applies it) and Later (until another
 * version is ready).
 */
@Composable
fun UpdateBar(host: String, onReload: () -> Unit, modifier: Modifier = Modifier) {
    val signed by Kith.signed.collectAsStateWithLifecycle()
    val ready = signed[host]?.stagedVersion
    var dismissed by remember { mutableStateOf<ULong?>(null) }
    val shown = ready?.takeIf { it != dismissed }
    LaunchedEffect(shown) { if (shown != null) Log.i(TAG, "UPDATE_BAR host=$host version=$shown") }
    // The last version shown, so the bar keeps its words while it slides out.
    var last by remember { mutableStateOf(shown) }
    if (shown != null) last = shown
    AnimatedVisibility(
        visible = shown != null,
        enter = slideInVertically { it } + fadeIn(),
        exit = slideOutVertically { it } + fadeOut(),
        modifier = modifier,
    ) {
        Surface(
            shape = RoundedCornerShape(12.dp),
            color = MaterialTheme.colorScheme.inverseSurface,
            contentColor = MaterialTheme.colorScheme.inverseOnSurface,
            shadowElevation = 3.dp,
            modifier = Modifier.padding(12.dp).testTag("update_bar"),
        ) {
            Row(
                Modifier.padding(start = 16.dp, end = 4.dp),
                horizontalArrangement = Arrangement.spacedBy(4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("Version $last is ready", style = MaterialTheme.typography.bodyMedium)
                TextButton(onClick = { dismissed = ready }, modifier = Modifier.testTag("update_later")) {
                    Text("Later", color = MaterialTheme.colorScheme.inversePrimary)
                }
                TextButton(onClick = onReload, modifier = Modifier.testTag("update_reload")) {
                    Text("Reload", color = MaterialTheme.colorScheme.inversePrimary)
                }
            }
        }
    }
}
