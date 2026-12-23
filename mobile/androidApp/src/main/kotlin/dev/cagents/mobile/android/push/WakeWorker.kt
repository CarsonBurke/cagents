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
import androidx.work.workDataOf
import dev.cagents.mobile.android.BuildConfig
import dev.cagents.mobile.android.data.SeenAlerts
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
 * Checks one computer after a push wake, on a connection of its own, and
 * brings the agents' notifications in line with what it finds; see [WakeCheck].
 */
class WakeWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val graph = applicationContext.graph
        // A check queued before the phone could follow several computers names none.
        val asked = inputData.getString(COMPUTER)
        val link = (if (asked == null) graph.computers.all.value.singleOrNull() else graph.computers.byId(asked)) ?: return Result.success()
        val store = link.pushStore
        val controller = link.controller
        val settings = link.settings.value
        if (!link.push.wanted()) {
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
                    val seen = SeenAlerts.read(graph.attentionPrefs, computer)
                    graph.agentNotifications.show(computer, it.sessions, it.notices, seen)
                } catch (e: Exception) {
                    if (e !is CancellationException) Log.w(TAG, "Couldn't show what the computer said after a wake", e)
                    throw e
                }
            },
            showUnknown = { inApp ->
                graph.agentNotifications.showUnknown(computer, inApp, offline = { !controller.state.value.live })
            },
            showLive = {
                val state = controller.state.value
                val sessions = state.sessions?.takeIf { state.live }
                if (sessions != null) {
                    val seen = SeenAlerts.read(graph.attentionPrefs, computer)
                    graph.agentNotifications.show(computer, sessions, state.notices, seen)
                } else {
                    // The connection closed since, as the background grace ran out.
                    graph.agentNotifications.showUnknown(computer, inApp = false, offline = { !controller.state.value.live })
                }
            },
            inForeground = { graph.inForeground },
            live = { controller.state.value.live },
            now = System::currentTimeMillis,
        ).run()
        Log.i(TAG, "Checked after a wake in ${SystemClock.elapsedRealtime() - started} ms: $outcome")
        if (outcome is WakeCheck.Outcome.Later) schedule(applicationContext, computer, outcome.delay)
        return Result.success()
    }

    /**
     * Before Android 12 expedited work runs as a foreground service, which
     * must show a notification; from 12 on this isn't called.
     */
    override suspend fun getForegroundInfo(): ForegroundInfo =
        ForegroundInfo(AgentNotifications.CHECKING_ID, applicationContext.graph.agentNotifications.working("Checking your agents"), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)

    companion object {
        private const val WORK = "wake-check"
        private const val COMPUTER = "computer"
        private const val TAG = "cagents-push"

        /** Like the foreground controller's, so the computer sees the same app. */
        private val CLIENT_NAME = ControllerConfig().clientName

        /**
         * Checks [computer], a computer ID, soon after it woke the phone: at once, expedited, or after [delay] to
         * keep checks apart.
         */
        fun enqueue(context: Context, computer: String, delay: Duration) = schedule(context, computer, delay)

        /**
         * Expedited unless delayed, which expedited work can't be. Queued
         * behind any check already waiting or under way, never dropped for
         * it: one under way may have read the wakes before this one came.
         * A check that finds nothing left to check ends at once.
         */
        private fun schedule(context: Context, computer: String, delay: Duration) {
            val request = OneTimeWorkRequestBuilder<WakeWorker>().setInputData(workDataOf(COMPUTER to computer)).apply {
                if (delay > Duration.ZERO) {
                    setInitialDelay(delay.inWholeMilliseconds, TimeUnit.MILLISECONDS)
                } else {
                    setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                }
            }.build()
            WorkManager.getInstance(context).enqueueUniqueWork(
                "$WORK/$computer",
                ExistingWorkPolicy.APPEND_OR_REPLACE,
                request,
            )
        }
    }
}
