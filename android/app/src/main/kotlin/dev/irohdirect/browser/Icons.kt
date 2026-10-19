package dev.irohdirect.browser

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.BitmapShader
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Shader
import android.util.AtomicFile
import android.util.Log
import android.util.LruCache
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.core.graphics.ColorUtils
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File
import java.security.MessageDigest
import kotlin.math.roundToInt

/**
 * App icons: the manifest's icons, downloaded ([ManifestFetcher.icon]),
 * decoded with bounds, scaled down to at most [MAX_STORED] px and
 * re-encoded as PNG under `files/icons/<host>/` (re-encoding also drops
 * anything but the pixels); and the generated fallback, a monogram on a
 * colour from the endpoint id (the same as [Monogram]).
 *
 * File operations block: call them off the main thread.
 */
object AppIcons {
    /** Larger sources are rejected before decoding. */
    private const val MAX_SOURCE = 4096
    /** Stored icons are at most this many px per side. */
    const val MAX_STORED = 256

    fun dir(context: Context, host: String): File {
        require(Regex("[a-z0-9.-]+").matches(host)) { "bad host" }
        return File(File(context.filesDir, "icons"), host)
    }

    /** [icon]'s downloaded file, if it has one and it exists. */
    fun file(context: Context, host: String, icon: CachedIcon?): File? {
        val name = icon?.file?.takeIf { isIconFileName(it) } ?: return null
        return File(dir(context, host), name).takeIf { it.isFile }
    }

    /**
     * Decodes [bytes] (bounded), scales and stores them as [kind]'s icon
     * for [src]. Returns the file name, or null if they aren't an image we
     * accept.
     */
    fun store(context: Context, host: String, kind: IconKind, src: String, bytes: ByteArray): String? {
        val bitmap = decode(bytes, MAX_STORED) ?: return null
        val hash = MessageDigest.getInstance("SHA-256").digest(src.encodeToByteArray())
            .take(4).joinToString("") { "%02x".format(it) }
        val name = "${kind.purpose}-$hash.png"
        val dir = dir(context, host).apply { mkdirs() }
        val file = AtomicFile(File(dir, name))
        val out = file.startWrite()
        try {
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        } finally {
            bitmap.recycle()
        }
        IconCache.evict(File(dir, name))
        return name
    }

    /** Deletes the files in [host]'s directory that aren't in [keep]. */
    fun prune(context: Context, host: String, keep: Set<String>) {
        dir(context, host).listFiles()?.filter { it.name !in keep }?.forEach {
            IconCache.evict(it)
            it.delete()
        }
    }

    /** Deletes [host]'s icons (the app was removed). */
    fun delete(context: Context, host: String) {
        val dir = dir(context, host)
        dir.listFiles()?.forEach { IconCache.evict(it) }
        if (dir.exists() && !dir.deleteRecursively()) Log.w(TAG, "couldn't delete $dir")
    }

    /**
     * Decodes an image, refusing more than [MAX_SOURCE] px per side and
     * sampling down while decoding, then scaling to at most [maxSide].
     */
    fun decode(bytes: ByteArray, maxSide: Int): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        val w = bounds.outWidth
        val h = bounds.outHeight
        if (w <= 0 || h <= 0 || w > MAX_SOURCE || h > MAX_SOURCE) return null
        var sample = 1
        while (maxOf(w, h) / (sample * 2) >= maxSide) sample *= 2
        val options = BitmapFactory.Options().apply {
            inSampleSize = sample
            inPreferredConfig = Bitmap.Config.ARGB_8888
        }
        val decoded = BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options) ?: return null
        val scale = maxSide.toFloat() / maxOf(decoded.width, decoded.height)
        if (scale >= 1f) return decoded
        val scaled = Bitmap.createScaledBitmap(
            decoded,
            (decoded.width * scale).roundToInt().coerceAtLeast(1),
            (decoded.height * scale).roundToInt().coerceAtLeast(1),
            true,
        )
        if (scaled !== decoded) decoded.recycle()
        return scaled
    }

    /** The generated icon's colour: a hue from the endpoint id. */
    fun monogramColor(endpointId: String): Int {
        val hue = (endpointId.hashCode().toUInt() % 360u).toFloat()
        return ColorUtils.HSLToColor(floatArrayOf(hue, 0.45f, 0.45f))
    }

    /**
     * The generated icon as a bitmap: [label]'s initial in white on the
     * endpoint id's colour. [adaptive]: a full square for an adaptive icon
     * (the letter inside the safe zone), else a circle.
     */
    fun generated(label: String, endpointId: String, size: Int, adaptive: Boolean): Bitmap {
        val bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bitmap)
        val color = monogramColor(endpointId)
        if (adaptive) {
            canvas.drawColor(color)
        } else {
            canvas.drawCircle(size / 2f, size / 2f, size / 2f, Paint(Paint.ANTI_ALIAS_FLAG).apply { this.color = color })
        }
        val text = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            this.color = android.graphics.Color.WHITE
            textAlign = Paint.Align.CENTER
            textSize = size * if (adaptive) 0.3f else 0.5f
        }
        val y = size / 2f - (text.descent() + text.ascent()) / 2
        canvas.drawText(monogramLetter(label), size / 2f, y, text)
        return bitmap
    }

    /**
     * A plain (not adaptive) icon for [app], e.g. for its task in Recents:
     * the manifest's "any" icon, else its maskable one cut to a circle,
     * else the generated one.
     */
    fun bitmap(context: Context, app: SavedApp, size: Int): Bitmap =
        manifestBitmap(context, app, size) ?: generated(app.label, app.endpointId, size, adaptive = false)

    /** Like [bitmap], but null instead of the generated icon. */
    fun manifestBitmap(context: Context, app: SavedApp, size: Int): Bitmap? {
        file(context, app.host, app.manifest?.icon)?.let { f ->
            BitmapFactory.decodeFile(f.path)?.let { return it }
        }
        file(context, app.host, app.manifest?.maskable)?.let { f ->
            BitmapFactory.decodeFile(f.path)?.let { return circle(it, size) }
        }
        return null
    }

    private fun circle(source: Bitmap, size: Int): Bitmap {
        val out = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val scale = size.toFloat() / maxOf(source.width, source.height)
        val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG).apply {
            shader = BitmapShader(source, Shader.TileMode.CLAMP, Shader.TileMode.CLAMP).apply {
                setLocalMatrix(android.graphics.Matrix().apply { setScale(scale, scale) })
            }
        }
        Canvas(out).drawCircle(size / 2f, size / 2f, size / 2f, paint)
        return out
    }
}

