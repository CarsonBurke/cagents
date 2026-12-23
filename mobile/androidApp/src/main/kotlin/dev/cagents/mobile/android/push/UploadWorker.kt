package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.ServiceInfo
import android.util.Log
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import dev.cagents.mobile.android.graph
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch

/**
 * Keeps Android from ending the app while a message's files go to the
 * computer, by running as a foreground service until they have. It sends
 * nothing itself: a run Android repeats in a new process finds nothing on its
 * way and ends, and the app says what wasn't sent.
 */
class UploadWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val uploads = applicationContext.graph.uploads
        if (uploads.first() == 0) return Result.success()
        coroutineScope {
            // Shown again when the app lock is turned on or off: it decides what the lock screen shows.
            val showing = launch { applicationContext.graph.lock.enabled.collect { show() } }
            uploads.first { it == 0 }
            showing.cancel()
        }
        return Result.success()
    }

    private suspend fun show() {
        try {
            setForeground(getForegroundInfo())
        } catch (e: CancellationException) {
            throw e
        } catch (e: IllegalStateException) {
            // The app was put away before this ran, or has used up the day's
            // allowance. The files still go for as long as Android lets them.
            Log.w("cagents", "Couldn't keep the app running for an upload", e)
        }
    }

    override suspend fun getForegroundInfo(): ForegroundInfo = ForegroundInfo(
        AgentNotifications.UPLOADING_ID,
        applicationContext.graph.agentNotifications.working("Sending your files"),
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
    )

    companion object {
        /** After one that is just ending, which would miss this upload. */
        fun enqueue(context: Context) {
            WorkManager.getInstance(context).enqueueUniqueWork(
                "upload",
                ExistingWorkPolicy.APPEND_OR_REPLACE,
                OneTimeWorkRequestBuilder<UploadWorker>().build(),
            )
        }
    }
}
