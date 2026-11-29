package com.bukholm.kith

import android.content.pm.ActivityInfo

/*
 * The app list's types come from the tunnel (tunnel-ffi's apps.rs and
 * web_manifest.rs), which keeps the list, fetches manifests and icons and
 * validates them. What's here is only what Android adds to them.
 */

typealias SavedApp = uniffi.tunnel_ffi.SavedApp
typealias SavedBackend = uniffi.tunnel_ffi.SavedBackend
typealias AppManifest = uniffi.tunnel_ffi.AppManifest
typealias Display = uniffi.tunnel_ffi.Display

/** As the manifest spells it: `minimal-ui`, … */
val Display.value: String get() = name.lowercase().replace('_', '-')

/** `#rrggbb`. */
fun colorString(color: Int): String = "#%06x".format(color and 0xFFFFFF)

/**
 * The origin of an app or backend at [host]: the tunnel serves `.alt`
 * hosts over https only (TLS ends in the tunnel, at a CA only Kith's
 * runtime trusts), so this is the one origin each has.
 */
fun originOf(host: String): String = "https://${host.lowercase()}"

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
