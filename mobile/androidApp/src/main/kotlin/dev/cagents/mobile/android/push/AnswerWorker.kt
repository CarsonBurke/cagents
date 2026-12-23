package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.ServiceInfo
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
import dev.cagents.mobile.android.ComputerLink
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.SshBridgeTransport
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.NotAnswered
import dev.cagents.mobile.client.NotifiedAnswer
import dev.cagents.mobile.client.giveAnswer
import kotlin.coroutines.cancellation.CancellationException

/**
 * Gives an answer tapped in a notification: over the app's own connection
 * while it is live, or else one made for it. The notification says it is on
 * its way, goes once the computer has taken it, and says why if it hasn't.
 */
class AnswerWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val answer = inputData.getString(ANSWER)?.let(NotifiedAnswer::decode) ?: return Result.success()
        val graph = applicationContext.graph
        val link = graph.computers.byId(answer.computer)
        val notifications = graph.agentNotifications
        // It went to that computer or to none.
        if (link == null) {
            notifications.answered(answer)
            return Result.success()
        }
        notifications.sending(answer)
        // A run cut short may have reached the computer.
        val rerun = runAttemptCount > 0
        val computer = link.name
        if (answer.expired(System.currentTimeMillis())) {
            notifications.notAnswered(
                answer,
                if (rerun) "It may have been answered: it took too long to confirm." else "Nothing was answered: it took too long to send.",
                again = true,
            )
            return Result.success()
        }
        try {
            give(link, answer)
            notifications.answered(answer)
        } catch (e: CancellationException) {
            // Android stopped it, and runs it again.
            throw e
        } catch (e: Exception) {
            Log.w(TAG, "Couldn't give an answer from a notification", e)
            val failed = NotAnswered.of(e, computer, rerun)
            notifications.notAnswered(answer, failed.why, failed.again)
        }
        return Result.success()
    }

    private suspend fun give(link: ComputerLink, answer: NotifiedAnswer) {
        if (link.controller.state.value.live) {
            try {
                return link.controller.answer(answer)
            } catch (e: ConnectionLost) {
                if (!e.unsent) throw e
                // It closed just then, as in the background.
            }
        }
        // The computer the answer was written for, whatever is saved meanwhile.
        val settings = link.settings.value
        val transport = SshBridgeTransport(
            phoneKey = { PhoneKey.get(applicationContext) },
            settings = { settings },
            hostKeys = applicationContext.graph.hostKeys,
        )
        giveAnswer(transport, answer, ControllerConfig().clientName, BuildConfig.VERSION_NAME)
    }

    /** Before Android 12 expedited work runs as a foreground service, which must show a notification. */
    override suspend fun getForegroundInfo(): ForegroundInfo = ForegroundInfo(
        AgentNotifications.ANSWERING_ID,
        applicationContext.graph.agentNotifications.working("Answering your agent"),
        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
    )

    companion object {
        private const val TAG = "cagents-push"
        private const val ANSWER = "answer"

        /**
         * Gives [answer] at once, or after one to the same request whose
         * failure was just told: [AgentNotifications.tapped] takes no second
         * one before that.
         */
        fun enqueue(context: Context, answer: NotifiedAnswer) {
            WorkManager.getInstance(context).enqueueUniqueWork(
                "answer/${answer.computer}/${answer.session}/${answer.token}",
                ExistingWorkPolicy.APPEND_OR_REPLACE,
                OneTimeWorkRequestBuilder<AnswerWorker>()
                    .setInputData(workDataOf(ANSWER to answer.encode()))
                    .setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                    .build(),
            )
        }
    }
}
