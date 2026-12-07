package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.ServiceInfo
import android.os.SystemClock
import android.util.Log
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.OutOfQuotaPolicy
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import dev.cagents.mobile.android.BuildConfig
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.SshBridgeTransport
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.WakeCheck
import dev.cagents.mobile.client.glance
import java.util.concurrent.TimeUnit
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration

/**
 * Checks the computer after a push wake, on a connection of its own, and
 * brings the agents' notifications in line with what it finds; see [WakeCheck].
 */
class WakeWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val graph = applicationContext.graph
        val store = graph.pushStore
        val settings = graph.settings.settings.value
        if (!graph.push.wanted()) {
            // Turned off or blocked since: nothing to show.
            store.update { it.checked(it.received) }
            return Result.success()
        }
        val computer = settings.computerId
        val transport = SshBridgeTransport(
            phoneKey = { PhoneKey.get(applicationContext) },
            settings = { settings },
            hostKeys = graph.hostKeys,
        )
        val started = SystemClock.elapsedRealtime()
        val outcome = WakeCheck(
            ledger = store,
            look = {
                try {
                    glance(transport, CLIENT_NAME, BuildConfig.VERSION_NAME)
                } catch (e: Exception) {
                    if (e !is CancellationException) Log.w(TAG, "Couldn't check the computer after a wake", e)
                    throw e
                }
            },
            show = {
                try {
                    graph.agentNotifications.show(computer, it.sessions, it.notices)
                } catch (e: Exception) {
                    if (e !is CancellationException) Log.w(TAG, "Couldn't show what the computer said after a wake", e)
                    throw e
                }
            },
            showUnknown = { graph.agentNotifications.showUnknown(computer) },
            inForeground = { graph.inForeground },
            now = System::currentTimeMillis,
        ).run()
        Log.i(TAG, "Checked after a wake in ${SystemClock.elapsedRealtime() - started} ms: $outcome")
        if (outcome is WakeCheck.Outcome.Later) schedule(applicationContext, outcome.delay, after = true)
        return Result.success()
    }

    /**
     * Before Android 12 expedited work runs as a foreground service, which
     * must show a notification; from 12 on this isn't called.
     */
    override suspend fun getForegroundInfo(): ForegroundInfo =
        ForegroundInfo(AgentNotifications.CHECKING_ID, applicationContext.graph.agentNotifications.checking(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)

    companion object {
        private const val WORK = "wake-check"
        private const val TAG = "cagents-push"

        /** Like the foreground controller's, so the computer sees the same app. */
        private val CLIENT_NAME = ControllerConfig().clientName

        /**
         * Checks soon after a wake: at once, expedited, or after [delay] to
         * keep checks apart. A check already waiting or under way covers it,
         * since it reads the wakes when it runs.
         */
        fun enqueue(context: Context, delay: Duration) = schedule(context, delay, after = false)

        /**
         * Expedited unless delayed, which expedited work can't be. [after]
         * a running check queues behind it, as that check's own unique
         * work would otherwise keep this one out.
         */
        private fun schedule(context: Context, delay: Duration, after: Boolean) {
            val request = OneTimeWorkRequestBuilder<WakeWorker>().apply {
                if (delay > Duration.ZERO) {
                    setInitialDelay(delay.inWholeMilliseconds, TimeUnit.MILLISECONDS)
                } else {
                    setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                }
            }.build()
            WorkManager.getInstance(context).enqueueUniqueWork(
                WORK,
                if (after) ExistingWorkPolicy.APPEND_OR_REPLACE else ExistingWorkPolicy.KEEP,
                request,
            )
        }
    }
}
