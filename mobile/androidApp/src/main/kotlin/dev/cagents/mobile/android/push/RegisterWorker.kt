package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.ServiceInfo
import android.util.Log
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.OutOfQuotaPolicy
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import dev.cagents.mobile.android.BuildConfig
import dev.cagents.mobile.android.ComputerLink
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.SshBridgeTransport
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.WakeKind
import dev.cagents.mobile.client.onOwnConnection
import java.util.concurrent.TimeUnit
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration

/**
 * Tells one computer the endpoint its wakes go to now, on a connection of
 * its own, as when the push distributor replaced it while the app was away:
 * until the computer hears of it, its wakes go to the dead one.
 */
class RegisterWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val computer = inputData.getString(COMPUTER) ?: return Result.success()
        // Removed from the phone since: there is no one to tell.
        val link = applicationContext.graph.computers.byId(computer) ?: return Result.success()
        // It had another endpoint before, whose wakes may have been lost.
        val replaced = link.pushStore.receipt.value != null
        val told = try {
            tell(link)
        } catch (e: CancellationException) {
            // Android stopped it, and runs it again.
            throw e
        } catch (e: Exception) {
            Log.w(TAG, "Couldn't tell the computer the phone's new endpoint", e)
            if (passing(e)) PushRegistrar.Told.NotYet else PushRegistrar.Told.Nothing
        }
        Log.i(TAG, "Told the computer the phone's endpoint: $told")
        return when (told) {
            PushRegistrar.Told.Taken -> {
                if (replaced) {
                    // Quiet if the computer can't be asked: nothing says an agent waits.
                    link.pushStore.update { it.woken(WakeKind.Cleared) }
                    WakeWorker.enqueue(applicationContext, computer, Duration.ZERO)
                }
                Result.success()
            }
            PushRegistrar.Told.Nothing -> Result.success()
            // Past these the app tells it when it next connects.
            PushRegistrar.Told.NotYet -> if (runAttemptCount + 1 < ATTEMPTS) Result.retry() else Result.success()
        }
    }

    private suspend fun tell(link: ComputerLink): PushRegistrar.Told {
        if (!link.push.untold()) return PushRegistrar.Told.Nothing
        // The computer the endpoint was made for, whatever is saved meanwhile.
        val settings = link.settings.value
        val transport = SshBridgeTransport(
            phoneKey = { PhoneKey.get(applicationContext) },
            settings = { settings },
            hostKeys = applicationContext.graph.hostKeys,
        )
        return onOwnConnection(transport, ControllerConfig().clientName, BuildConfig.VERSION_NAME) { welcome, call ->
            link.push.tellOn(welcome) { call(it) }
        }
    }

    /** Whether trying again may help without the person doing anything. */
    private fun passing(e: Exception): Boolean = when (e) {
        is ConnectFailure -> e.retry
        is RequestFailed -> PushPlan.refusal(e.code) == Refusal.Failed
        else -> true
    }

    /** Before Android 12 expedited work runs as a foreground service, which must show a notification. */
    override suspend fun getForegroundInfo(): ForegroundInfo = ForegroundInfo(
        AgentNotifications.REGISTERING_ID,
        applicationContext.graph.agentNotifications.working("Keeping notifications on"),
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
    )

    companion object {
        private const val TAG = "cagents-push"
        private const val COMPUTER = "computer"

        /** With the backoff doubling from [BACKOFF_SECONDS] to WorkManager's five hours, over about half a day. */
        private const val ATTEMPTS = 12
        private const val BACKOFF_SECONDS = 30L

        /**
         * Tells [computer], a computer ID, its endpoint once there is a
         * network. Each computer's work is its own, so one that can't be
         * reached holds up no other. It replaces work for an earlier
         * endpoint, which may be hours into its backoff: a run sends
         * whatever the endpoint is by then.
         */
        fun enqueue(context: Context, computer: String) {
            WorkManager.getInstance(context).enqueueUniqueWork(
                "push-register/$computer",
                ExistingWorkPolicy.REPLACE,
                OneTimeWorkRequestBuilder<RegisterWorker>()
                    .setInputData(workDataOf(COMPUTER to computer))
                    .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                    .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, BACKOFF_SECONDS, TimeUnit.SECONDS)
                    .setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                    .build(),
            )
        }
    }
}
