package com.bukholm.kith

import android.content.Context
import android.net.Uri

/** Release builds: no test hooks (see the debug source set's version). */
object DebugHooks {
    @Suppress("UNUSED_PARAMETER")
    fun filePromptAnswer(context: Context): Uri? = null

    fun tunnelLogFilter(): String? = null
}
