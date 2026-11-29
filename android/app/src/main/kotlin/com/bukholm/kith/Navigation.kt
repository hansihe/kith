package com.bukholm.kith

import uniffi.tunnel_ffi.Navigation

/**
 * Where a load off the app's origin goes, for the dialog that asks before
 * a leave no tap started ([AppActivity]); [appLabel] names a saved app.
 * The rules themselves are the tunnel's ([uniffi.tunnel_ffi.navigation]).
 */
fun Navigation.target(appLabel: (host: String) -> String?): String = when (this) {
    is Navigation.App -> appLabel(host) ?: "an app that isn't on your list"
    is Navigation.Out -> when (scheme) {
        "kith" -> "a Kith link"
        else -> host?.takeIf { it.isNotEmpty() } ?: "a $scheme: link"
    }
    is Navigation.Drop -> why
    Navigation.Same, Navigation.Inline -> "this app"
}
