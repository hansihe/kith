package com.bukholm.kith

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager

/**
 * Debug builds only, for e2e/check.py: runs [UpdateWorker] once now, as
 * the daily job would. Broadcast to a stopped Kith, the process starts for
 * it alone, without the GeckoRuntime, as for the real job.
 */
class RunUpdatesReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        Log.i(TAG, "UPDATE_WORK_REQUESTED")
        WorkManager.getInstance(context).enqueue(OneTimeWorkRequestBuilder<UpdateWorker>().build())
    }
}
