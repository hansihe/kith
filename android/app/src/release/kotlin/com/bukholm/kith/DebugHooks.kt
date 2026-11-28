package com.bukholm.kith

import android.content.Context
import android.net.Uri

/** Release builds: no test hooks (see the debug source set's version). */
object DebugHooks {
    val skipConfig: Boolean get() = false

    const val VERBOSE_LOGS = false

    const val FILE_BUNDLES = false

    @Suppress("UNUSED_PARAMETER")
    fun filePromptAnswer(context: Context): Uri? = null

    fun tunnelLogFilter(): String? = null
}
