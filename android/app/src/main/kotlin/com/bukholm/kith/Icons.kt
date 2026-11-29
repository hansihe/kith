package com.bukholm.kith

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.BitmapShader
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Shader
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
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.core.graphics.ColorUtils
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

/**
 * App icons: the manifest's icons, which the tunnel downloads and keeps as
 * PNG files of at most 256 px ([SavedApp.iconPath],
 * [SavedApp.maskablePath]); and the generated fallback, a monogram on a
 * colour from the endpoint id (the same as [Monogram]).
 *
 * File operations block: call them off the main thread.
 */
object AppIcons {
    /** The file at [path], if there is one. */
    fun file(path: String?): File? = path?.let(::File)?.takeIf { it.isFile }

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
    fun bitmap(app: SavedApp, size: Int): Bitmap =
        manifestBitmap(app, size) ?: generated(app.label, app.endpointId, size, adaptive = false)

    /** Like [bitmap], but null instead of the generated icon. */
    fun manifestBitmap(app: SavedApp, size: Int): Bitmap? {
        file(app.iconPath)?.let { f ->
            BitmapFactory.decodeFile(f.path)?.let { return it }
        }
        file(app.maskablePath)?.let { f ->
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
 * src; [Kith] evicts the paths the list stops using.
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

    fun evict(path: String) {
        cache.remove(path)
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
    val any = app.iconPath
    val maskable = app.maskablePath
    // Cached already: no flash of the monogram.
    val cached = remember(app.host, any, maskable) {
        any?.let { IconCache.peek(File(it)) }?.let { it.asImageBitmap() to false }
            ?: maskable?.let { IconCache.peek(File(it)) }?.let { it.asImageBitmap() to true }
    }
    val loaded by produceState(cached, app.host, any, maskable) {
        value = withContext(Dispatchers.IO) {
            AppIcons.file(any)?.let { IconCache.load(it) }?.let { it.asImageBitmap() to false }
                ?: AppIcons.file(maskable)?.let { IconCache.load(it) }?.let { it.asImageBitmap() to true }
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
