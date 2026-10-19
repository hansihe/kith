package dev.irohdirect.browser

import android.content.Context
import android.content.Intent
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.net.Uri
import android.util.Log
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import kotlin.math.roundToInt

/**
 * Launcher shortcuts for apps, id `app:<host>`: pinned ones (asked for
 * from a menu) and dynamic ones (recently opened, on long-press of Kith's
 * icon). They open the app's window like [AppActivity.open] does: the
 * launcher starts the intent as us, so AppActivity stays unexported.
 *
 * Their icons are adaptive: the manifest's maskable icon, else its "any"
 * icon on background_color, else the generated monogram.
 *
 * The calls are binder calls and decode icons: call off the main thread.
 */
object Shortcuts {
    fun id(host: String) = "app:$host"

    /** The window's intent: the same keyed launch as [AppActivity.open]. */
    fun intent(context: Context, host: String): Intent =
        Intent(Intent.ACTION_VIEW, Uri.parse("kith-app://$host"))
            .setClass(context, AppActivity::class.java)

    private fun info(context: Context, app: SavedApp): ShortcutInfoCompat =
        ShortcutInfoCompat.Builder(context, id(app.host))
            .setShortLabel(app.shortLabel)
            .setLongLabel(app.label)
            .setIcon(icon(context, app))
            .setIntent(intent(context, app.host))
            .build()

    /**
     * Asks the launcher to pin [app] (it shows its own confirmation).
     * Returns whether the launcher supports pinning.
     */
    fun requestPin(context: Context, app: SavedApp): Boolean {
        val supported = ShortcutManagerCompat.isRequestPinShortcutSupported(context)
        Log.i(TAG, "SHORTCUT_PIN_REQUESTED host=${app.host} supported=$supported")
        if (supported) ShortcutManagerCompat.requestPinShortcut(context, info(context, app), null)
        return supported
    }

    /** [app] was opened: first among the recent (dynamic) shortcuts. */
    fun opened(context: Context, app: SavedApp) {
        val ok = ShortcutManagerCompat.pushDynamicShortcut(context, info(context, app))
        Log.i(TAG, "SHORTCUT_PUSHED host=${app.host} ok=$ok")
    }

    /** [app]'s label or icon changed: update its shortcuts, pinned or dynamic. */
    fun update(context: Context, app: SavedApp) {
        val ok = ShortcutManagerCompat.updateShortcuts(context, listOf(info(context, app)))
        Log.i(TAG, "SHORTCUT_UPDATED host=${app.host} ok=$ok")
    }

    /**
     * [host] was removed: drop its recent shortcut and disable pinned ones
     * (launchers can't remove those; tapping one says why).
     */
    fun removed(context: Context, host: String) {
        val ids = listOf(id(host))
        ShortcutManagerCompat.removeDynamicShortcuts(context, ids)
        ShortcutManagerCompat.disableShortcuts(context, ids, "Removed from Kith")
        Log.i(TAG, "SHORTCUT_DISABLED host=$host")
    }

    /** [app] was added (perhaps again): enable pinned shortcuts left from before. */
    fun added(context: Context, app: SavedApp) {
        val info = info(context, app)
        ShortcutManagerCompat.enableShortcuts(context, listOf(info))
        ShortcutManagerCompat.updateShortcuts(context, listOf(info))
        Log.i(TAG, "SHORTCUT_ENABLED host=${app.host}")
    }

    /** An adaptive icon: 108 dp, of which the launcher shows the middle 72. */
    fun icon(context: Context, app: SavedApp): IconCompat {
        val size = (ADAPTIVE_DP * context.resources.displayMetrics.density).roundToInt().coerceIn(108, 432)
        val canvasBitmap = android.graphics.Bitmap.createBitmap(size, size, android.graphics.Bitmap.Config.ARGB_8888)
        val canvas = Canvas(canvasBitmap)
        val paint = Paint(Paint.ANTI_ALIAS_FLAG or Paint.FILTER_BITMAP_FLAG)
        val maskable = AppIcons.file(context, app.host, app.manifest?.maskable)?.let { BitmapFactory.decodeFile(it.path) }
        val any = if (maskable == null) {
            AppIcons.file(context, app.host, app.manifest?.icon)?.let { BitmapFactory.decodeFile(it.path) }
        } else {
            null
        }
        when {
            maskable != null -> {
                // A maskable icon's safe zone is the middle 80% circle; an
                // adaptive icon's is 66 dp of 108. Scale so they match (the
                // visible 72 dp stay covered).
                canvas.drawColor(maskable.getPixel(0, 0) or (0xFF shl 24))
                drawCentered(canvas, maskable, size * (SAFE_DP / ADAPTIVE_DP) / MASKABLE_SAFE, paint)
                maskable.recycle()
            }
            any != null -> {
                canvas.drawColor(app.manifest?.backgroundColor ?: android.graphics.Color.WHITE)
                drawCentered(canvas, any, size * ANY_FRACTION, paint)
                any.recycle()
            }
            else -> return IconCompat.createWithAdaptiveBitmap(
                AppIcons.generated(app.label, app.endpointId, size, adaptive = true),
            )
        }
        return IconCompat.createWithAdaptiveBitmap(canvasBitmap)
    }

    /** Draws [bitmap] fitted into a centred square of [side] px. */
    private fun drawCentered(canvas: Canvas, bitmap: android.graphics.Bitmap, side: Float, paint: Paint) {
        val scale = side / maxOf(bitmap.width, bitmap.height)
        val w = bitmap.width * scale
        val h = bitmap.height * scale
        val left = (canvas.width - w) / 2
        val top = (canvas.height - h) / 2
        canvas.drawBitmap(bitmap, null, RectF(left, top, left + w, top + h), paint)
    }

    private const val ADAPTIVE_DP = 108f
    private const val SAFE_DP = 66f
    private const val MASKABLE_SAFE = 0.8f
    /** An "any" icon's share of the canvas: about the safe zone. */
    private const val ANY_FRACTION = 0.6f
}