/** The first character of [label], uppercase (a whole code point). */
fun monogramLetter(label: String): String =
    if (label.isEmpty()) "?" else label.substring(0, label.offsetByCodePoints(0, 1)).uppercase()

/**
 * Decoded icon files for the UI, by path. Files are named after their
 * src, and [AppIcons] evicts a path whenever it writes or deletes it.
 */
object IconCache {
    private val cache = object : LruCache<String, Bitmap>(8 * 1024 * 1024) {
        override fun sizeOf(key: String, value: Bitmap) = value.byteCount
    }

    fun peek(file: File?): Bitmap? = file?.let { cache.get(it.path) }

    /** Blocks: decodes the file if it isn't cached. */
    fun load(file: File): Bitmap? = cache.get(file.path) ?: BitmapFactory.decodeFile(file.path)?.also {
        cache.put(file.path, it)
    }

    fun evict(file: File) {
        cache.remove(file.path)
    }
}

/**
 * [app]'s icon for lists and screens: the manifest's "any" icon, else its
 * maskable one in a circle, else the generated [Monogram]. Tagged
 * `icon:<host>`; its description says which ("manifest icon" or
 * "generated icon").
 */
@Composable
fun AppIcon(app: SavedApp, size: Dp = 40.dp, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val any = app.manifest?.icon?.file
    val maskable = app.manifest?.maskable?.file
    // Cached already: no flash of the monogram.
    val cached = remember(app.host, any, maskable) {
        any?.let { IconCache.peek(File(AppIcons.dir(context, app.host), it)) }?.let { it.asImageBitmap() to false }
            ?: maskable?.let { IconCache.peek(File(AppIcons.dir(context, app.host), it)) }?.let { it.asImageBitmap() to true }
    }
    val loaded by produceState(cached, app.host, any, maskable) {
        value = withContext(Dispatchers.IO) {
            AppIcons.file(context, app.host, app.manifest?.icon)?.let { IconCache.load(it) }?.let { it.asImageBitmap() to false }
                ?: AppIcons.file(context, app.host, app.manifest?.maskable)?.let { IconCache.load(it) }
                    ?.let { it.asImageBitmap() to true }
        }
    }
    val tagged = modifier.testTag("icon:${app.host}")
    when (val icon = loaded) {
        null -> Monogram(app, size, tagged.semantics { contentDescription = "generated icon" })
        else -> Image(
            icon.first,
            contentDescription = "manifest icon",
            modifier = tagged.size(size).let { if (icon.second) it.clip(CircleShape) else it },
        )
    }
}

/** The generated icon: the label's initial on a colour from the endpoint id. */
@Composable
fun Monogram(app: SavedApp, size: Dp = 40.dp, modifier: Modifier = Modifier) {
    Box(
        modifier.size(size).clip(CircleShape).background(Color(AppIcons.monogramColor(app.endpointId))),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            monogramLetter(app.label),
            color = Color.White,
            style = if (size > 48.dp) MaterialTheme.typography.displaySmall else MaterialTheme.typography.titleMedium,
        )
    }
}
